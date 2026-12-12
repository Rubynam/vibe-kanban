//! The I/O matrix of story 8a against an in-memory SQLite and an axum fake
//! of session-store. Every test captures its logs and checks, when it ends,
//! that they hold no prompt, summary or token.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use db::{
    DBService,
    models::session_store::{SessionStoreOutbox, state_key},
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use url::Url;
use uuid::Uuid;

use super::{
    config::SessionStoreConfig,
    events::MAX_REQUEST_BYTES,
    status::{SessionStatus, can_transition},
    worker::{Step, Timing, Worker},
};

const TOKEN: &str = "sst_test_local_server_token";
/// Every prompt and summary of the tests holds one of these.
const PROMPT: &str = "PROMPT-TEXT";
const SUMMARY: &str = "SUMMARY-TEXT";

// ---------------------------------------------------------------- logs ---

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Captures every log of the test's thread, at every level, and checks them
/// when dropped.
struct LogGuard {
    logs: Captured,
    _default: tracing::subscriber::DefaultGuard,
}

fn capture_logs() -> LogGuard {
    let logs = Captured::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    LogGuard {
        logs,
        _default: tracing::subscriber::set_default(subscriber),
    }
}

impl LogGuard {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.logs.0.lock().unwrap()).into_owned()
    }
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let text = self.text();
        for secret in [PROMPT, SUMMARY, "sst_"] {
            assert!(!text.contains(secret), "logs hold {secret}");
        }
    }
}

// ---------------------------------------------------------- fake store ---

#[derive(Clone)]
struct Recorded {
    backfill: bool,
    events: Vec<Value>,
    bytes: usize,
    auth: String,
}

impl Recorded {
    fn kinds(&self) -> Vec<String> {
        self.events
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect()
    }

    fn sessions(&self) -> HashSet<String> {
        self.events
            .iter()
            .map(|e| e["session_id"].as_str().unwrap().to_string())
            .collect()
    }
}

#[derive(Default)]
struct FakeState {
    instance: String,
    /// After this many requests, switch to this instance.
    switch_instance: Option<(usize, String)>,
    requests: Vec<Recorded>,
    /// Answers given instead of applying, one per request.
    script: VecDeque<(StatusCode, Value, bool)>,
    /// Answers a `503` to the request of this number (counted from 1).
    fail_at: HashSet<usize>,
    /// Statuses each session went through, `todo` first.
    history: HashMap<String, Vec<String>>,
    seq: HashMap<String, u64>,
    turns: HashMap<String, String>,
    evicted: HashSet<String>,
}

#[derive(Clone)]
struct FakeStore {
    state: Arc<Mutex<FakeState>>,
    url: String,
}

impl FakeStore {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(FakeState {
            instance: Uuid::new_v4().to_string(),
            ..Default::default()
        }));
        let app = Router::new()
            .route("/v1/orgs/{org_id}/events", post(ingest))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { state, url }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }

    fn restart(&self) {
        let mut s = self.lock();
        s.instance = Uuid::new_v4().to_string();
        s.history.clear();
        s.seq.clear();
        s.turns.clear();
        s.evicted.clear();
    }

    fn requests(&self) -> Vec<Recorded> {
        self.lock().requests.clone()
    }

    /// Requests with events, from the `from`th request on.
    fn sent_since(&self, from: usize) -> Vec<Recorded> {
        self.requests()[from..]
            .iter()
            .filter(|r| !r.events.is_empty())
            .cloned()
            .collect()
    }

    fn history(&self, session: Uuid) -> Vec<String> {
        self.lock()
            .history
            .get(&session.to_string())
            .cloned()
            .unwrap_or_default()
    }

    fn knows(&self, session: Uuid) -> bool {
        self.lock().history.contains_key(&session.to_string())
    }

    fn script(&self, status: StatusCode, body: Value) {
        self.lock().script.push_back((status, body, true));
    }

    /// An answer without `X-Store-Instance`, as from a proxy.
    fn script_without_instance(&self, status: StatusCode) {
        self.lock()
            .script
            .push_back((status, json!({"revision": 1, "results": []}), false));
    }
}

fn error_body(code: &str, index: Option<usize>) -> Value {
    json!({"error": {"code": code, "message": "x", "index": index}})
}

