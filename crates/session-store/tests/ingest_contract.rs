//! Ingest over HTTP into a record store (spec 02 CAP-1 and CAP-7). Runs on the
//! store that `common` picks.

mod common;

use std::{
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    body::Body,
    http::{Request, header},
};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use session_store::{
    auth::{
        AuthContext, AuthError, AuthService, Authenticator, Clock, ProjectScope, Resource,
        jwt::JwtService, provider::ProviderRegistry, sst,
    },
    config::SessionStoreConfig,
    domain::{KeepAll, NORMALIZER_VERSION, SessionStatus, TransitionKind, query_keys},
    http, in_memory_auth,
    ports::{KeywordLookup, SessionFilter, SessionView},
    services::{ingest::Ingest, search::Search},
    state::AppState,
};
use tower::ServiceExt;
use uuid::Uuid;

use self::common::Records;

const ORG_A: Uuid = Uuid::from_u128(0xA);
const ORG_B: Uuid = Uuid::from_u128(0xB);
const S1: Uuid = Uuid::from_u128(0x51);
const S2: Uuid = Uuid::from_u128(0x52);
const T1: Uuid = Uuid::from_u128(0x71);
const T2: Uuid = Uuid::from_u128(0x72);
/// Local project ids.
const LP1: Uuid = Uuid::from_u128(0x11);
const LP2: Uuid = Uuid::from_u128(0x12);
const EPOCH: Uuid = Uuid::from_u128(0xE1);
/// Exists nowhere.
const X: Uuid = Uuid::from_u128(0xFFFF);

// --------------------------------------------------------------- events

/// Minute `m` of a fixed hour.
fn at(m: u32) -> String {
    format!("2026-12-08T10:{m:02}:00Z")
}

fn time(m: u32) -> DateTime<Utc> {
    at(m).parse().unwrap()
}

fn project(local: Uuid, name: &str) -> Value {
    json!({"kind": "project_upserted", "local_project_id": local, "name": name, "updated_at": at(0)})
}

fn session(id: Uuid, project: Option<Uuid>) -> Value {
    json!({
        "kind": "session_upserted", "session_id": id, "project_id": project, "name": "n",
        "executor": "CLAUDE_CODE", "created_at": at(0), "updated_at": at(0),
    })
}

fn turn(id: Uuid, session: Uuid, prompt: &str, minute: u32) -> Value {
    json!({
        "kind": "turn_upserted", "session_id": session, "turn_id": id,
        "content_hash": sst::sha256_hex(prompt), "prompt": prompt, "summary": null,
        "created_at": at(0), "updated_at": at(minute),
    })
}

fn status(kind: &str, id: Uuid, seq: u64, status: &str) -> Value {
    json!({
        "kind": kind, "session_id": id, "stream_epoch": EPOCH, "seq": seq, "status": status,
        "active_subagent": null, "at": at(seq as u32),
    })
}

fn changed(id: Uuid, seq: u64, to: &str) -> Value {
    status("status_changed", id, seq, to)
}

fn moved(id: Uuid, project: Option<Uuid>) -> Value {
    json!({"kind": "session_moved", "session_id": id, "project_id": project})
}

fn deleted(id: Uuid) -> Value {
    json!({"kind": "session_deleted", "session_id": id})
}

fn project_deleted(id: Uuid) -> Value {
    json!({"kind": "project_deleted", "project_id": id})
}

fn with(mut event: Value, field: &str, value: Value) -> Value {
    event[field] = value;
    event
}

fn without(mut event: Value, field: &str) -> Value {
    event.as_object_mut().unwrap().remove(field).unwrap();
    event
}

// -------------------------------------------------------------- harness

fn everything() -> SessionFilter {
    SessionFilter {
        projects: ProjectScope::All,
        retention: Arc::new(KeepAll),
    }
}

struct Server {
    app: Router,
    records: Arc<dyn Records>,
    auth: Arc<AuthService>,
    /// Mints valid user tokens for nobody.
    jwt: JwtService,
    local_a: String,
    local_b: String,
    personal: String,
}

#[derive(Debug)]
struct Reply {
    status: u16,
    revision: Option<u64>,
    body: Value,
}

impl Reply {
    #[track_caller]
    fn outcomes(&self) -> Vec<&str> {
        assert_eq!(self.status, 200, "{self:?}");
        assert_eq!(self.revision, self.body["revision"].as_u64(), "{self:?}");
        let results = self.body["results"].as_array().unwrap().iter();
        results.map(|r| r["outcome"].as_str().unwrap()).collect()
    }

