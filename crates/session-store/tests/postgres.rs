//! What only the Postgres store does (spec 05 CAP-1 and CAP-2): it outlives the
//! process, survives losing its database for a while, and gives nothing away
//! when a statement fails. Does nothing without `SESSION_STORE_TEST_DATABASE_URL`.

mod common;

use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Router, body::Body, http::Request};
use http_body_util::BodyExt;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use session_store::{
    auth::{Clock, provider::ProviderRegistry, sst},
    config::SessionStoreConfig,
    http,
    ports::RecordStore,
    services::ingest::Ingest,
    state_over,
};
use sqlx::{Connection, PgConnection};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0xA);
const S1: Uuid = Uuid::from_u128(0x51);
const T1: Uuid = Uuid::from_u128(0x71);
const MARKER: &str = "walrusmarker";

/// One process that serves the store at `url`.
struct Server {
    app: Router,
    writer: String,
    reader: String,
}

#[derive(Debug, PartialEq)]
struct Reply {
    status: u16,
    instance: String,
    revision: Option<String>,
    body: Value,
}

impl Server {
    async fn boot(url: &str) -> Self {
        let [writer, reader] = std::array::from_fn(|_| sst::generate().expose_secret().to_owned());
        let token_row = |id: u128, kind: &str, secret: &str| {
            json!({
                "id": Uuid::from_u128(id), "name": "t", "org_id": ORG, "kind": kind,
                "sha256": sst::sha256_hex(secret), "all_projects": true,
            })
        };
        let tenancy = json!({
            "orgs": [{"id": ORG, "name": "A"}],
            "tokens": [
                token_row(1, "local_server", &writer),
                token_row(2, "personal", &reader),
            ],
        });
        let vars = [
            ("SESSION_STORE_CONFIG", "unused".to_owned()),
            ("SESSION_STORE_PUBLIC_URL", "http://localhost".to_owned()),
            ("SESSION_STORE_JWT_SECRET", "A".repeat(44)),
        ];
        let cfg = SessionStoreConfig::from_vars(vars.map(|(k, v)| (k.to_owned(), v))).unwrap();
        let records = Arc::new(common::postgres(url).await);
        let id = records.instance_id();
        let state = state_over(
            records,
            None,
            &cfg,
            &serde_json::from_value(tenancy).unwrap(),
            ProviderRegistry::default(),
            Clock::system(),
            CancellationToken::new(),
        );
        Self {
            app: http::router(state.with_store_instance(id)),
            writer,
            reader,
        }
    }

    async fn request(&self, method: &str, path: &str, body: Value) -> Reply {
        let token = if path.ends_with("/events") || path.ends_with("/tokens/agent") {
            &self.writer
        } else {
            &self.reader
        };
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        let header = |name: &str| Some(res.headers().get(name)?.to_str().unwrap().to_owned());
        let (instance, revision) = (header("x-store-instance"), header("x-store-revision"));
        let status = res.status().as_u16();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            instance: instance.unwrap(),
            revision,
            body: serde_json::from_slice(&bytes).unwrap_or_default(),
        }
    }

    async fn text(&self, path: &str) -> String {
        let req = Request::get(path).body(Body::empty()).unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), 200);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    async fn send(&self, events: Value) -> Reply {
        let path = format!("/v1/orgs/{ORG}/events");
        self.request("POST", &path, json!({"events": events})).await
    }

    /// Everything a reader can ask for.
    async fn read_all(&self) -> Vec<Reply> {
        let sessions = format!("/v1/orgs/{ORG}/sessions");
        let mut replies = Vec::new();
        for path in [
            sessions.clone(),
            format!("{sessions}/{S1}"),
            format!("{sessions}/{S1}/related"),
        ] {
            replies.push(self.request("GET", &path, Value::Null).await);
        }
        let query = json!({"query": MARKER});
        replies.push(
            self.request("POST", &format!("{sessions}/search"), query)
                .await,
        );
        assert!(replies.iter().all(|r| r.status == 200), "{replies:?}");
        replies
    }
}

fn session(id: Uuid) -> Value {
    json!({
        "kind": "session_upserted", "session_id": id, "project_id": null, "name": "n",
        "executor": "CLAUDE_CODE", "created_at": "2026-12-08T10:00:00Z",
        "updated_at": "2026-12-08T10:00:00Z",
    })
}

fn turn(id: Uuid, session: Uuid, prompt: &str) -> Value {
    json!({
        "kind": "turn_upserted", "session_id": session, "turn_id": id, "content_hash": prompt,
        "prompt": prompt, "summary": "Đã sửa xong", "created_at": "2026-12-08T10:00:00Z",
        "updated_at": "2026-12-08T10:00:00Z",
    })
}

fn running(session: Uuid) -> Value {
    json!({
        "kind": "status_snapshot", "session_id": session, "stream_epoch": S1, "seq": 7,
        "status": "running", "active_subagent": "explorer", "at": "2026-12-08T10:01:00Z",
    })
}

async fn execute(url: &str, sql: &str) {
    let mut conn = PgConnection::connect(url).await.unwrap();
    sqlx::raw_sql(sql).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}