async fn ingest(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut s = state.lock().unwrap();
    let request: Value = serde_json::from_slice(&body).unwrap();
    let backfill = request["backfill"].as_bool().unwrap_or(false);
    let events = request["events"].as_array().unwrap().clone();
    s.requests.push(Recorded {
        backfill,
        events: events.clone(),
        bytes: body.len(),
        auth: headers["authorization"].to_str().unwrap().to_string(),
    });
    if let Some((after, instance)) = s.switch_instance.clone()
        && s.requests.len() >= after
    {
        s.instance = instance;
        s.switch_instance = None;
        s.history.clear();
        s.seq.clear();
    }
    let instance = s.instance.clone();
    let number = s.requests.len();
    let failed = s.fail_at.remove(&number);
    let reply = |status: StatusCode, body: Value| {
        (
            status,
            [("x-store-instance", instance.clone())],
            body.to_string(),
        )
            .into_response()
    };
    if failed {
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            error_body("unavailable", None),
        );
    }
    if let Some((status, body, with_instance)) = s.script.pop_front() {
        if !with_instance {
            return (status, body.to_string()).into_response();
        }
        return reply(status, body);
    }

    // All or nothing: apply to copies.
    let (mut history, mut seq, mut turns, mut evicted) = (
        s.history.clone(),
        s.seq.clone(),
        s.turns.clone(),
        s.evicted.clone(),
    );
    let mut results = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let session = event["session_id"].as_str().unwrap().to_string();
        let kind = event["kind"].as_str().unwrap();
        if evicted.contains(&session) {
            match kind {
                "session_upserted" if backfill => {
                    evicted.remove(&session);
                }
                "session_deleted" => {
                    evicted.remove(&session);
                    results.push("applied");
                    continue;
                }
                _ => {
                    results.push("evicted");
                    continue;
                }
            }
        }
        let known = history.contains_key(&session);
        let outcome = match kind {
            "session_upserted" => {
                assert!(event["project_id"].is_null());
                history
                    .entry(session)
                    .or_insert_with(|| vec!["todo".into()]);
                "applied"
            }
            "turn_upserted" if !known => {
                return reply(StatusCode::NOT_FOUND, error_body("not_found", Some(index)));
            }
            "turn_upserted" => {
                let turn = event["turn_id"].as_str().unwrap().to_string();
                let hash = event["content_hash"].as_str().unwrap().to_string();
                if turns.insert(turn, hash.clone()).as_ref() == Some(&hash) {
                    "ignored"
                } else {
                    "applied"
                }
            }
            "status_changed" | "status_snapshot" if !known => {
                return reply(StatusCode::NOT_FOUND, error_body("not_found", Some(index)));
            }
            "status_changed" | "status_snapshot" => {
                let next = event["seq"].as_u64().unwrap();
                if seq.get(&session).is_some_and(|&s| next <= s) {
                    "ignored"
                } else {
                    let to = event["status"].as_str().unwrap();
                    let from = history[&session].last().unwrap();
                    let legal = can_transition(
                        SessionStatus::parse(from),
                        SessionStatus::parse(to).unwrap(),
                    );
                    if kind == "status_changed" && !legal {
                        return reply(
                            StatusCode::CONFLICT,
                            error_body("illegal_transition", Some(index)),
                        );
                    }
                    seq.insert(session.clone(), next);
                    history.get_mut(&session).unwrap().push(to.into());
                    "applied"
                }
            }
            "session_deleted" => {
                history.remove(&session);
                "applied"
            }
            other => panic!("unexpected event kind {other}"),
        };
        results.push(outcome);
    }
    s.history = history;
    s.seq = seq;
    s.turns = turns;
    s.evicted = evicted;
    let results: Vec<_> = results.iter().map(|o| json!({"outcome": o})).collect();
    reply(StatusCode::OK, json!({"revision": 1, "results": results}))
}

// ------------------------------------------------------------ local db ---

struct Local {
    pool: SqlitePool,
}

impl Local {
    async fn new() -> Self {
        let pool = DBService::new_in_memory().await.unwrap().pool;
        SessionStoreOutbox::set_enabled(&pool, true).await.unwrap();
        Self { pool }
    }

    async fn exec(&self, sql: &str, args: &[&dyn ToArg]) {
        let mut query = sqlx::query(sql);
        for arg in args {
            query = arg.bind_to(query);
        }
        query.execute(&self.pool).await.unwrap();
    }

    async fn workspace(&self) -> Uuid {
        let id = Uuid::new_v4();
        self.exec(
            "INSERT INTO workspaces (id, branch) VALUES (?, 'main')",
            &[&id],
        )
        .await;
        id
    }

    async fn session(&self, workspace: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        self.exec(
            "INSERT INTO sessions (id, workspace_id, name, executor)
             VALUES (?, ?, 'Fix the build', 'CLAUDE_CODE')",
            &[&id, &workspace],
        )
        .await;
        id
    }

    async fn rename(&self, session: Uuid, name: &str) {
        self.exec(
            "UPDATE sessions SET name = ? WHERE id = ?",
            &[&name.to_string(), &session],
        )
        .await;
    }

    async fn process(&self, session: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        self.exec(
            "INSERT INTO execution_processes (id, session_id, run_reason)
             VALUES (?, ?, 'codingagent')",
            &[&id, &session],
        )
        .await;
        id
    }

    async fn finish(&self, process: Uuid, status: &str) {
        self.exec(
            "UPDATE execution_processes
             SET status = ?, completed_at = datetime('now', 'subsec')
             WHERE id = ?",
            &[&status.to_string(), &process],
        )
        .await;
    }