    #[track_caller]
    fn project_id(&self) -> Uuid {
        self.body["results"][0]["project_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    #[track_caller]
    fn assert_error(&self, status: u16, code: &str, index: Option<u64>) {
        assert_eq!(self.status, status, "{self:?}");
        assert_eq!(self.body["error"]["code"], code);
        assert_eq!(self.body["error"]["index"].as_u64(), index, "{self:?}");
    }
}

impl Server {
    async fn new() -> Self {
        let [local_a, local_b, personal] =
            std::array::from_fn(|_| sst::generate().expose_secret().to_owned());
        let token = |id: u128, org: Uuid, kind: &str, secret: &str| {
            json!({
                "id": Uuid::from_u128(id), "name": "t", "org_id": org, "kind": kind,
                "sha256": sst::sha256_hex(secret), "all_projects": true,
            })
        };
        let tenancy = json!({
            "orgs": [{"id": ORG_A, "name": "A"}, {"id": ORG_B, "name": "B"}],
            "tokens": [
                token(1, ORG_A, "local_server", &local_a),
                token(2, ORG_B, "local_server", &local_b),
                token(3, ORG_A, "personal", &personal),
            ],
        });
        let vars = [
            ("SESSION_STORE_CONFIG", "unused".to_owned()),
            ("SESSION_STORE_PUBLIC_URL", "http://localhost".to_owned()),
            ("SESSION_STORE_JWT_SECRET", "A".repeat(44)),
        ];
        let cfg = SessionStoreConfig::from_vars(vars.map(|(k, v)| (k.to_owned(), v))).unwrap();
        let records = common::records().await;
        let auth = in_memory_auth(
            &cfg.auth,
            &serde_json::from_value(tenancy).unwrap(),
            ProviderRegistry::default(),
            records.clone(),
            Clock::system(),
        );
        let service = auth.service.clone();
        let ingest = Arc::new(Ingest::new(records.clone()));
        let query = Arc::new(Search::new(records.clone(), Arc::new(KeepAll)));
        Self {
            app: http::router(AppState::new(
                auth,
                ingest,
                query,
                Arc::default(),
                cfg.max_bytes,
            )),
            records,
            auth: service,
            jwt: JwtService::new(&cfg.auth, Clock::system()),
            local_a,
            local_b,
            personal,
        }
    }

    async fn request(&self, method: &str, uri: &str, token: &str, body: Value) -> Reply {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        let revision = res.headers().get("x-store-revision");
        let revision = revision.map(|v| v.to_str().unwrap().parse().unwrap());
        let status = res.status().as_u16();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            revision,
            body: serde_json::from_slice(&bytes).unwrap(),
        }
    }

    async fn post(&self, org: Uuid, token: &str, body: Value) -> Reply {
        let uri = format!("/v1/orgs/{org}/events");
        self.request("POST", &uri, token, body).await
    }

    /// Sends `events` to org A as its local server.
    async fn send(&self, events: impl Into<Vec<Value>>) -> Reply {
        let body = json!({"events": events.into()});
        self.post(ORG_A, &self.local_a, body).await
    }

    /// Like `send`, for events that must all be applied.
    #[track_caller]
    fn apply(&self, events: impl Into<Vec<Value>>) -> impl Future<Output = Reply> {
        let events = events.into();
        async move {
            let reply = self.send(events).await;
            assert!(
                reply.outcomes().iter().all(|o| *o == "applied"),
                "{reply:?}"
            );
            reply
        }
    }

    async fn new_project(&self, local: Uuid) -> Uuid {
        self.apply([project(local, "p")]).await.project_id()
    }

    async fn ready(&self) -> Value {
        self.request("GET", "/readyz", "", Value::Null).await.body
    }

    async fn view(&self, id: Uuid) -> Arc<SessionView> {
        self.find(id).await.expect("the session exists")
    }

    async fn find(&self, id: Uuid) -> Option<Arc<SessionView>> {
        self.records.session(ORG_A, id).await.unwrap()
    }

    async fn lookup(&self, org: Uuid, text: &str) -> KeywordLookup {
        let keys = query_keys(text);
        self.records
            .lookup_keywords(org, &keys, &everything(), None)
            .await
            .unwrap()
    }

    /// The turns of org A that mention `word`.
    async fn turns_with(&self, word: &str) -> Vec<Uuid> {
        let found = self.lookup(ORG_A, word).await;
        let chunks = found.keywords.iter().flat_map(|k| &k.chunks);
        chunks.map(|c| c.turn_id).collect()
    }

    async fn mint(&self, session: Uuid) -> Reply {
        let uri = format!("/v1/orgs/{ORG_A}/tokens/agent");
        let body = json!({"session_id": session});
        self.request("POST", &uri, &self.local_a, body).await
    }

    async fn agent(&self, token: &str) -> Result<AuthContext, AuthError> {
        self.auth.authenticate(token, Resource::Mcp).await
    }
}

// ------------------------------------------------------------- projects

#[tokio::test]
async fn the_store_owns_project_ids() {
    let server = Server::new().await;
    let id = server.new_project(LP1).await;
    assert_ne!(id, LP1);
    assert_eq!(id.get_version_num(), 7);

    let again = server.send([project(LP1, "p")]).await;
    assert_eq!(again.outcomes(), ["ignored"]);
    assert_eq!(again.project_id(), id);

    let renamed = with(project(LP1, "q"), "updated_at", json!(at(5)));
    assert_eq!(server.apply([renamed]).await.project_id(), id);
    let old = server.send([project(LP1, "p")]).await;
    assert_eq!(old.outcomes(), ["ignored"]);
    // Two changes may carry the same time.
    let same_time = with(project(LP1, "r"), "updated_at", json!(at(5)));
    server.apply([same_time]).await;

    assert_ne!(server.new_project(LP2).await, id);
    // A deleted project does not come back under its old id.
    server.apply([project_deleted(id)]).await;
    assert_ne!(server.new_project(LP1).await, id);
}

#[tokio::test]
async fn sessions_without_a_task_go_to_the_unassigned_project() {
    let server = Server::new().await;
    server.apply([session(S1, None), session(S2, None)]).await;
    let first = server.view(S1).await;
    let project_id = first.record.payload.project_id;
    assert_eq!(project_id.get_version_num(), 7);
    assert_eq!(first.record.payload.status, SessionStatus::Todo);
    assert_eq!(first.transitions.len(), 1);
    assert_eq!(first.transitions[0].from, None);
    assert_eq!(server.view(S2).await.record.payload.project_id, project_id);

    server
        .send([project_deleted(project_id)])
        .await
        .assert_error(400, "invalid_argument", Some(0));

    // Each org has its own.
    let body = json!({"events": [session(S1, None)]});
    server.post(ORG_B, &server.local_b, body).await.outcomes();
    let other = server.records.current_project(ORG_B, S1).await.unwrap();
    assert_ne!(other, Some(project_id));
}

#[tokio::test]
async fn an_upsert_updates_a_session_but_not_its_status() {
    let server = Server::new().await;
    let project = server.new_project(LP1).await;
    let mut first = with(session(S1, None), "executor", Value::Null);
    first["updated_at"] = json!(at(3));
    server.apply([first]).await;
    let created = server.view(S1).await;
    assert_eq!(created.record.payload.executor, "unknown");
    assert_eq!(created.record.payload.status_since, time(0));
    server.apply([changed(S1, 1, "pending")]).await;

    let mut newer = with(session(S1, Some(project)), "updated_at", json!(at(9)));
    newer["name"] = json!("renamed");
    newer["created_at"] = json!(at(8));
    server.apply([newer.clone()]).await;
    let view = server.view(S1).await;
    assert_eq!(view.record.name.as_deref(), Some("renamed"));
    assert_eq!(view.record.created_at, time(0));
    assert_eq!(view.record.payload.executor, "CLAUDE_CODE");
    assert_eq!(view.record.payload.project_id, project);
    assert_eq!(view.record.payload.status, SessionStatus::Pending);
    assert_eq!(view.record.payload.normalizer_version, NORMALIZER_VERSION);
    assert_eq!(view.transitions.len(), 2);

    let reply = server.send([newer.clone(), session(S1, None)]).await;
    assert_eq!(reply.outcomes(), ["ignored", "ignored"]);
    // Two changes may carry the same time.
    server.apply([with(newer, "name", json!("again"))]).await;
    let view = server.view(S1).await;
    assert_eq!(view.record.name.as_deref(), Some("again"));
}

// --------------------------------------------------------------- status

#[tokio::test]
async fn status_follows_the_state_machine() {
    let server = Server::new().await;
    server
        .apply([session(S1, None), changed(S1, 1, "pending")])
        .await;
    let sub = with(
        changed(S1, 3, "running"),
        "active_subagent",
        json!("explorer"),
    );
    server.apply([changed(S1, 2, "running"), sub]).await;
    let running = server.view(S1).await;
    let payload = &running.record.payload;
    assert_eq!(payload.active_subagent.as_deref(), Some("explorer"));
    // A sub-agent change does not restart the time in status.
    assert_eq!(payload.status_since, time(2));
    assert_eq!(running.transitions.len(), 4);
    let last = running.transitions.last().unwrap();
    assert_eq!(last.at, time(3));
    assert_eq!(last.kind, TransitionKind::Normal);

    server.apply([changed(S1, 4, "running")]).await;
    assert_eq!(server.view(S1).await.record.payload.active_subagent, None);

    let idle = with(changed(S1, 5, "idle"), "active_subagent", json!("explorer"));
    server.apply([idle]).await;
    assert_eq!(server.view(S1).await.record.payload.active_subagent, None);
}

#[tokio::test]
async fn an_illegal_transition_is_a_conflict() {
    let server = Server::new().await;
    server.apply([session(S1, None)]).await;
    let reply = server.send([changed(S1, 1, "running")]).await;
    reply.assert_error(409, "illegal_transition", Some(0));
    assert_eq!(reply.revision, Some(1));
    assert_eq!(
        reply.body["error"]["message"],
        "illegal status transition from todo to running"
    );
    let view = server.view(S1).await;
    assert_eq!(view.record.payload.status, SessionStatus::Todo);
    assert_eq!(view.transitions.len(), 1);
    // The rejected event did not use up its `seq`: the resync may reuse it.
    server
        .apply([status("status_snapshot", S1, 1, "running")])
        .await;
}

#[tokio::test]
async fn seq_and_epoch_gate_status_events() {
    let server = Server::new().await;
    server
        .apply([session(S1, None), changed(S1, 5, "pending")])
        .await;
    // Stale events are ignored even when they would be illegal.
    let stale = [
        changed(S1, 5, "pending"),
        changed(S1, 4, "done"),
        status("status_snapshot", S1, 5, "done"),
    ];
    let reply = server.send(stale).await;
    assert_eq!(reply.outcomes(), ["ignored"; 3]);
    assert_eq!(reply.revision, Some(1));
    assert_eq!(server.view(S1).await.transitions.len(), 2);

    // A recreated local database starts over.
    let new_epoch = with(changed(S1, 1, "running"), "stream_epoch", json!(X));
    server.apply([new_epoch]).await;
    let repeated = with(changed(S1, 1, "running"), "stream_epoch", json!(X));
    assert_eq!(server.send([repeated]).await.outcomes(), ["ignored"]);
    // `seq` is per session, and does not gate turns.
    server
        .apply([
            session(S2, None),
            changed(S2, 1, "pending"),
            turn(T1, S1, "x", 0),
        ])
        .await;
}

#[tokio::test]
async fn a_snapshot_sets_any_status() {
    let server = Server::new().await;
    server
        .apply([session(S1, None), changed(S1, 1, "done")])
        .await;
    server
        .apply([status("status_snapshot", S1, 2, "running")])
        .await;
    let view = server.view(S1).await;
    assert_eq!(view.record.payload.status, SessionStatus::Running);
    let last = view.transitions.last().unwrap();
    assert_eq!(last.kind, TransitionKind::Resync);
    assert_eq!(last.from, Some(SessionStatus::Done));
    assert_eq!(view.record.payload.status_since, time(2));

    // Also the time in status, when the status itself was right.
    server
        .apply([status("status_snapshot", S1, 3, "running")])
        .await;
    let view = server.view(S1).await;
    assert_eq!(view.record.payload.status_since, time(3));
}

// ---------------------------------------------------------------- turns

#[tokio::test]
async fn turns_are_idempotent_and_the_last_write_wins() {
    let server = Server::new().await;
    let first = with(turn(T1, S1, "Tìm kiếm", 5), "summary", json!("đã xong"));
    server.apply([session(S1, None), first.clone()]).await;
    let stored = server.view(S1).await.turns[&T1].clone();
    assert_eq!(stored.prompt().as_deref(), Some("Tìm kiếm"));
    assert_eq!(stored.summary().as_deref(), Some("đã xong"));

    // The same hash changes nothing, whatever else differs.
    let repeated = with(first, "updated_at", json!(at(9)));
    let older = turn(T1, S1, "older text", 4);
    let reply = server.send([repeated, older]).await;
    assert_eq!(reply.outcomes(), ["ignored", "ignored"]);
    assert_eq!(reply.revision, Some(1));
    // Not `assert_eq`: a turn has no `Debug`.
    assert!(stored == server.view(S1).await.turns[&T1]);
    // Found with and without diacritics, right after the response.
    assert_eq!(server.turns_with("kiem").await, [T1]);
    assert_eq!(server.turns_with("kiếm").await, [T1]);

    server.apply([turn(T1, S1, "walrus", 6)]).await;
    assert_eq!(server.turns_with("walrus").await, [T1]);
    for gone in ["kiem", "xong", "older"] {
        assert!(server.turns_with(gone).await.is_empty(), "{gone}");
    }
    // Two changes may carry the same time.
    server.apply([turn(T1, S1, "penguin", 6)]).await;
    assert_eq!(server.turns_with("penguin").await, [T1]);

    server.apply([session(S2, None)]).await;
    server
        .send([turn(T1, S2, "other", 9)])
        .await
        .assert_error(400, "invalid_argument", Some(0));
}

#[tokio::test]
async fn a_turn_may_change_twice_in_one_batch() {
    let server = Server::new().await;
    let long = "walrus ".repeat(1000);
    server
        .apply([
            session(S1, None),
            turn(T1, S1, "penguin", 1),
            turn(T1, S1, &long, 2),
        ])
        .await;
    assert!(server.turns_with("penguin").await.is_empty());
    let found = server.lookup(ORG_A, "walrus").await;
    let chunks = &found.keywords[0].chunks;
    assert!(chunks.len() > 1);
    assert_eq!(chunks.iter().map(|c| c.count).sum::<u32>(), 1000);
    // A shorter version leaves no part behind.
    server.apply([turn(T1, S1, "walrus", 3)]).await;
    assert_eq!(server.turns_with("walrus").await, [T1]);
    // A deleted turn may come back, even in another session.
    server
        .apply([session(S2, None), deleted(S1), turn(T1, S2, "walrus", 0)])
        .await;
    let found = server.lookup(ORG_A, "walrus").await;
    assert_eq!(found.keywords[0].chunks[0].session_id, S2);
    assert_eq!(found.sessions.len(), 1);
}

/// What no store may keep, so that all of them answer alike.
#[tokio::test]
async fn texts_lose_nul_and_times_are_in_microseconds() {
    let server = Server::new().await;
    let nanos = "2026-12-08T10:00:00.123456789Z";
    let nul = with(project(LP1, "a\0b"), "updated_at", json!(nanos));
    let p1 = server.apply([nul.clone()]).await.project_id();
    let mut named = session(S1, Some(p1));
    for (field, value) in [("name", "n\0n"), ("executor", "\0x"), ("updated_at", nanos)] {
        named = with(named, field, json!(value));
    }
    let mut text = with(turn(T1, S1, "wal\0rus", 0), "summary", json!("\0"));
    text = with(text, "updated_at", json!(nanos));
    let mut running = status("status_snapshot", S1, 1, "running");
    running["active_subagent"] = json!("s\0s");
    running["at"] = json!(nanos);
    server.apply([named.clone(), text.clone(), running]).await;

    let micros: DateTime<Utc> = "2026-12-08T10:00:00.123456Z".parse().unwrap();
    let stored = server.records.project(ORG_A, p1).await.unwrap().unwrap();
    assert_eq!((stored.name.as_str(), stored.updated_at), ("ab", micros));
    let view = server.view(S1).await;
    let payload = &view.record.payload;
    assert_eq!(view.record.name.as_deref(), Some("nn"));
    assert_eq!(view.record.updated_at, micros);
    assert_eq!(payload.executor, "x");
    assert_eq!(payload.active_subagent.as_deref(), Some("ss"));
    assert_eq!(payload.status_since, micros);
    assert_eq!(view.turns[&T1].prompt().as_deref(), Some("walrus"));
    assert_eq!(view.turns[&T1].summary(), None);
    assert_eq!(view.turns[&T1].head.updated_at, micros);
    assert_eq!(server.turns_with("walrus").await, [T1]);
    // The same events again are repeats, not changes.
    let again = server.send([nul, named, text]).await;
    assert_eq!(again.outcomes(), ["ignored"; 3]);

    let blank = with(project(LP2, "\0"), "updated_at", json!(nanos));
    let reply = server.send([blank]).await;
    reply.assert_error(400, "invalid_argument", Some(0));
}

#[tokio::test]
async fn the_sequence_number_fits_every_store() {
    let server = Server::new().await;
    server.apply([session(S1, None)]).await;
    let mut event = status("status_snapshot", S1, 1, "idle");
    event["seq"] = json!(i64::MAX as u64 + 1);
    let reply = server.send([event.clone()]).await;
    reply.assert_error(400, "invalid_argument", Some(0));
    assert_eq!(reply.body["error"]["field"], "seq");
    event["seq"] = json!(i64::MAX);
    server.apply([event]).await;
    let position = server.view(S1).await.record.position.unwrap();
    assert_eq!(position.seq, i64::MAX as u64);
}

#[tokio::test]
async fn a_time_that_postgres_cannot_hold_is_refused() {
    let server = Server::new().await;
    for (field, event) in [
        ("updated_at", session(S1, None)),
        ("created_at", turn(T1, S1, "walrus", 0)),
        ("at", status("status_snapshot", S1, 1, "idle")),
    ] {
        let reply = server
            .send([with(event, field, json!("-200000-01-01T00:00:00Z"))])
            .await;
        reply.assert_error(400, "invalid_argument", Some(0));
        assert_eq!(reply.body["error"]["field"], field);
    }
    let old = with(
        session(S1, None),
        "created_at",
        json!("0000-01-01T00:00:00Z"),
    );
    server.apply([old]).await;
}

#[tokio::test]
async fn a_very_long_word_is_stored_and_found() {
    let server = Server::new().await;
    // Random, since Postgres compresses what it can.
    let word: String = (0..2000)
        .map(|_| char::from(rand::random_range(b'a'..=b'z')))
        .collect();
    let text = format!("{word} walrus");
    server
        .apply([session(S1, None), turn(T1, S1, &text, 0)])
        .await;
    assert_eq!(server.turns_with(&word).await, [T1]);
}

// ----------------------------------------------------- moves and deletes

#[tokio::test]
async fn the_index_follows_a_moved_session() {
    let server = Server::new().await;
    let (p1, p2) = (server.new_project(LP1).await, server.new_project(LP2).await);
    server
        .apply([
            session(S1, Some(p1)),
            turn(T1, S1, "walrus", 0),
            session(S2, Some(p1)),
            turn(T2, S2, "walrus", 0),
        ])
        .await;
    let seen = async |project: Uuid| {
        let filter = SessionFilter {
            projects: ProjectScope::Only([project].into()),
            retention: Arc::new(KeepAll),
        };
        let keys = query_keys("walrus");
        let found = server
            .records
            .lookup_keywords(ORG_A, &keys, &filter, Some(1));
        let mut ids: Vec<_> = found.await.unwrap().sessions.into_keys().collect();
        ids.sort_unstable();
        ids
    };
    // One mention more than asked for.
    assert!(seen(p1).await.is_empty() && seen(p2).await.is_empty());
    server.apply([moved(S1, Some(p2))]).await;
    assert_eq!((seen(p1).await, seen(p2).await), (vec![S2], vec![S1]));
    let updated = with(session(S1, Some(p1)), "updated_at", json!(at(1)));
    server.apply([updated, deleted(S2)]).await;
    assert_eq!((seen(p1).await, seen(p2).await), (vec![S1], vec![]));
}

#[tokio::test]
async fn a_deleted_session_leaves_nothing_behind() {
    let server = Server::new().await;
    server
        .apply([
            session(S1, None),
            session(S2, None),
            changed(S1, 1, "pending"),
            turn(T1, S1, "walrus Tìm", 0),
            turn(T2, S2, "walrus tim", 0),
        ])
        .await;
    let aliases = async || server.records.aliases(ORG_A, "tim").await.unwrap();
    assert_eq!(aliases().await, ["tim", "tìm"]);

    server.apply([deleted(S1)]).await;
    assert!(server.find(S1).await.is_none());
    // A shared keyword stays for the other session, without the alias.
    let found = server.lookup(ORG_A, "tim").await;
    assert_eq!(found.sessions.keys().collect::<Vec<_>>(), [&S2]);
    assert_eq!(aliases().await, ["tim"]);
    assert_eq!(server.turns_with("walrus").await, [T2]);

    let again = server
        .send([deleted(S1), deleted(X), project_deleted(X)])
        .await;
    assert_eq!(again.outcomes(), ["ignored"; 3]);
    assert_eq!(again.revision, Some(2));

    server.apply([deleted(S2)]).await;
    assert!(server.lookup(ORG_A, "walrus tim").await.keywords.is_empty());
    // Created again, a session does not get its history back.
    server.apply([session(S1, None)]).await;
    let view = server.view(S1).await;
    assert_eq!((view.transitions.len(), view.turns.len()), (1, 0));
    assert_eq!(view.record.position, None);
}

#[tokio::test]
async fn deleting_a_project_deletes_its_sessions() {
    let server = Server::new().await;
    let p1 = server.new_project(LP1).await;
    let p2 = server.new_project(LP2).await;
    server
        .apply([
            session(S1, Some(p1)),
            turn(T1, S1, "walrus", 0),
            session(S2, Some(p1)),
            turn(T2, S2, "penguin", 0),
        ])
        .await;
    // S2 leaves the project earlier in the same batch, X joins it.
    let events = [
        moved(S2, Some(p2)),
        session(X, Some(p1)),
        project_deleted(p1),
    ];
    server.apply(events).await;
    assert!(server.find(S1).await.is_none());
    assert!(server.find(X).await.is_none());
    assert!(server.turns_with("walrus").await.is_empty());
    assert_eq!(server.turns_with("penguin").await, [T2]);
    assert!(!server.records.projects_exist(ORG_A, &[p1]).await.unwrap());
    assert!(server.records.projects_exist(ORG_A, &[p2]).await.unwrap());
    assert!(!server.records.projects_exist(ORG_B, &[p2]).await.unwrap());
    server
        .send([session(S1, Some(p1))])
        .await
        .assert_error(404, "not_found", Some(0));
}

#[tokio::test]
async fn agent_tokens_follow_their_session() {
    let server = Server::new().await;
    let p1 = server.new_project(LP1).await;
    let p2 = server.new_project(LP2).await;
    let unknown = server.mint(S1).await;
    assert_eq!((unknown.status, unknown.revision), (404, Some(2)));

    server.apply([session(S1, Some(p1))]).await;
    let minted = server.mint(S1).await;
    assert_eq!((minted.status, minted.revision), (201, Some(3)));
    let token = minted.body["token"].as_str().unwrap();
    let project = async || match server.agent(token).await.unwrap().projects {
        ProjectScope::Only(ids) => ids.into_iter().collect::<Vec<_>>(),
        ProjectScope::All => panic!("an agent token is bound to a project"),
    };
    assert_eq!(project().await, [p1]);

    server.apply([moved(S1, Some(p2))]).await;
    assert_eq!(project().await, [p2]);
    assert_eq!(
        server.send([moved(S1, Some(p2))]).await.outcomes(),
        ["ignored"]
    );
    server.apply([moved(S1, None)]).await;
    assert!(![p1, p2].contains(&project().await[0]));

    server.apply([deleted(S1)]).await;
    let gone = server.agent(token).await.unwrap_err();
    assert_eq!(gone.to_string(), "invalid token: SessionGone");
}

// -------------------------------------------------------------- batches

#[tokio::test]
async fn a_bad_event_undoes_its_whole_batch() {
    let server = Server::new().await;
    server
        .apply([session(S1, None), turn(T1, S1, "walrus", 0)])
        .await;
    let before = server.ready().await["memory_bytes"].clone();
    let good = [
        project(LP1, "p"),
        session(S2, None),
        turn(T2, S2, "penguin", 0),
        turn(T1, S1, "penguin", 5),
        deleted(S1),
    ];
    let cases = [
        (changed(S2, 1, "running"), 409, "illegal_transition"),
        (changed(S1, 1, "pending"), 404, "not_found"),
        (status("status_snapshot", X, 1, "idle"), 404, "not_found"),
        (turn(T1, X, "x", 0), 404, "not_found"),
        (moved(X, None), 404, "not_found"),
        (moved(S2, Some(X)), 404, "not_found"),
        (session(X, Some(LP1)), 404, "not_found"),
        (json!({"kind": "session_renamed"}), 400, "invalid_argument"),
    ];
    for (bad, code, name) in cases {
        // Only the first bad event is reported, also when a later one cannot
        // even be read.
        let batch = [&good[..], &[bad.clone(), json!(7)]].concat();
        let reply = server.send(batch).await;
        reply.assert_error(code, name, Some(5));
        assert_eq!(reply.revision, Some(1), "{bad}");
        assert!(server.find(S2).await.is_none());
        assert_eq!(server.turns_with("walrus").await, [T1]);
        assert!(server.turns_with("penguin").await.is_empty());
        assert_eq!(server.ready().await["memory_bytes"], before);
    }
    server.apply(good).await;
}

#[tokio::test]
async fn malformed_events_are_rejected_without_quoting_them() {
    let server = Server::new().await;
    server.apply([session(S1, None)]).await;
    let secret = "walrus-text";
    let bad = [
        // Nothing in an event can name an org.
        with(session(S2, None), "org_id", json!(ORG_B)),
        with(changed(S1, 1, "pending"), "org_id", json!(ORG_B)),
        with(deleted(S1), "org_id", json!(ORG_B)),
        without(session(S2, None), "project_id"),
        without(moved(S1, None), "project_id"),
        without(deleted(S1), "kind"),
        with(changed(S1, 1, "pending"), "status", json!(secret)),
        with(changed(S1, 1, "pending"), "seq", json!(-1)),
        with(turn(T1, S1, secret, 0), "created_at", json!(secret)),
        with(turn(T1, S1, secret, 0), "content_hash", json!(" ")),
        project(LP1, " "),
        with(deleted(S1), "session_id", json!("")),
        json!(secret),
    ];
    for event in bad {
        let reply = server.send([event.clone()]).await;
        reply.assert_error(400, "invalid_argument", Some(0));
        assert!(!reply.body.to_string().contains(secret), "{event}");
    }
    let blank = with(turn(T1, S1, "x", 0), "content_hash", json!(" "));
    let reply = server.send([blank]).await;
    assert_eq!(reply.body["error"]["field"], "content_hash");
    for body in [
        json!({}),
        json!([]),
        json!({"events": {}}),
        json!({"events": [], "org_id": ORG_B}),
    ] {
        let reply = server.post(ORG_A, &server.local_a, body).await;
        reply.assert_error(400, "invalid_argument", None);
        assert_eq!(reply.revision, Some(1));
    }
    assert!(server.find(S1).await.is_some());
}

// -------------------------------------------------------- orgs and scopes

#[tokio::test]
async fn only_the_orgs_local_server_may_write() {
    let server = Server::new().await;
    let body = json!({"events": [session(S1, None)]});
    let cross_org = server.post(ORG_B, &server.local_a, body.clone()).await;
    cross_org.assert_error(403, "forbidden_scope", None);
    assert_eq!(cross_org.revision, None, "the other org's revision leaked");
    let personal = server.post(ORG_A, &server.personal, body.clone()).await;
    personal.assert_error(403, "forbidden_scope", None);
    assert_eq!(personal.revision, Some(0));
    let pair = server
        .jwt
        .user_pair(X, X, "github", X, chrono::Utc::now())
        .unwrap();
    for token in ["", "sst_unknown", pair.access_token.expose_secret()] {
        let reply = server.post(ORG_A, token, body.clone()).await;
        reply.assert_error(401, "unauthorized", None);
        assert_eq!(reply.revision, None);
    }
    for org in [ORG_A, ORG_B] {
        assert!(server.records.session(org, S1).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn orgs_do_not_share_anything() {
    let server = Server::new().await;
    server
        .apply([session(S1, None), turn(T1, S1, "walrus", 0)])
        .await;
    assert!(server.lookup(ORG_B, "walrus").await.keywords.is_empty());
    let post_b =
        |events: Vec<Value>| server.post(ORG_B, &server.local_b, json!({"events": events}));
    post_b(vec![turn(T1, S1, "x", 0)])
        .await
        .assert_error(404, "not_found", Some(0));
    // The same ids in another org are another session.
    let reply = post_b(vec![session(S1, None), turn(T1, S1, "penguin", 0)]).await;
    assert_eq!(reply.outcomes(), ["applied", "applied"]);
    assert_eq!(reply.revision, Some(1));
    post_b(vec![deleted(S1)]).await.outcomes();
    assert_eq!(server.turns_with("walrus").await, [T1]);
    assert_eq!(server.records.revision(ORG_A).await.unwrap(), 1);
}

// ------------------------------------------------- revision and readiness

#[tokio::test]
async fn the_revision_counts_batches_that_changed_something() {
    let server = Server::new().await;
    assert_eq!(server.send([]).await.revision, Some(0));
    let batch = [session(S1, None), session(S2, None)];
    assert_eq!(server.send(batch.clone()).await.revision, Some(1));
    assert_eq!(server.send(batch).await.revision, Some(1));
    assert_eq!(server.send([deleted(S1)]).await.revision, Some(2));
    assert_eq!(
        server
            .request("GET", "/readyz", "", Value::Null)
            .await
            .revision,
        None
    );
}

#[tokio::test]
async fn readyz_reports_the_store() {
    let server = Server::new().await;
    if server.ready().await.get("memory_bytes").is_none() {
        // A database has neither the figure nor the cap.
        assert!(server.ready().await.get("max_bytes").is_none());
        return;
    }
    let bytes = async || server.ready().await["memory_bytes"].as_u64().unwrap();
    assert_eq!(bytes().await, 0);
    let p1 = server.new_project(LP1).await;
    let with_project = bytes().await;
    assert!(with_project > 0);

    let text = "walrus ".repeat(1000);
    server
        .apply([
            session(S1, Some(p1)),
            turn(T1, S1, &text, 0),
            session(S2, None),
            turn(T2, S2, "Tìm kiếm tim kiem", 0),
            changed(S2, 1, "pending"),
        ])
        .await;
    assert!(bytes().await > with_project + text.len() as u64);
    server.apply([turn(T1, S1, "short", 1), deleted(S2)]).await;
    assert!(bytes().await < text.len() as u64);
    server.apply([deleted(S1)]).await;
    assert_eq!(bytes().await, with_project);
    server.apply([project_deleted(p1)]).await;
    assert_eq!(bytes().await, 0);
}

#[tokio::test]
async fn only_a_successful_backfill_request_is_seen() {
    let server = Server::new().await;
    server.apply([session(S1, None)]).await;
    let backfill = |events: Value| {
        let body = json!({"events": events, "backfill": true});
        server.post(ORG_A, &server.local_a, body)
    };
    assert_eq!(backfill(json!([moved(X, None)])).await.status, 404);
    assert_eq!(server.ready().await["backfill_seen"], false);
    assert_eq!(backfill(json!([])).await.status, 200);
    assert_eq!(server.ready().await["backfill_seen"], true);
}

// ---------------------------------------------------------- consistency

/// Readers on other threads must never see records and index out of step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_never_see_half_a_batch() {
    let server = Server::new().await;
    server
        .apply([session(S2, None), turn(T2, S2, "walrus", 0)])
        .await;
    let done = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (records, done) = (server.records.clone(), done.clone());
            tokio::spawn(async move {
                let keys = query_keys("walrus penguin");
                let (mut last, mut seen) = (0, [false; 3]);
                while !done.load(Ordering::Relaxed) {
                    let found = records
                        .lookup_keywords(ORG_A, &keys, &everything(), None)
                        .await
                        .unwrap();
                    assert!(found.revision >= last);
                    last = found.revision;
                    let mut words = Vec::new();
                    for hit in &found.keywords {
                        for c in &hit.chunks {
                            assert!(found.sessions.contains_key(&c.session_id));
                            if c.session_id == S1 {
                                words.push(hit.key.as_str());
                            }
                        }
                    }
                    // S1 has one of the two words, or does not exist.
                    assert_eq!(!words.is_empty(), found.sessions.contains_key(&S1));
                    let state = match words[..] {
                        [] => 0,
                        ["walrus"] => 1,
                        ["penguin"] => 2,
                        _ => panic!("{words:?}"),
                    };
                    // The batch that creates S1 makes revision 2, 5, 8, …
                    assert_eq!(state as u64, (found.revision + 2) % 3);
                    seen[state] = true;
                    // Records and their texts are in step too.
                    if let Some(s) = records.session(ORG_A, S1).await.unwrap() {
                        let turn = s.turns.get(&T1).expect("made in the same batch");
                        assert!(!turn.chunks().is_empty() && s.transitions.len() == 1);
                    }
                    tokio::task::yield_now().await;
                }
                seen
            })
        })
        .collect();
    // Below the rate limit.
    for _ in 0..300 {
        server
            .apply([session(S1, None), turn(T1, S1, "walrus", 1)])
            .await;
        server.apply([turn(T1, S1, "penguin", 2)]).await;
        server.apply([deleted(S1)]).await;
    }
    done.store(true, Ordering::Relaxed);
    let mut seen = [false; 3];
    for reader in readers {
        for (all, one) in seen.iter_mut().zip(reader.await.unwrap()) {
            *all |= one;
        }
    }
    assert_eq!(seen, [true; 3], "the race was not exercised");
}

/// Requests that overlap must not undo each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_batches_all_survive() {
    const WRITERS: u128 = 8;
    const TURNS: u128 = 10;
    let server = Arc::new(Server::new().await);
    server.apply([session(S1, None)]).await;
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let server = server.clone();
            tokio::spawn(async move {
                for t in 0..TURNS {
                    let id = Uuid::from_u128(0x1000 + w * TURNS + t);
                    // Long enough for the requests to overlap.
                    let text = format!("walrus {}", "penguin ".repeat(500));
                    server.apply([turn(id, S1, &text, 0)]).await;
                }
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap();
    }
    let total = (WRITERS * TURNS) as usize;
    assert_eq!(server.view(S1).await.turns.len(), total);
    assert_eq!(server.turns_with("walrus").await.len(), total);
    let reply = server.apply([deleted(S1)]).await;
    assert_eq!(reply.revision, Some(total as u64 + 2));
    let memory = server.ready().await["memory_bytes"].clone();
    assert!(memory.is_null() || memory == 0, "{memory}");
}

// ----------------------------------------------------------------- logs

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
async fn logs_hold_no_session_text_and_no_token() {
    let logs = Logs::default();
    let writer = logs.clone();
    let filter = tracing_subscriber::EnvFilter::new("trace");
    let subscriber = session_store::log_subscriber(move || writer.clone(), filter);
    // Global, since the other tests race to register the same log statements.
    // They only add to it.
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let server = Server::new().await;
    let secret = "walrus-text";
    let named = with(session(S1, None), "name", json!(secret));
    server
        .apply([project(LP1, secret), named, turn(T1, S1, secret, 0)])
        .await;
    for bad in [
        changed(S1, 1, "idle"),
        with(turn(T1, S1, secret, 0), "kind", json!(secret)),
        turn(T1, X, secret, 0),
    ] {
        assert!(server.send([bad]).await.status >= 400);
    }
    let minted = server.mint(S1).await;
    let agent = minted.body["token"].as_str().unwrap();
    server.agent(agent).await.unwrap();
    let mut snapshot = status("status_snapshot", S1, 1, "running");
    snapshot["active_subagent"] = json!(secret);
    let edited = turn(T1, S1, "walrus again", 1);
    server.apply([snapshot, edited, deleted(S1)]).await;
    server.agent(agent).await.unwrap_err();

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("events ingested"), "{logs}");
    for forbidden in ["walrus", &server.local_a, agent, &sst::sha256_hex(secret)] {
        assert!(!logs.contains(forbidden), "{forbidden} in {logs}");
    }
}