async fn count(url: &str, table: &str) -> i64 {
    let mut conn = PgConnection::connect(url).await.unwrap();
    let sql = format!("SELECT count(*) FROM {table}");
    let count = sqlx::query_scalar(&sql).fetch_one(&mut conn).await;
    conn.close().await.unwrap();
    count.unwrap()
}

/// A digest of all rows of `chunk_keyword`.
async fn keywords(url: &str) -> String {
    let mut conn = PgConnection::connect(url).await.unwrap();
    let sql = "SELECT md5(string_agg(k::text, ',' ORDER BY org_id, chunk_id, key_id))
               FROM chunk_keyword k";
    let digest = sqlx::query_scalar(sql).fetch_one(&mut conn).await;
    conn.close().await.unwrap();
    digest.unwrap()
}

#[tokio::test]
async fn a_restart_changes_nothing() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let (first, text) = (Server::boot(&url).await, format!("Lỗi {MARKER} đăng nhập"));
    let s2 = Uuid::from_u128(0x52);
    let events = json!([
        session(S1),
        turn(T1, S1, &text),
        running(S1),
        session(s2),
        turn(Uuid::from_u128(0x72), s2, &format!("{text} again")),
    ]);
    assert_eq!(first.send(events.clone()).await.status, 200);
    let before = first.read_all().await;
    assert_eq!(before[3].body["items"].as_array().unwrap().len(), 2);
    assert_eq!(before[0].revision.as_deref(), Some("1"));
    drop(first);

    let second = Server::boot(&url).await;
    assert_eq!(second.read_all().await, before);
    let metrics = second.text("/metrics").await;
    assert!(metrics.contains("session_store_sessions 2\n"), "{metrics}");
    assert!(!metrics.contains("session_store_memory"), "{metrics}");
    // It knows what it has already applied.
    let again = second.send(events).await;
    assert_eq!(again.revision.as_deref(), Some("1"), "{again:?}");
}

#[tokio::test]
async fn deleting_leaves_no_row_and_no_text() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let server = Server::boot(&url).await;
    let events = json!([
        session(S1),
        turn(T1, S1, &"word ".repeat(1500)),
        running(S1)
    ]);
    server.send(events).await;
    assert!(count(&url, "chunk").await > 1);
    server
        .send(json!([{"kind": "session_deleted", "session_id": S1}]))
        .await;
    for table in [
        "session",
        "state_transition",
        "turn",
        "chunk",
        "chunk_keyword",
    ] {
        assert_eq!(count(&url, table).await, 0, "{table}");
    }
}

/// As after an update that changes `NORMALIZER_VERSION`.
#[tokio::test]
async fn keywords_of_another_normalizer_are_made_again() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let server = Server::boot(&url).await;
    server
        .send(json!([session(S1), turn(T1, S1, MARKER)]))
        .await;
    // More than one page of chunks, with a project, in two orgs.
    let ingest = Ingest::new(Arc::new(common::postgres(&url).await));
    for org in [0xB, 0xC].map(Uuid::from_u128) {
        let id = |n: u128| Uuid::from_u128(org.as_u128() * 0x1_0000 + n);
        let send = async |events: Vec<Value>| {
            let events = events.into_iter();
            let events = events.map(|e| Ok(serde_json::from_value(e).unwrap()));
            ingest.ingest(org, events.collect(), false).await.unwrap()
        };
        let project = send(vec![json!({
            "kind": "project_upserted", "local_project_id": id(0), "name": "p",
            "updated_at": "2026-12-08T10:00:00Z",
        })])
        .await;
        let mut events = vec![session(id(0))];
        events[0]["project_id"] = json!(project.results[0].project_id);
        events.extend((1..=400).map(|n| turn(id(n), id(0), &format!("word{n}"))));
        send(events).await;
    }
    assert!(count(&url, "chunk").await > 800);

    let before = server.read_all().await;
    let keywords = keywords(&url).await;
    execute(
        &url,
        "UPDATE store_meta SET normalizer_version = 0;
         DELETE FROM chunk_keyword WHERE key = 'xong';
         UPDATE chunk_keyword SET key = 'old', key_id = gen_random_uuid(),
             project_id = gen_random_uuid()",
    )
    .await;

    let server = Server::boot(&url).await;
    let after = server.read_all().await;
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(before.body, after.body);
        // Or clients would keep what the old index found.
        assert_eq!(before.revision.as_deref(), Some("1"));
        assert_eq!(after.revision.as_deref(), Some("2"));
    }
    assert_eq!(self::keywords(&url).await, keywords);
}