    async fn turn(&self, process: Uuid, prompt: String, created_at: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.exec(
            "INSERT INTO coding_agent_turns (id, execution_process_id, prompt, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)",
            &[
                &id,
                &process,
                &prompt,
                &created_at.to_string(),
                &created_at.to_string(),
            ],
        )
        .await;
        id
    }

    async fn summarize(&self, turn: Uuid, summary: String) {
        self.exec(
            "UPDATE coding_agent_turns SET summary = ? WHERE id = ?",
            &[&summary, &turn],
        )
        .await;
    }

    async fn archive(&self, workspace: Uuid) {
        self.exec(
            "UPDATE workspaces SET archived = 1, updated_at = datetime('now', 'subsec')
             WHERE id = ?",
            &[&workspace],
        )
        .await;
    }

    async fn unarchive(&self, workspace: Uuid) {
        self.exec(
            "UPDATE workspaces SET archived = 0 WHERE id = ?",
            &[&workspace],
        )
        .await;
    }

    async fn process_of(&self, session: Uuid, run_reason: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.exec(
            "INSERT INTO execution_processes (id, session_id, run_reason) VALUES (?, ?, ?)",
            &[&id, &session, &run_reason.to_string()],
        )
        .await;
        id
    }

    async fn drop_process(&self, process: Uuid) {
        self.exec(
            "UPDATE execution_processes SET dropped = TRUE WHERE id = ?",
            &[&process],
        )
        .await;
    }

    /// Turns the triggers off and on without forgetting the backfill.
    async fn triggers(&self, on: bool) {
        self.exec(
            "UPDATE session_store_state SET value = ? WHERE key = 'enabled'",
            &[&(if on { "1" } else { "0" }).to_string()],
        )
        .await;
    }

    async fn delete_workspace(&self, workspace: Uuid) {
        self.exec("DELETE FROM workspaces WHERE id = ?", &[&workspace])
            .await;
    }

    async fn pending(&self) -> i64 {
        SessionStoreOutbox::count_pending(&self.pool).await.unwrap()
    }

    /// `(kind, error_code, attempts)` of every dead-lettered row.
    async fn dead(&self) -> Vec<(String, String, i64)> {
        sqlx::query_as(
            "SELECT kind, error_code, attempts FROM session_store_outbox
             WHERE dead_at IS NOT NULL ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

trait ToArg: Sync {
    fn bind_to<'q>(
        &'q self,
        q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    ) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>;
}

impl ToArg for Uuid {
    fn bind_to<'q>(
        &'q self,
        q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    ) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
        q.bind(*self)
    }
}

impl ToArg for String {
    fn bind_to<'q>(
        &'q self,
        q: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    ) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
        q.bind(self.as_str())
    }
}

// -------------------------------------------------------------- worker ---

fn timing() -> Timing {
    Timing {
        poll: Duration::ZERO,
        probe: Duration::from_secs(3600),
        backoff_base: Duration::from_secs(1),
        backoff_cap: Duration::from_secs(60),
    }
}

fn config(url: &str) -> SessionStoreConfig {
    SessionStoreConfig {
        url: Url::parse(url).unwrap(),
        token: TOKEN.into(),
        org_id: Uuid::from_u128(7),
    }
}

async fn worker(local: &Local, store: &FakeStore) -> Worker {
    Worker::new(local.pool.clone(), &config(&store.url), timing())
        .await
        .unwrap()
}

/// Steps until idle; returns the retries met on the way.
async fn drive(worker: &mut Worker) -> Vec<Duration> {
    let mut retries = Vec::new();
    for _ in 0..500 {
        match worker.step().await.unwrap() {
            Step::Idle => return retries,
            Step::Progress => {}
            Step::Retry(delay) => retries.push(delay),
        }
    }
    panic!("the worker did not settle");
}

/// A local db, a fake store and a worker that has synced the empty db.
async fn synced() -> (Local, FakeStore, Worker) {
    let local = Local::new().await;
    let store = FakeStore::start().await;
    let mut worker = worker(&local, &store).await;
    assert!(drive(&mut worker).await.is_empty());
    (local, store, worker)
}

fn prompt(n: usize) -> String {
    format!("{PROMPT} {n}")
}

fn summary(n: usize) -> String {
    format!("{SUMMARY} {n}")
}

fn at(n: usize) -> String {
    format!("2026-12-10 10:00:{n:02}.000")
}

// --------------------------------------------------------------- tests ---