#[tokio::test]
async fn a_part_keeps_its_chunk_id_when_the_turn_is_sent_again() {
    let records = common::records().await;
    let (org_a, org_b) = (ORG_A, ORG_B);
    let ids = async |org: Uuid, prompt: String, updated: u32| {
        let ingest = session_store::services::ingest::Ingest::new(records.clone());
        let events = [
            session(S1, None),
            json!({
                "kind": "turn_upserted", "turn_id": Uuid::from_u128(0x99), "session_id": S1,
                "prompt": prompt, "summary": null, "content_hash": format!("h{updated}"),
                "created_at": "2026-12-08T10:00:00Z",
                "updated_at": format!("2026-12-08T10:00:{updated:02}Z"),
            }),
        ];
        let events = events.map(|e| Ok(serde_json::from_value(e).unwrap()));
        ingest.ingest(org, events.into(), false).await.unwrap();
        let view = records.session(org, S1).await.unwrap().unwrap();
        let turn = view.turns.values().next().unwrap();
        turn.chunks().iter().map(|c| c.id).collect::<Vec<Uuid>>()
    };
    let part = "x".repeat(session_store::domain::CHUNK_CHAR_BUDGET);
    let two = ids(org_a, part.repeat(2), 1).await;
    assert_eq!(two.len(), 2);
    assert!(two.iter().all(|id| id.get_version_num() == 7));
    let three = ids(org_a, part.repeat(3), 2).await;
    assert_eq!((three.len(), &three[..2]), (3, &two[..]));
    assert_eq!(ids(org_a, "short".into(), 3).await, two[..1]);
    // The same turn in another org is another chunk.
    assert!(!two.contains(&ids(org_b, "short".into(), 1).await[0]));
}