#[tokio::test]
async fn requests_fail_while_the_database_is_away_and_work_after() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let mut proxied = url::Url::parse(&url).unwrap();
    let host = proxied.host_str().unwrap();
    let target = format!("{host}:{}", proxied.port().unwrap_or(5432));
    let mut proxy = common::Proxy::new(target).await;
    proxied.set_host(Some("127.0.0.1")).unwrap();
    proxied.set_port(Some(proxy.addr.port())).unwrap();
    let server = Server::boot(proxied.as_str()).await;
    let events = json!([session(S1), turn(T1, S1, MARKER)]);
    server.send(events.clone()).await;
    let before = server.read_all().await;

    proxy.stop().await;
    let ready = server.request("GET", "/readyz", Value::Null).await;
    assert_eq!(ready.status, 503, "{ready:?}");
    let health = server.request("GET", "/healthz", Value::Null).await;
    assert_eq!(health.status, 200);
    let reply = server.send(json!([running(S1)])).await;
    assert_eq!(reply.status, 503);
    assert_eq!(reply.body["error"]["code"], "unavailable");
    let mint = format!("/v1/orgs/{ORG}/tokens/agent");
    let reply = server.request("POST", &mint, json!({"session_id": S1}));
    let reply = reply.await;
    assert_eq!(reply.status, 503, "{reply:?}");
    assert_eq!(reply.body["error"]["code"], "unavailable");

    proxy.start().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let ready = server.request("GET", "/readyz", Value::Null).await;
    assert_eq!(ready.status, 200, "{ready:?}");
    assert_eq!(server.read_all().await, before);
    let reply = server.send(json!([running(S1)])).await;
    assert_eq!(reply.revision.as_deref(), Some("2"));
}

#[tokio::test]
async fn waiting_batches_leave_connections_to_others() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let store = Arc::new(common::postgres(&url).await);
    let running = store.begin(ORG).await.unwrap();
    let mut waiting = JoinSet::new();
    for _ in 0..20 {
        let store = store.clone();
        waiting.spawn(async move { store.begin(ORG).await.map(drop) });
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let others = async {
        store.check().await.unwrap();
        drop(store.begin(Uuid::from_u128(0xB)).await.unwrap());
    };
    let in_time = tokio::time::timeout(Duration::from_secs(3), others);
    in_time.await.expect("no connection left");
    drop(running);
    assert!(waiting.join_all().await.iter().all(Result::is_ok));
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_statement_undoes_the_batch_and_logs_no_text() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let logs = Logs::default();
    let writer = logs.clone();
    let filter = tracing_subscriber::EnvFilter::new("trace");
    let subscriber = session_store::log_subscriber(move || writer.clone(), filter);
    // Global, as in `ingest_contract`.
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let server = Server::boot(&url).await;
    server
        .send(json!([session(S1), turn(T1, S1, MARKER)]))
        .await;
    server.read_all().await;
    // Postgres describes such a failure by quoting the whole row.
    let check = "ALTER TABLE chunk ADD CONSTRAINT no_more CHECK (text NOT LIKE '%refused%')";
    execute(&url, check).await;
    let (s2, t2) = (Uuid::from_u128(0x52), Uuid::from_u128(0x72));
    let refused = turn(t2, s2, &format!("{MARKER} refused"));
    let reply = server.send(json!([session(s2), refused])).await;
    assert_eq!(reply.status, 500, "{reply:?}");
    assert!(!format!("{reply:?}").contains(MARKER));
    assert_eq!(count(&url, "session").await, 1);
    let list = &server.read_all().await[0];
    assert_eq!(list.revision.as_deref(), Some("1"));

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("23514") && logs.contains("no_more"), "{logs}");
    assert!(!logs.contains(MARKER), "{logs}");
}

#[tokio::test]
async fn ids_made_before_uuid_v7_are_replaced() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let server = Server::boot(&url).await;
    let long = format!("{MARKER} word ").repeat(300);
    server.send(json!([session(S1), turn(T1, S1, &long)])).await;
    let before = server.read_all().await;
    let keywords_before = count(&url, "chunk_keyword").await;
    drop(server);
    // Back to the first schema, with ids of the kind it had.
    execute(
        &url,
        "ALTER TABLE store_meta ALTER COLUMN instance_id SET DEFAULT gen_random_uuid();
         UPDATE store_meta SET instance_id = gen_random_uuid();
         DROP FUNCTION new_uuid_v7;
         DELETE FROM _sqlx_migrations WHERE version = 20261213000000;
         TRUNCATE chunk_keyword;
         UPDATE chunk SET id = gen_random_uuid();",
    )
    .await;
    let server = Server::boot(&url).await;
    let after = server.read_all().await;
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(before.body, after.body);
        assert_ne!(before.instance, after.instance);
        let instance: Uuid = after.instance.parse().unwrap();
        assert_eq!(instance.get_version_num(), 7);
    }
    assert_eq!(count(&url, "chunk_keyword").await, keywords_before);
    assert!(count(&url, "chunk").await > 1);
    let v7 = "(SELECT DISTINCT id FROM chunk WHERE substr(id::text, 15, 1) = '7') AS v7";
    assert_eq!(count(&url, v7).await, count(&url, "chunk").await);
    // From the clock, as `Uuid::now_v7`.
    let now = "(SELECT 1 FROM chunk WHERE abs(('x' || replace(left(id::text, 13), '-', ''))
        ::bit(48)::bigint - extract(epoch FROM now()) * 1000) < 60000) AS now";
    assert_eq!(count(&url, now).await, count(&url, "chunk").await);
}