#[tokio::test]
async fn a_session_is_sent_in_order_through_its_whole_life() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let start = store.requests().len();

    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    let t1 = local.turn(p1, prompt(1), &at(1)).await;
    local.summarize(t1, summary(1)).await;
    local.finish(p1, "completed").await;
    drive(&mut worker).await;
    local.archive(ws).await;
    drive(&mut worker).await;
    local.delete_workspace(ws).await;
    drive(&mut worker).await;

    let sent = store.sent_since(start);
    for request in &sent {
        assert_eq!(request.sessions(), HashSet::from([s1.to_string()]));
        assert!(!request.backfill);
        assert_eq!(request.auth, format!("Bearer {TOKEN}"));
    }
    let kinds: Vec<_> = sent.iter().map(Recorded::kinds).collect();
    assert_eq!(
        kinds,
        vec![
            vec![
                "session_upserted",
                "status_changed",
                "status_changed",
                "turn_upserted",
                "status_changed"
            ],
            vec!["status_changed"],
            vec!["session_deleted"],
        ]
    );
    let turn = &sent[0].events[3];
    assert_eq!(turn["prompt"], prompt(1));
    assert_eq!(turn["summary"], summary(1));
    assert_eq!(sent[0].events[0]["executor"], "CLAUDE_CODE");
    assert!(!store.knows(s1));
    assert_eq!(local.pending().await, 0);

    // The history the store went through before the delete.
    let statuses: Vec<_> = sent
        .iter()
        .flat_map(|r| r.events.iter())
        .filter_map(|e| e["status"].as_str())
        .collect();
    assert_eq!(statuses, ["pending", "running", "idle", "done"]);
}

#[tokio::test]
async fn the_store_sees_todo_pending_running_idle_done() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    drive(&mut worker).await;
    assert_eq!(store.history(s1), ["todo"]);
    let p1 = local.process(s1).await;
    drive(&mut worker).await;
    local.finish(p1, "completed").await;
    drive(&mut worker).await;
    local.archive(ws).await;
    drive(&mut worker).await;
    assert_eq!(
        store.history(s1),
        ["todo", "pending", "running", "idle", "done"]
    );

    // Failed or killed → failed; a step outside AD-6 is a snapshot.
    let ws2 = local.workspace().await;
    let s2 = local.session(ws2).await;
    let p2 = local.process(s2).await;
    local.finish(p2, "killed").await;
    drive(&mut worker).await;
    assert_eq!(store.history(s2), ["todo", "pending", "running", "failed"]);
    local.archive(ws2).await;
    drive(&mut worker).await;
    assert_eq!(store.history(s2).last().unwrap(), "done");

    // A process in an archived workspace leaves `done` alone.
    let start = store.requests().len();
    let p3 = local.process(s2).await;
    local.finish(p3, "failed").await;
    drive(&mut worker).await;
    assert!(store.sent_since(start).is_empty());
    assert_eq!(store.history(s2).last().unwrap(), "done");

    // Unarchived: the whole session again, with its real status.
    local.unarchive(ws2).await;
    drive(&mut worker).await;
    let last = store.requests().last().unwrap().clone();
    assert_eq!(last.kinds(), ["session_upserted", "status_snapshot"]);
    assert_eq!(store.history(s2).last().unwrap(), "failed");

    // running → pending is not in AD-6: sent as a snapshot.
    local.process(s2).await;
    local.process(s2).await;
    drive(&mut worker).await;
    let last = store.requests().last().unwrap().clone();
    assert_eq!(
        last.kinds(),
        [
            "status_changed",
            "status_changed",
            "status_snapshot",
            "status_changed"
        ]
    );
    assert_eq!(store.history(s2).last().unwrap(), "running");
}

#[tokio::test]
async fn interleaved_sessions_go_one_session_per_request() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let start = store.requests().len();
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let s2 = local.session(ws).await;
    let p1 = local.process(s1).await;
    let p2 = local.process(s2).await;
    local.turn(p2, prompt(2), &at(2)).await;
    local.turn(p1, prompt(1), &at(1)).await;
    local.finish(p2, "completed").await;
    local.finish(p1, "failed").await;
    drive(&mut worker).await;

    let sent = store.sent_since(start);
    assert_eq!(sent.len(), 2);
    for request in &sent {
        assert_eq!(request.sessions().len(), 1);
    }
    assert_eq!(store.history(s1).last().unwrap(), "failed");
    assert_eq!(store.history(s2).last().unwrap(), "idle");
}

#[tokio::test]
async fn a_full_session_send_ends_with_a_snapshot_and_stays_under_512_kib() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    let mut turns = Vec::new();
    for n in 0..12 {
        let big = format!("{} {}", prompt(n), "x".repeat(100 * 1024));
        turns.push(local.turn(p1, big, &at(n)).await);
    }
    local.finish(p1, "completed").await;
    let small = local.session(ws).await;
    drive(&mut worker).await;
    for request in store.requests() {
        assert!(
            request.bytes <= MAX_REQUEST_BYTES,
            "{} bytes",
            request.bytes
        );
    }

    // Store restart: every session is sent again, as a backfill.
    store.restart();
    let start = store.requests().len();
    worker = self::worker(&local, &store).await;
    drive(&mut worker).await;
    let sent = store.sent_since(start);
    assert!(sent.len() >= 3, "1.2 MiB needs several requests");
    let mut events = Vec::new();
    for request in &sent {
        assert!(request.backfill);
        assert!(
            request.bytes <= MAX_REQUEST_BYTES,
            "{} bytes",
            request.bytes
        );
        events.extend(request.events.iter().cloned());
    }
    let of = |s: Uuid| -> Vec<Value> {
        events
            .iter()
            .filter(|e| e["session_id"] == s.to_string())
            .cloned()
            .collect()
    };
    let big = of(s1);
    assert_eq!(big.len(), 14);
    assert_eq!(big[0]["kind"], "session_upserted");
    assert_eq!(big[13]["kind"], "status_snapshot");
    assert_eq!(big[13]["status"], "idle");
    let order: Vec<_> = big[1..13].iter().map(|e| e["turn_id"].clone()).collect();
    let expected: Vec<_> = turns.iter().map(|t| json!(t.to_string())).collect();
    assert_eq!(order, expected);
    let other = of(small);
    assert_eq!(other.last().unwrap()["kind"], "status_snapshot");
    assert_eq!(other.last().unwrap()["status"], "todo");
    assert_eq!(store.history(s1).last().unwrap(), "idle");
    assert!(store.knows(small));
}

#[tokio::test]
async fn an_evicted_session_is_resent_whole_as_a_backfill() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    local.turn(p1, prompt(1), &at(1)).await;
    drive(&mut worker).await;

    store.lock().evicted.insert(s1.to_string());
    store.lock().history.remove(&s1.to_string());
    let start = store.requests().len();
    local.rename(s1, "Renamed").await;
    drive(&mut worker).await;

    let sent = store.sent_since(start);
    assert_eq!(sent.len(), 2);
    assert!(!sent[0].backfill);
    assert_eq!(sent[0].kinds(), ["session_upserted"]);
    assert!(sent[1].backfill);
    assert_eq!(
        sent[1].kinds(),
        ["session_upserted", "turn_upserted", "status_snapshot"]
    );
    assert_eq!(sent[1].events[0]["name"], "Renamed");
    assert_eq!(store.history(s1), ["todo", "running"]);
    assert_eq!(local.pending().await, 0);
}

#[tokio::test]
async fn a_new_instance_gets_a_backfill_that_covers_queued_rows() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    drive(&mut worker).await;

    // Rows queued, then the store restarts.
    local.rename(s1, "Queued").await;
    let p1 = local.process(s1).await;
    store.restart();
    let start = store.requests().len();
    drive(&mut worker).await;

    let sent = store.sent_since(start);
    let first_backfill = sent.iter().position(|r| r.backfill).unwrap();
    assert!(
        sent[first_backfill..].iter().all(|r| r.backfill),
        "covered rows are not sent after the backfill"
    );
    // The queued rows reached the new instance before it was noticed; the
    // snapshot still applies, as its seq is above theirs.
    assert_eq!(store.history(s1).last().unwrap(), "running");
    assert!(
        sent.last()
            .unwrap()
            .kinds()
            .ends_with(&["status_snapshot".to_string()])
    );
    assert_eq!(store.lock().seq[&s1.to_string()], 3);
    assert_eq!(local.pending().await, 0);
    let key = SessionStoreOutbox::state(&local.pool, state_key::BACKFILLED_INSTANCE)
        .await
        .unwrap()
        .unwrap();
    assert!(key.ends_with(&store.lock().instance));

    // Later rows are sent.
    let start = store.requests().len();
    local.turn(p1, prompt(1), &at(1)).await;
    drive(&mut worker).await;
    let sent = store.sent_since(start);
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].backfill);
    assert_eq!(sent[0].kinds(), ["turn_upserted"]);
}

#[tokio::test]
async fn a_backfill_restarts_when_the_instance_changes_mid_way() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let s = local.session(ws).await;
        let p = local.process(s).await;
        // 300 KiB each: one session per backfill request.
        local
            .turn(
                p,
                format!("{} {}", prompt(0), "y".repeat(300 * 1024)),
                &at(0),
            )
            .await;
        sessions.push(s);
    }
    drive(&mut worker).await;

    store.restart();
    let second = Uuid::new_v4().to_string();
    let start = store.requests().len();
    // The 2nd backfill request is answered by another instance.
    store.lock().switch_instance = Some((start + 3, second.clone()));
    // A local restart: the probe finds the new instance.
    worker = self::worker(&local, &store).await;
    drive(&mut worker).await;

    let sent = store.sent_since(start);
    let backfills: Vec<_> = sent.iter().filter(|r| r.backfill).collect();
    assert!(backfills.len() >= 3 + 2, "restarted after the switch");
    for s in &sessions {
        assert!(store.knows(*s));
    }
    let key = SessionStoreOutbox::state(&local.pool, state_key::BACKFILLED_INSTANCE)
        .await
        .unwrap()
        .unwrap();
    assert!(key.ends_with(&second));
}

#[tokio::test]
async fn a_local_restart_against_the_same_store_sends_no_backfill() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    local.session(ws).await;
    drive(&mut worker).await;

    let start = store.requests().len();
    let mut restarted = self::worker(&local, &store).await;
    drive(&mut restarted).await;
    let after = &store.requests()[start..];
    assert_eq!(after.len(), 1, "only the probe");
    assert!(after[0].events.is_empty());
}

#[tokio::test]
async fn an_idle_worker_probes_and_finds_a_restarted_store() {
    let _logs = capture_logs();
    let (local, store, _) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let mut worker = Worker::new(
        local.pool.clone(),
        &config(&store.url),
        Timing {
            probe: Duration::ZERO,
            ..timing()
        },
    )
    .await
    .unwrap();
    // Probe, delivery, then a probe on each idle step.
    for _ in 0..10 {
        worker.step().await.unwrap();
    }
    assert!(store.knows(s1));

    store.restart();
    for _ in 0..10 {
        worker.step().await.unwrap();
    }
    assert!(store.knows(s1), "re-sent within one probe");
    assert!(store.requests().iter().any(|r| r.backfill));
}

#[tokio::test]
async fn a_rejected_event_is_dead_lettered_and_the_session_resent_once() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    drive(&mut worker).await;

    let start = store.requests().len();
    let p1 = local.process(s1).await;
    local.turn(p1, prompt(1), &at(1)).await;
    store.script(
        StatusCode::BAD_REQUEST,
        error_body("invalid_argument", Some(2)),
    );
    drive(&mut worker).await;
    let sent = store.sent_since(start);
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0].kinds(),
        ["status_changed", "status_changed", "turn_upserted"]
    );
    assert!(!sent[1].backfill);
    assert_eq!(
        sent[1].kinds(),
        ["session_upserted", "turn_upserted", "status_snapshot"]
    );
    assert_eq!(
        local.dead().await,
        [("turn".to_string(), "invalid_argument".to_string(), 0)]
    );
    assert_eq!(store.history(s1).last().unwrap(), "running");
    assert_eq!(local.pending().await, 0);

    // A 4xx on the resend: dead-lettered, no further resync.
    let start = store.requests().len();
    local.finish(p1, "completed").await;
    store.script(
        StatusCode::CONFLICT,
        error_body("illegal_transition", Some(0)),
    );
    store.script(StatusCode::NOT_FOUND, error_body("not_found", Some(1)));
    drive(&mut worker).await;
    assert_eq!(store.sent_since(start).len(), 2);
    let dead = local.dead().await;
    assert_eq!(dead.len(), 3);
    assert_eq!(dead[2].0, "full");
    assert_eq!(local.pending().await, 0);

    // Later events flow.
    let start = store.requests().len();
    local.rename(s1, "Later").await;
    drive(&mut worker).await;
    assert_eq!(store.sent_since(start).len(), 1);
}

#[tokio::test]
async fn storage_full_is_retried_one_event_at_a_time_then_dropped() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    drive(&mut worker).await;

    let start = store.requests().len();
    local.turn(p1, prompt(1), &at(1)).await;
    local.finish(p1, "completed").await;
    for _ in 0..6 {
        store.script(
            StatusCode::INSUFFICIENT_STORAGE,
            error_body("storage_full", None),
        );
    }
    let retries = drive(&mut worker).await;
    assert_eq!(retries.len(), 6);

    let sizes: Vec<_> = store
        .sent_since(start)
        .iter()
        .map(|r| r.events.len())
        .collect();
    assert_eq!(sizes, [2, 1, 1, 1, 1, 1, 1]);
    assert_eq!(
        store.sent_since(start).last().unwrap().kinds(),
        ["status_changed"]
    );
    assert_eq!(
        local.dead().await,
        [("turn".to_string(), "storage_full".to_string(), 5)]
    );
    assert_eq!(store.history(s1).last().unwrap(), "idle");
    assert_eq!(local.pending().await, 0);
}

#[tokio::test]
async fn a_store_that_is_down_keeps_rows_and_backs_off_to_60_s() {
    let _logs = capture_logs();
    let local = Local::new().await;
    // A port nothing listens on.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let mut worker = Worker::new(local.pool.clone(), &config(&closed), timing())
        .await
        .unwrap();
    let ws = local.workspace().await;
    local.session(ws).await;
    let mut delays = Vec::new();
    for _ in 0..9 {
        match worker.step().await.unwrap() {
            Step::Retry(d) => delays.push(d.as_secs()),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    assert_eq!(local.pending().await, 2);

    // 5xx too.
    let store = FakeStore::start().await;
    let mut worker = self::worker(&local, &store).await;
    drive(&mut worker).await;
    let start = store.requests().len();
    local
        .rename(
            SessionStoreOutbox::session_ids(&local.pool).await.unwrap()[0],
            "x",
        )
        .await;
    store.script(
        StatusCode::SERVICE_UNAVAILABLE,
        error_body("unavailable", None),
    );
    store.script(
        StatusCode::INTERNAL_SERVER_ERROR,
        error_body("internal", None),
    );
    let retries = drive(&mut worker).await;
    assert_eq!(retries, [Duration::from_secs(1), Duration::from_secs(2)]);
    assert_eq!(store.sent_since(start).len(), 3);
    assert_eq!(local.pending().await, 0);
}

#[tokio::test]
async fn deleting_a_workspace_sends_session_deleted_for_each_session() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let s2 = local.session(ws).await;
    let p = local.process(s2).await;
    local.turn(p, prompt(1), &at(1)).await;
    drive(&mut worker).await;
    assert!(store.knows(s1) && store.knows(s2));

    let start = store.requests().len();
    local.delete_workspace(ws).await;
    drive(&mut worker).await;
    let sent = store.sent_since(start);
    let deleted: HashSet<_> = sent
        .iter()
        .flat_map(|r| r.events.iter())
        .filter(|e| e["kind"] == "session_deleted")
        .map(|e| e["session_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(deleted, HashSet::from([s1.to_string(), s2.to_string()]));
    assert!(!store.knows(s1) && !store.knows(s2));
    let cursors: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_store_session")
        .fetch_one(&local.pool)
        .await
        .unwrap();
    assert_eq!(cursors, 0);
}

#[tokio::test]
async fn not_configured_writes_no_outbox_rows() {
    let _logs = capture_logs();
    let pool = DBService::new_in_memory().await.unwrap().pool;
    let local = Local { pool };
    let ws = local.workspace().await;
    let s = local.session(ws).await;
    let p = local.process(s).await;
    local.turn(p, prompt(1), &at(1)).await;
    local.archive(ws).await;
    assert_eq!(local.pending().await, 0);

    // Disabling forgets the last backfill: changes made meanwhile are lost.
    SessionStoreOutbox::set_state(&local.pool, state_key::BACKFILLED_INSTANCE, "x/y")
        .await
        .unwrap();
    SessionStoreOutbox::set_enabled(&local.pool, true)
        .await
        .unwrap();
    SessionStoreOutbox::set_enabled(&local.pool, false)
        .await
        .unwrap();
    let state = SessionStoreOutbox::state(&local.pool, state_key::BACKFILLED_INSTANCE)
        .await
        .unwrap();
    assert_eq!(state, None);
    local.session(ws).await;
    assert_eq!(local.pending().await, 0);
}

#[tokio::test]
async fn the_stream_epoch_is_created_once() {
    let local = Local::new().await;
    let a = SessionStoreOutbox::stream_epoch(&local.pool).await.unwrap();
    let b = SessionStoreOutbox::stream_epoch(&local.pool).await.unwrap();
    assert_eq!(a, b);
}

#[test]
fn backoff_doubles_up_to_its_cap_and_resets() {
    let mut backoff = super::worker::Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
    let delays: Vec<_> = (0..8).map(|_| backoff.next_delay().as_secs()).collect();
    assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
    backoff.reset();
    assert_eq!(backoff.next_delay(), Duration::from_secs(1));
}

#[tokio::test]
async fn a_row_with_two_events_is_kept_until_both_are_delivered() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    // Created unseen: the first row of its process yields `session_upserted`
    // and `pending`.
    local.triggers(false).await;
    let s1 = local.session(ws).await;
    local.triggers(true).await;
    local.process(s1).await;

    let start = store.requests().len();
    store.script(
        StatusCode::INSUFFICIENT_STORAGE,
        error_body("storage_full", None),
    );
    // One event per request after the 507: `session_upserted` goes through,
    // `pending`, of the same row, gets a 503.
    store.lock().fail_at.insert(start + 3);
    assert!(matches!(worker.step().await.unwrap(), Step::Retry(_)));
    assert!(matches!(worker.step().await.unwrap(), Step::Retry(_)));
    assert_eq!(store.history(s1), ["todo"]);
    drive(&mut worker).await;

    let sizes: Vec<_> = store.sent_since(start).iter().map(|r| r.kinds()).collect();
    assert_eq!(sizes[0].len(), 3);
    assert_eq!(store.history(s1), ["todo", "pending", "running"]);
    assert!(local.dead().await.is_empty());
    assert_eq!(local.pending().await, 0);
}

#[tokio::test]
async fn a_dropped_process_resends_the_session() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    local.finish(p1, "completed").await;
    let p2 = local.process(s1).await;
    drive(&mut worker).await;
    assert_eq!(store.history(s1).last().unwrap(), "running");

    let start = store.requests().len();
    local.drop_process(p2).await;
    drive(&mut worker).await;
    let sent = store.sent_since(start);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].kinds(), ["session_upserted", "status_snapshot"]);
    assert!(!sent[0].backfill);
    assert_eq!(store.history(s1).last().unwrap(), "idle");
}

#[tokio::test]
async fn an_edited_turn_is_sent_again_with_a_new_hash() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    let t1 = local.turn(p1, prompt(1), &at(1)).await;
    drive(&mut worker).await;
    local.summarize(t1, summary(1)).await;
    drive(&mut worker).await;

    let turns: Vec<_> = store
        .requests()
        .iter()
        .flat_map(|r| r.events.clone())
        .filter(|e| e["kind"] == "turn_upserted")
        .collect();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["turn_id"], turns[1]["turn_id"]);
    assert!(turns[0]["summary"].is_null());
    assert_eq!(turns[1]["summary"], summary(1));
    assert_ne!(turns[0]["content_hash"], turns[1]["content_hash"]);
}

#[tokio::test]
async fn scripts_and_dev_servers_send_no_status() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    local.finish(p1, "completed").await;
    drive(&mut worker).await;

    let start = store.requests().len();
    let setup = local.process_of(s1, "setupscript").await;
    let dev = local.process_of(s1, "devserver").await;
    local.finish(setup, "killed").await;
    drive(&mut worker).await;
    assert!(store.sent_since(start).is_empty());

    // The snapshot of a backfill comes from the coding agent, not the
    // dev server that is still running.
    store.restart();
    let mut worker = self::worker(&local, &store).await;
    drive(&mut worker).await;
    let last = store.requests().last().unwrap().clone();
    assert!(last.backfill);
    assert_eq!(last.events.last().unwrap()["status"], "idle");
    let _ = dev;
}

#[tokio::test]
async fn unauthorized_rate_limited_and_foreign_replies_are_retried() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;

    store.script(StatusCode::UNAUTHORIZED, error_body("unauthorized", None));
    store.script(
        StatusCode::TOO_MANY_REQUESTS,
        error_body("rate_limited", None),
    );
    store.script_without_instance(StatusCode::OK);
    store.script_without_instance(StatusCode::NOT_FOUND);
    store.script(StatusCode::NOT_FOUND, error_body("not_found", None));
    for _ in 0..5 {
        assert!(matches!(worker.step().await.unwrap(), Step::Retry(_)));
    }
    assert_eq!(local.pending().await, 2);
    assert!(local.dead().await.is_empty());

    drive(&mut worker).await;
    assert!(store.knows(s1));
    assert_eq!(local.pending().await, 0);
    assert!(local.dead().await.is_empty());
}

#[tokio::test]
async fn a_turn_too_large_is_dead_lettered_and_left_out_of_backfills() {
    let _logs = capture_logs();
    let (local, store, mut worker) = synced().await;
    let ws = local.workspace().await;
    let s1 = local.session(ws).await;
    let p1 = local.process(s1).await;
    drive(&mut worker).await;

    let big = format!("{} {}", prompt(1), "z".repeat(600 * 1024));
    local.turn(p1, big, &at(1)).await;
    let small = local.turn(p1, prompt(2), &at(2)).await;
    local.finish(p1, "completed").await;
    drive(&mut worker).await;
    assert_eq!(
        local.dead().await,
        [("turn".to_string(), "too_large".to_string(), 0)]
    );
    assert_eq!(store.history(s1).last().unwrap(), "idle");
    assert!(store.lock().turns.contains_key(&small.to_string()));

    store.restart();
    let start = store.requests().len();
    let mut worker = self::worker(&local, &store).await;
    drive(&mut worker).await;
    let sent = store.sent_since(start);
    assert!(!sent.is_empty());
    for request in &sent {
        assert!(request.backfill);
        assert!(
            request.bytes <= MAX_REQUEST_BYTES,
            "{} bytes",
            request.bytes
        );
    }
    let kinds: Vec<_> = sent.iter().flat_map(Recorded::kinds).collect();
    assert_eq!(
        kinds,
        ["session_upserted", "turn_upserted", "status_snapshot"]
    );
    assert_eq!(store.history(s1).last().unwrap(), "idle");
}

#[tokio::test]
async fn starting_without_a_valid_config_turns_the_outbox_off() {
    let _logs = capture_logs();
    for config in [
        Ok(None),
        Err(super::config::ConfigError::Invalid(super::config::URL_VAR)),
    ] {
        let local = Local::new().await;
        SessionStoreOutbox::set_state(&local.pool, state_key::BACKFILLED_INSTANCE, "x/y")
            .await
            .unwrap();
        assert!(
            super::start_with(local.pool.clone(), config)
                .await
                .is_none()
        );
        for key in [state_key::ENABLED, state_key::BACKFILLED_INSTANCE] {
            let value = SessionStoreOutbox::state(&local.pool, key).await.unwrap();
            assert_eq!(value, None, "{key}");
        }
        let ws = local.workspace().await;
        local.session(ws).await;
        assert_eq!(local.pending().await, 0);
    }
}
