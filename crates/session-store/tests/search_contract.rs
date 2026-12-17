//! The read routes over HTTP (spec 02 CAP-2 and CAP-7), on sessions that were
//! ingested over HTTP. What `Search` finds is covered by `search_service.rs`.
//! Runs on the store that `common` picks.

mod common;

use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, header},
};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use session_store::{
    auth::{Clock, ProjectScope, provider::ProviderRegistry, sst},
    config::SessionStoreConfig,
    domain::{KeepAll, SessionStatus},
    http, in_memory_auth,
    mcp::McpConfig,
    ports::{
        ChunkLocation, KeywordLookup, ProjectRecord, RecordStore, RecordStoreError, RecordTx,
        SessionFilter, SessionView, StoreStats,
    },
    services::{
        ingest::{Event, Ingest},
        query::{
            GetRequest, ListPage, ListRequest, QueryError, QueryScope, RelatedPage, RelatedRequest,
            SearchPage, SearchRequest, SessionDetail, SessionQuery,
        },
        search::{GraphSettings, Search},
        semantic::{SemanticSearch, SemanticSettings},
    },
    state::AppState,
};
use tower::ServiceExt;
use uuid::Uuid;

use self::common::Records;

const ORG_A: Uuid = Uuid::from_u128(0xA);
const ORG_B: Uuid = Uuid::from_u128(0xB);
/// Exists nowhere.
const X: Uuid = Uuid::from_u128(0xFFFF);
const HOST: &str = "localhost";

const fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Minute `m` after a fixed time in the past.
fn at(m: u128) -> String {
    format!("2026-01-05T{:02}:{:02}:00Z", 10 + m / 60, m % 60)
}

// ---------------------------------------------------------------- store

type StoreResult<T> = Result<T, RecordStoreError>;

/// Commits a write each time a read has taken its data: `.1` after a keyword
/// lookup, else a new project.
struct WriteAfterRead(Arc<dyn Records>, Vec<Value>);

impl WriteAfterRead {
    async fn write(&self, org: Uuid) {
        let event = json!({
            "kind": "project_upserted", "local_project_id": Uuid::new_v4(), "name": "p",
            "updated_at": at(0),
        });
        self.commit(org, &[event]).await;
    }

    async fn commit(&self, org: Uuid, events: &[Value]) {
        let events = events.iter().cloned();
        let events = events.map(|e| Ok(serde_json::from_value::<Event>(e).unwrap()));
        let ingest = Ingest::new(self.0.clone());
        ingest.ingest(org, events.collect(), false).await.unwrap();
    }
}

#[async_trait]
impl RecordStore for WriteAfterRead {
    async fn begin(&self, org: Uuid) -> StoreResult<Box<dyn RecordTx>> {
        self.0.begin(org).await
    }
    async fn check(&self) -> StoreResult<()> {
        self.0.check().await
    }
    async fn sessions(
        &self,
        org: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
    ) -> StoreResult<HashMap<Uuid, Arc<SessionView>>> {
        let found = self.0.sessions(org, ids, filter).await;
        self.write(org).await;
        found
    }
    async fn locate_chunks(
        &self,
        org: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
    ) -> StoreResult<Vec<ChunkLocation>> {
        self.0.locate_chunks(org, ids, filter, status).await
    }
    async fn aliases(&self, org: Uuid, key: &str) -> StoreResult<Vec<String>> {
        self.0.aliases(org, key).await
    }
    async fn session(&self, org: Uuid, id: Uuid) -> StoreResult<Option<Arc<SessionView>>> {
        let found = self.0.session(org, id).await;
        self.write(org).await;
        found
    }
    async fn project(&self, org: Uuid, id: Uuid) -> StoreResult<Option<ProjectRecord>> {
        self.0.project(org, id).await
    }
    async fn list_sessions(
        &self,
        org: Uuid,
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: usize,
    ) -> StoreResult<Vec<Arc<SessionView>>> {
        let found = self.0.list_sessions(org, filter, status, after, limit);
        let found = found.await;
        self.write(org).await;
        found
    }
    async fn lookup_keywords(
        &self,
        org: Uuid,
        keys: &[String],
        filter: &SessionFilter,
        max_chunks: Option<usize>,
    ) -> StoreResult<KeywordLookup> {
        let found = self.0.lookup_keywords(org, keys, filter, max_chunks).await;
        if self.1.is_empty() {
            self.write(org).await;
        } else {
            self.commit(org, &self.1).await;
        }
        found
    }
    async fn visible_chunks(&self, org: Uuid, filter: &SessionFilter) -> StoreResult<u64> {
        self.0.visible_chunks(org, filter).await
    }
    async fn revision(&self, org: Uuid) -> StoreResult<u64> {
        self.0.revision(org).await
    }
    async fn memory_bytes(&self) -> StoreResult<Option<u64>> {
        self.0.memory_bytes().await
    }
    async fn stats(&self) -> StoreResult<StoreStats> {
        self.0.stats().await
    }
}

// -------------------------------------------------------------- harness

struct Server {
    app: Router,
    local: String,
    local_b: String,
    personal: String,
    personal_b: String,
    /// May see only project `X`.
    limited: String,
}

#[derive(Debug)]
struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    #[track_caller]
    fn ok(self) -> Value {
        assert_eq!(self.status, 200, "{self:?}");
        self.body
    }

    #[track_caller]
    fn assert_error(&self, status: u16, code: &str, field: Option<&str>) {
        assert_eq!(self.status, status, "{self:?}");
        assert_eq!(self.body["error"]["code"], code, "{self:?}");
        assert_eq!(self.body["error"]["field"].as_str(), field, "{self:?}");
    }

    fn revision(&self) -> u64 {
        let value = &self.headers[http::STORE_REVISION_HEADER];
        value.to_str().unwrap().parse().unwrap()
    }
}

impl Server {
    async fn new() -> Self {
        let records = common::records().await;
        Self::reading(records.clone(), records)
    }

    /// Searches `reads`, which must be a view of `records`.
    fn reading(records: Arc<dyn Records>, reads: Arc<dyn RecordStore>) -> Self {
        Self::asking(records, Arc::new(Search::new(reads, Arc::new(KeepAll))))
    }

    fn asking(records: Arc<dyn Records>, query: Arc<dyn SessionQuery>) -> Self {
        let secrets: [String; 5] =
            std::array::from_fn(|_| sst::generate().expose_secret().to_owned());
        let token = |i: usize, org: Uuid, kind: &str| {
            json!({
                "id": id(i as u128 + 1), "name": "t", "org_id": org, "kind": kind,
                "sha256": sst::sha256_hex(&secrets[i]), "all_projects": true,
            })
        };
        let mut limited = token(4, ORG_A, "personal");
        limited["all_projects"] = json!(false);
        limited["project_ids"] = json!([X]);
        let tenancy = json!({
            "orgs": [{"id": ORG_A, "name": "A"}, {"id": ORG_B, "name": "B"}],
            "tokens": [
                token(0, ORG_A, "local_server"),
                token(1, ORG_B, "local_server"),
                token(2, ORG_A, "personal"),
                token(3, ORG_B, "personal"),
                limited,
            ],
        });
        let vars = [
            ("SESSION_STORE_CONFIG", "unused".to_owned()),
            ("SESSION_STORE_PUBLIC_URL", format!("http://{HOST}")),
            ("SESSION_STORE_JWT_SECRET", "A".repeat(44)),
        ];
        let cfg = SessionStoreConfig::from_vars(vars.map(|(k, v)| (k.to_owned(), v))).unwrap();
        let auth = in_memory_auth(
            &cfg.auth,
            &serde_json::from_value(tenancy).unwrap(),
            ProviderRegistry::default(),
            records.clone(),
            Clock::system(),
        );
        let state = AppState::new(
            auth,
            Arc::new(Ingest::new(records)),
            query,
            Arc::default(),
            cfg.max_bytes,
        )
        .with_mcp(McpConfig::new(cfg.auth.public_url.clone()));
        let [local, local_b, personal, personal_b, limited] = secrets;
        Self {
            app: http::router(state),
            local,
            local_b,
            personal,
            personal_b,
            limited,
        }
    }

    async fn send(&self, req: Request<Body>) -> Reply {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: serde_json::from_slice(&bytes).unwrap_or_default(),
        }
    }

    async fn post_to(&self, org: Uuid, path: &str, token: &str, body: Value) -> Reply {
        let req = Request::post(format!("/v1/orgs/{org}/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(body.to_string()));
        self.send(req.unwrap()).await
    }

    async fn get_from(&self, org: Uuid, path: &str, token: &str) -> Reply {
        let req = Request::get(format!("/v1/orgs/{org}/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty());
        self.send(req.unwrap()).await
    }

    async fn get(&self, path: &str) -> Reply {
        self.get_from(ORG_A, path, &self.personal).await
    }

    async fn search(&self, args: Value) -> Reply {
        self.post_to(ORG_A, "sessions/search", &self.personal, args)
            .await
    }

    async fn ingest(&self, org: Uuid, events: Value) -> Reply {
        let token = if org == ORG_A {
            &self.local
        } else {
            &self.local_b
        };
        let reply = self
            .post_to(org, "events", token, json!({"events": events}))
            .await;
        assert_eq!(reply.status, 200, "{reply:?}");
        reply
    }

    async fn project(&self, org: Uuid, local: u128) -> Uuid {
        let event = json!({
            "kind": "project_upserted", "local_project_id": id(local), "name": "Web",
            "updated_at": at(0),
        });
        let reply = self.ingest(org, json!([event])).await;
        serde_json::from_value(reply.body["results"][0]["project_id"].clone()).unwrap()
    }

    /// Session `n`, since minute `n`, with one turn.
    async fn add(&self, n: u128, project: Option<Uuid>, prompt: &str, summary: &str) {
        let events = json!([
            {
                "kind": "session_upserted", "session_id": id(n), "project_id": project,
                "name": format!("session {n}"), "executor": "CLAUDE_CODE",
                "created_at": at(n), "updated_at": at(n),
            },
            {
                "kind": "turn_upserted", "session_id": id(n), "turn_id": id(n + 1000),
                "content_hash": "h", "prompt": prompt, "summary": summary,
                "created_at": at(n), "updated_at": at(n),
            },
        ]);
        self.ingest(ORG_A, events).await;
    }

    /// The result of an MCP tool call: its output, or its error.
    async fn tool(&self, name: &str, args: &Value) -> Value {
        let result = &self.tool_reply(name, args).await.ok()["result"];
        match result["isError"].as_bool() {
            Some(true) => {
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
            }
            _ => result["structuredContent"].clone(),
        }
    }

    async fn tool_reply(&self, name: &str, args: &Value) -> Reply {
        let body = json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {
                "name": name, "arguments": args,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        });
        let req = Request::post("/mcp")
            .header(header::HOST, HOST)
            .header(header::AUTHORIZATION, format!("Bearer {}", self.personal))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", name)
            .body(Body::from(body.to_string()));
        self.send(req.unwrap()).await
    }
}

/// The sessions of a body: `ticket_id` in a REST search, `session_id` elsewhere.
fn ids(body: &Value) -> Vec<Uuid> {
    let items = body["items"].as_array().unwrap().iter();
    let id = |i: &Value| i.get("ticket_id").unwrap_or(&i["session_id"]).clone();
    let ids = items.map(|i| serde_json::from_value(id(i)).unwrap());
    ids.collect()
}

fn path(n: u128) -> String {
    format!("sessions/{}", id(n))
}

// ------------------------------------------------------------ reading

#[tokio::test]
async fn ingested_sessions_are_read_back() {
    let server = Server::new().await;
    let web = server.project(ORG_A, 1).await;
    let summary = format!("Đã sửa. {}", "x".repeat(500));
    server
        .add(1, Some(web), "Lỗi đăng nhập OAuth callback", &summary)
        .await;
    server
        .add(2, None, "Refresh token cho OAuth callback", "Xong")
        .await;

    // REST search runs no graph, so session 2 is not linked in.
    let found = server.search(json!({"query": "loi dang nhap"})).await.ok();
    assert_eq!(ids(&found), [id(1)]);
    assert_eq!(found["page"]["next_cursor"], Value::Null);
    let hit = &found["items"][0];
    assert_eq!(hit["match"]["matched_keywords"], json!(["lỗi", "nhập"]));
    assert_eq!(hit["title"], "session 1");
    assert_eq!(hit["status"], "todo");
    let content = json!({"source": "prompt", "text": "Lỗi đăng nhập OAuth callback"});
    assert_eq!(hit["content"], content);

    let listed = server.get("sessions").await.ok();
    assert_eq!(ids(&listed), [id(2), id(1)]);
    assert_eq!(listed["items"][0]["last_summary"], "Xong");

    let got = server.get(&path(1)).await.ok();
    assert_eq!(got["session"]["project_name"], "Web");
    assert_eq!(got["session"]["name"], "session 1");
    let turn = &got["turns"][0];
    assert_eq!(turn["prompt_snippet"], "Lỗi đăng nhập OAuth callback");
    let snippet = turn["summary_snippet"].as_str().unwrap();
    assert_eq!(snippet.chars().count(), 300);

    let related = server.get(&format!("{}/related", path(1))).await.ok();
    assert_eq!(related["source_session_id"], json!(id(1)));
    assert_eq!(ids(&related), [id(2)]);

    let in_web = format!("sessions?project_id={web}");
    assert_eq!(ids(&server.get(&in_web).await.ok()), [id(1)]);
    let snapshot = json!([{
        "kind": "status_snapshot", "session_id": id(2), "stream_epoch": id(1), "seq": 1,
        "status": "failed", "active_subagent": null, "at": at(9),
    }]);
    server.ingest(ORG_A, snapshot).await;
    for status in ["failed", "idle,failed"] {
        let listed = server.get(&format!("sessions?status={status}")).await;
        assert_eq!(ids(&listed.ok()), [id(2)]);
    }
    let args = json!({"query": "oauth", "status": ["failed"]});
    assert_eq!(ids(&server.search(args).await.ok()), [id(2)]);
}

#[tokio::test]
async fn cursors_continue_the_same_call() {
    let server = Server::new().await;
    for n in 1..=5 {
        server.add(n, None, "walrus", "").await;
    }
    let mut turns = Vec::new();
    for n in 1..=3_u128 {
        turns.push(json!({
            "kind": "turn_upserted", "session_id": id(1), "turn_id": id(2000 + n),
            "content_hash": "h", "prompt": "more", "summary": null,
            "created_at": at(10 + n), "updated_at": at(10 + n),
        }));
    }
    server.ingest(ORG_A, json!(turns)).await;
    let web = server.project(ORG_A, 1).await;

    for n in 6..=12 {
        server.add(n, None, "walrus", "").await;
    }
    let first = server.search(json!({"query": "walrus"})).await;
    let first = first.ok();
    let cursor = &first["page"]["next_cursor"];
    let args = json!({"query": "walrus", "cursor": cursor});
    let rest = server.search(args).await.ok();
    let all: Vec<Uuid> = (1..=12).map(id).collect();
    assert_eq!([ids(&first), ids(&rest)].concat(), all);
    assert_eq!(rest["page"]["next_cursor"], Value::Null);
    let other = json!({"query": "penguin", "cursor": cursor});
    let reply = server.search(other).await;
    reply.assert_error(400, "invalid_argument", Some("cursor"));

    let first = server.get("sessions?limit=2").await.ok();
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = server.get(&format!("sessions?cursor={cursor}")).await.ok();
    let newest_first: Vec<Uuid> = (1..=12).rev().map(id).collect();
    assert_eq!([ids(&first), ids(&rest)].concat(), newest_first);
    for query in [
        format!("cursor={cursor}&status=todo"),
        format!("cursor={cursor}&project_id={web}"),
        format!("cursor=A{cursor}"),
        "cursor=".to_owned(),
    ] {
        let reply = server.get(&format!("sessions?{query}")).await;
        reply.assert_error(400, "invalid_argument", Some("cursor"));
    }

    let first = server.get(&format!("{}?turns_limit=3", path(1))).await.ok();
    let cursor = first["turns_next_cursor"].as_str().unwrap();
    let next = |n| format!("{}?turns_cursor={cursor}", path(n));
    let rest = server.get(&next(1)).await.ok();
    assert_eq!(first["turns"].as_array().unwrap().len(), 3);
    assert_eq!(rest["turns"][0]["turn_id"], json!(id(1001)));
    assert_eq!(rest["turns_next_cursor"], Value::Null);
    let reply = server.get(&next(2)).await;
    reply.assert_error(400, "invalid_argument", Some("turns_cursor"));
}

#[tokio::test]
async fn bad_arguments_name_their_field() {
    let server = Server::new().await;
    server.add(1, None, "walrus", "").await;
    for (args, field) in [
        (json!({}), "query"),
        (json!({"query": " \n"}), "query"),
        (json!({"query": "ỗ".repeat(501)}), "query"),
        (json!({"query": 5}), "query"),
        (json!({"query": "a", "limit": 10}), "limit"),
        (json!({"query": "a", "threshold": 0.2}), "threshold"),
        (json!({"query": "a", "mode": "fuzzy"}), "mode"),
        (json!({"query": "a", "mode": 1}), "mode"),
        (json!({"query": "a", "clarify_round": 3}), "clarify_round"),
        (json!({"query": "a", "clarify_round": -1}), "clarify_round"),
        (json!({"query": "a", "clarify_round": "1"}), "clarify_round"),
        (json!({"query": "a", "status": []}), "status"),
        (json!({"query": "a", "status": "idle"}), "status"),
        (json!({"query": "a", "project_id": "p"}), "project_id"),
        (json!({"query": "a", "org_id": ORG_B}), "org_id"),
    ] {
        let reply = server.search(args).await;
        reply.assert_error(400, "invalid_argument", Some(field));
    }
    let long = json!({"query": "a", "ỗ".repeat(65): 1});
    let reply = server.search(long).await;
    reply.assert_error(400, "invalid_argument", Some(&"ỗ".repeat(64)));
    for body in [json!([]), json!("walrus"), Value::Null] {
        let reply = server.search(body).await;
        reply.assert_error(400, "invalid_argument", None);
    }
    let longest = json!({"query": "ỗ".repeat(500), "clarify_round": 2, "mode": "keyword"});
    server.search(longest).await.ok();

    let one = path(1);
    for (path, field) in [
        ("sessions?limit=0".to_owned(), "limit"),
        ("sessions?limit=21".to_owned(), "limit"),
        ("sessions?limit=ten".to_owned(), "limit"),
        ("sessions?limit=".to_owned(), "limit"),
        ("sessions?limit=1&limit=1".to_owned(), "limit"),
        ("sessions?status=".to_owned(), "status"),
        ("sessions?status=idle,idle".to_owned(), "status"),
        ("sessions?status=sleeping".to_owned(), "status"),
        ("sessions?project_id=p".to_owned(), "project_id"),
        (format!("sessions?org_id={ORG_B}"), "org_id"),
        ("sessions?query=walrus".to_owned(), "query"),
        (format!("{one}?turns_limit=21"), "turns_limit"),
        (format!("{one}?limit=5"), "limit"),
        (format!("{one}?session_id={X}"), "session_id"),
        (format!("{one}/related?limit=0"), "limit"),
        (format!("{one}/related?cursor=a"), "cursor"),
        (format!("{one}/related?session_id={X}"), "session_id"),
    ] {
        let reply = server.get(&path).await;
        reply.assert_error(400, "invalid_argument", Some(field));
    }
}

#[tokio::test]
async fn ten_results_without_a_limit() {
    let server = Server::new().await;
    for n in 1..=12 {
        server.add(n, None, "OAuth callback", "").await;
    }
    let related = format!("{}/related", path(1));
    for reply in [
        server.search(json!({"query": "oauth"})).await,
        server.get("sessions").await,
        server.get(&related).await,
    ] {
        assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(ids(&reply.ok()).len(), 10);
    }
}

// --------------------------------------------------------------- scope

#[tokio::test]
async fn unreadable_sessions_all_look_the_same() {
    let server = Server::new().await;
    server.add(1, None, "walrus", "").await;
    let event = json!([{
        "kind": "session_upserted", "session_id": id(2), "project_id": null, "name": null,
        "executor": null, "created_at": at(0), "updated_at": at(0),
    }]);
    server.ingest(ORG_B, event).await;
    assert_eq!(server.get(&path(1)).await.status, 200);
    for suffix in ["", "/related"] {
        let unknown = server.get(&format!("sessions/{X}{suffix}")).await;
        unknown.assert_error(404, "not_found", None);
        for (session, token) in [
            (id(2).to_string(), &server.personal),
            (id(1).to_string(), &server.limited),
            ("not-a-uuid".to_owned(), &server.personal),
        ] {
            let path = format!("sessions/{session}{suffix}");
            let reply = server.get_from(ORG_A, &path, token).await;
            assert_eq!((reply.status, &reply.body), (404, &unknown.body), "{path}");
        }
    }
}

#[tokio::test]
async fn projects_outside_the_scope_all_look_the_same() {
    let server = Server::new().await;
    let ours = server.project(ORG_A, 1).await;
    let theirs = server.project(ORG_B, 1).await;
    server.add(1, Some(ours), "walrus", "").await;
    let mut bodies = Vec::new();
    for (project, token) in [
        (theirs, &server.personal),
        (id(0xABCD), &server.personal),
        (ours, &server.limited),
        (theirs, &server.limited),
    ] {
        let args = json!({"query": "walrus", "project_id": project});
        let list = format!("sessions?project_id={project}");
        let related = format!("{}/related?project_id={project}", path(1));
        for reply in [
            server.get_from(ORG_A, &related, token).await,
            server.post_to(ORG_A, "sessions/search", token, args).await,
            server.get_from(ORG_A, &list, token).await,
        ] {
            reply.assert_error(403, "forbidden_scope", None);
            bodies.push(reply.body);
        }
    }
    assert!(bodies.iter().all(|b| *b == bodies[0]));

    let listed = server.get_from(ORG_A, "sessions", &server.limited).await;
    assert!(ids(&listed.ok()).is_empty());
    let args = json!({"query": "walrus"});
    let found = server.post_to(ORG_A, "sessions/search", &server.limited, args);
    assert!(ids(&found.await.ok()).is_empty());
}

#[tokio::test]
async fn only_readers_of_the_org_may_read() {
    let server = Server::new().await;
    server.add(1, None, "walrus", "").await;
    let minted = server
        .post_to(
            ORG_A,
            "tokens/agent",
            &server.local,
            json!({"session_id": id(1)}),
        )
        .await;
    let agent = minted.body["token"].as_str().unwrap();
    let one = path(1);
    let related = format!("{one}/related");
    for (token, status, code) in [
        (server.local.as_str(), 403, "forbidden_scope"),
        (server.personal_b.as_str(), 403, "forbidden_scope"),
        (agent, 401, "unauthorized"),
        ("sst_nobody", 401, "unauthorized"),
    ] {
        let args = json!({"query": "walrus"});
        for reply in [
            server.post_to(ORG_A, "sessions/search", token, args).await,
            server.get_from(ORG_A, "sessions", token).await,
            server.get_from(ORG_A, &one, token).await,
            server.get_from(ORG_A, &related, token).await,
        ] {
            reply.assert_error(status, code, None);
            assert!(!reply.body.to_string().contains("walrus"));
            if token == agent {
                let challenge = reply.headers[header::WWW_AUTHENTICATE].to_str().unwrap();
                assert!(challenge.contains("wrong_audience"), "{challenge}");
            }
        }
    }
}

// ------------------------------------------------------------ revision

/// V9 of story 4. A client would keep data stamped with a newer revision.
#[tokio::test]
async fn the_revision_is_from_before_the_read() {
    let records = common::records().await;
    let server = Server::reading(
        records.clone(),
        Arc::new(WriteAfterRead(records.clone(), Vec::new())),
    );
    server.add(1, None, "walrus", "").await;
    let one = path(1);
    let related = format!("{one}/related");
    for path in ["sessions/search", "sessions", &one, &related] {
        let before = records.revision(ORG_A).await.unwrap();
        let reply = match path {
            "sessions/search" => server.search(json!({"query": "walrus"})).await,
            _ => server.get(path).await,
        };
        assert_eq!((reply.status, reply.revision()), (200, before), "{path}");
        assert!(records.revision(ORG_A).await.unwrap() > before, "{path}");
    }
}

/// The texts are loaded after the lookup that found them.
#[tokio::test]
async fn a_session_that_changes_during_a_search_is_not_shown_wrongly() {
    let long = format!("{} walrus pelican", "filler ".repeat(1500));
    let turn = |text: &str| {
        json!({
            "kind": "turn_upserted", "session_id": id(1), "turn_id": id(1001),
            "content_hash": "new", "prompt": text, "summary": null,
            "created_at": at(1), "updated_at": at(9),
        })
    };
    let moved = json!({"kind": "session_moved", "session_id": id(1), "project_id": null});
    let deleted = json!({"kind": "session_deleted", "session_id": id(1)});
    let running = json!({
        "kind": "status_snapshot", "session_id": id(1), "stream_epoch": id(7), "seq": 99,
        "status": "running", "active_subagent": null, "at": at(9),
    });
    let changes = [
        ("moved", moved),
        ("deleted", deleted),
        ("other status", running),
        ("shorter turn", turn("gone")),
        ("other text", turn(&"filler ".repeat(1500))),
    ];
    let cases = changes
        .iter()
        .flat_map(|change| [(change, true), (change, false)]);
    for ((name, change), by_search) in cases {
        let records = common::records().await;
        let before = Server::reading(records.clone(), records.clone());
        let web = before.project(ORG_A, 1).await;
        before.add(1, Some(web), &long, "").await;
        // Two words in common make them related.
        before.add(2, Some(web), "walrus pelican", "").await;
        let status = before.get(&path(1)).await.ok()["session"]["status"].clone();
        let status = status.as_str().unwrap_or("todo").to_owned();
        let reads = Arc::new(WriteAfterRead(records.clone(), vec![change.clone()]));
        let during = Server::reading(records.clone(), reads);
        let search = json!({"query": "walrus", "project_id": web, "status": [status]});
        let related = format!("{}/related?project_id={web}&status={status}", path(2));
        let found = async |server: &Server| {
            let reply = if by_search {
                server.search(search.clone()).await
            } else {
                server.get(&related).await
            };
            reply.ok()["items"].to_string().contains(&id(1).to_string())
        };
        assert!(found(&before).await, "{name}, {by_search}");
        assert!(!found(&during).await, "{name}, {by_search}");
    }
}

// ----------------------------------------------------------------- mcp

#[tokio::test]
async fn rest_and_mcp_give_the_same_answers() {
    let server = Server::new().await;
    let web = server.project(ORG_A, 1).await;
    for n in 1..=4 {
        let project = (n % 2 == 0).then_some(web);
        server
            .add(n, project, "Lỗi đăng nhập OAuth callback", "Đã sửa")
            .await;
    }
    // Search answers in two shapes, but finds the same sessions by words.
    for args in [
        json!({"query": "lỗi đăng nhập", "status": ["todo", "idle"]}),
        json!({"query": "oauth", "project_id": web}),
    ] {
        let rest = server.search(args.clone()).await.ok();
        let mcp = server.tool("search_sessions", &args).await;
        assert_eq!(ids(&rest), ids(&mcp));
        assert!(mcp["items"][0]["snippet"].is_string(), "{mcp}");
    }
    let foreign = json!({"query": "oauth", "project_id": X});
    let rest = server.search(foreign.clone()).await.body;
    assert_eq!(rest, server.tool("search_sessions", &foreign).await);
    let one = path(1);
    for (path, tool, args) in [
        (
            "sessions?limit=3&status=idle,todo".to_owned(),
            "list_sessions",
            json!({"limit": 3, "status": ["todo", "idle"]}),
        ),
        (
            format!("sessions?project_id={web}"),
            "list_sessions",
            json!({"project_id": web}),
        ),
        (
            format!("{one}?turns_limit=1"),
            "get_session",
            json!({"session_id": id(1), "turns_limit": 1}),
        ),
        (
            format!("sessions/{X}"),
            "get_session",
            json!({"session_id": X}),
        ),
        (
            format!("{one}/related?limit=2&project_id={web}"),
            "related_sessions",
            json!({"session_id": id(1), "limit": 2, "project_id": web}),
        ),
    ] {
        let rest = server.get(&path).await.body;
        assert!(rest.is_object());
        assert_eq!(rest, server.tool(tool, &args).await, "{path}");
    }
}

#[tokio::test]
async fn rest_and_mcp_find_the_same_by_meaning() {
    let records = common::records().await;
    let server = Server::reading(records.clone(), records.clone());
    let text = "The sign-in page reloads forever";
    for n in [1, 2] {
        server.add(n, None, text, "Done").await;
    }
    let mut chunks = Vec::new();
    for n in [2, 1] {
        let session = records.session(ORG_A, id(n)).await.unwrap().unwrap();
        let turn = session.turns.values().next().unwrap();
        chunks.push(turn.chunks()[0].id);
    }
    let (semantic, _) = common::fakes::suggest(chunks, SemanticSettings::default()).await;
    let search = Search::new(records.clone(), Arc::new(KeepAll)).with_semantic(Some(semantic));
    let server = Server::asking(records, Arc::new(search));

    let query = "vì sao đăng nhập lặp lại";
    let rest = server.search(json!({"query": query})).await.ok();
    assert_eq!(ids(&rest), [id(2), id(1)]);
    let item = &rest["items"][0];
    assert_eq!(item["match"]["by"], json!(["paraphrase"]));
    assert_eq!(item["match"]["matched_keywords"], json!([]));
    assert!(item["match"]["similarity"].as_f64().unwrap() > 0.89);
    assert_eq!(item["content"], json!({"source": "prompt", "text": text}));

    let mut args = json!({"query": query, "limit": 1});
    for n in [2, 1] {
        let mcp = server.tool("search_sessions", &args).await;
        assert_eq!(ids(&mcp), [id(n)]);
        let snippet = mcp["items"][0]["snippet"].as_str().unwrap();
        assert!(snippet.starts_with(text), "{snippet}");
        args["cursor"] = mcp["next_cursor"].clone();
    }
    assert_eq!(args["cursor"], Value::Null);
}

/// Answers every search with nothing.
struct Nothing {
    complete: bool,
}

#[async_trait]
impl SessionQuery for Nothing {
    async fn search(&self, _: &QueryScope, _: SearchRequest) -> Result<SearchPage, QueryError> {
        Ok(SearchPage {
            hits: Vec::new(),
            next: None,
            complete: self.complete,
            degraded_reason: None,
            threshold: 0.5,
            clarification: None,
        })
    }
    async fn related(
        &self,
        _: &QueryScope,
        req: RelatedRequest,
    ) -> Result<RelatedPage, QueryError> {
        Ok(RelatedPage {
            source_session_id: req.session_id,
            hits: Vec::new(),
            complete: self.complete,
        })
    }
    async fn get(&self, _: &QueryScope, _: GetRequest) -> Result<SessionDetail, QueryError> {
        unreachable!()
    }
    async fn list(&self, _: &QueryScope, _: ListRequest) -> Result<ListPage, QueryError> {
        unreachable!()
    }
}

/// A client keeps a page until it sees a higher revision, and the index can get
/// more without one.
#[tokio::test]
async fn only_a_complete_search_has_a_revision() {
    for complete in [true, false] {
        let query = Arc::new(Nothing { complete });
        let server = Server::asking(common::records().await, query);
        let reply = server.search(json!({"query": "walrus"})).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.headers.contains_key("x-store-revision"), complete);
        assert!(reply.headers.contains_key("x-store-instance"));
        let page = json!({"size": 10, "number": 1, "has_more": false, "next_cursor": null});
        assert_eq!(reply.body["items"], json!([]));
        assert_eq!(reply.body["page"], page);
        // G2: related too.
        let related = server.get(&format!("{}/related", path(1))).await;
        assert_eq!(related.status, 200);
        assert_eq!(related.headers.contains_key("x-store-revision"), complete);
    }
}

/// `/mcp` is mounted with the other routes: it carries `X-Store-Instance`,
/// but no revision, since a call names no org.
#[tokio::test]
async fn mcp_is_mounted_with_the_shared_layers() {
    let server = Server::new().await;
    let reply = server.tool_reply("list_sessions", &json!({})).await;
    assert_eq!(reply.status, 200);
    let instance = reply.headers["x-store-instance"].to_str().unwrap();
    assert!(Uuid::parse_str(instance).is_ok());
    assert!(!reply.headers.contains_key("x-store-revision"));
    let rest = server.get("sessions").await;
    assert_eq!(rest.headers["x-store-instance"], instance);
}

// ---------------------------------------------------------------- logs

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
async fn logs_hold_no_query_text_cursor_or_token() {
    let logs = Logs::default();
    let writer = logs.clone();
    let filter = tracing_subscriber::EnvFilter::new("trace");
    let subscriber = session_store::log_subscriber(move || writer.clone(), filter);
    // Global, since the other tests race to register the same log statements.
    // They only add to it.
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let server = Server::new().await;
    for n in 1..=11 {
        server.add(n, None, "walrus-text", "walrus-summary").await;
    }
    let args = json!({"query": "walrus"});
    let cursor = server.search(args).await.ok()["page"]["next_cursor"].clone();
    let cursor = cursor.as_str().unwrap();
    for (args, status) in [
        (json!({"query": "walrus", "cursor": cursor}), 200),
        (json!({"query": "walrus", "mode": "keyword"}), 200),
        // Nothing found: a clarification, by code only.
        (
            json!({"query": "walrus zebra giraffe walrusless", "mode": "keyword", "status": ["done"]}),
            200,
        ),
        (json!({"query": "walrus", "mode": "paraphrase"}), 503),
        (json!({"query": "walrus", "walrus": "walrus"}), 400),
        (json!(["walrus"]), 400),
    ] {
        assert_eq!(server.search(args).await.status, status);
    }
    let listed = server.get("sessions?limit=1").await.ok();
    let list_cursor = listed["next_cursor"].as_str().unwrap();
    for (path, status) in [
        (format!("sessions?cursor={list_cursor}"), 200),
        ("sessions?walrus=walrus&status=walrus".to_owned(), 400),
        ("sessions/walrus".to_owned(), 404),
        (path(1), 200),
        (format!("{}/related?limit=walrus", path(1)), 400),
        (format!("{}/related", path(1)), 200),
    ] {
        assert_eq!(server.get(&path).await.status, status, "{path}");
    }

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("events ingested"), "{logs}");
    assert!(
        logs.contains(r#""output.clarify":"filtered_out""#),
        "{logs}"
    );
    let tokens = [&server.personal, &server.local];
    for forbidden in ["walrus", cursor, list_cursor, tokens[0], tokens[1]] {
        assert!(!logs.contains(forbidden), "{forbidden} in {logs}");
    }
}

// ------------------------------------------------------------- modes

/// A server over `records` that also searches by meaning with `semantic`.
fn meaning(records: Arc<dyn Records>, semantic: Option<SemanticSearch>) -> Server {
    let search = Search::new(records.clone(), Arc::new(KeepAll)).with_semantic(semantic);
    Server::asking(records, Arc::new(search))
}

/// The chunks of session `n`, in order.
async fn chunks(records: &Arc<dyn Records>, n: u128) -> Vec<Uuid> {
    let session = records.session(ORG_A, id(n)).await.unwrap().unwrap();
    let turns = session.turns.values();
    turns
        .flat_map(|t| t.chunks().iter().map(|c| c.id))
        .collect()
}

/// Session `n` with one turn and the given name.
async fn named(server: &Server, n: u128, name: Value, prompt: Value, summary: Value) {
    let events = json!([
        {
            "kind": "session_upserted", "session_id": id(n), "project_id": null,
            "name": name, "executor": "CLAUDE_CODE",
            "created_at": at(n), "updated_at": at(n + 1),
        },
        {
            "kind": "turn_upserted", "session_id": id(n), "turn_id": id(n + 1000),
            "content_hash": "h", "prompt": prompt, "summary": summary,
            "created_at": at(n), "updated_at": at(n),
        },
    ]);
    server.ingest(ORG_A, events).await;
}

/// Every page of a REST search, in order.
async fn pages(server: &Server, mut args: Value) -> Vec<Value> {
    let mut pages = Vec::new();
    loop {
        let page = server.search(args.clone()).await.ok();
        let next = page["page"]["next_cursor"].clone();
        assert_eq!(page["page"]["has_more"], json!(!next.is_null()), "{page}");
        pages.push(page);
        if next.is_null() {
            return pages;
        }
        args["cursor"] = next;
    }
}

/// M1, M2, M3: each mode runs its lists, in its order, and never the graph.
#[tokio::test]
async fn each_mode_finds_by_its_lists() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    // 1 has the query word twice, 2 once; 3 only means the same; 4 shares two
    // words with 1 and 2 but has no query word, so only the graph would link it.
    plain.add(1, None, "walrus walrus pelican heron", "").await;
    plain.add(2, None, "walrus pelican heron", "").await;
    plain.add(3, None, "a large tusked sea mammal", "").await;
    plain.add(4, None, "pelican heron", "").await;
    let scored = [
        (chunks(&records, 3).await[0], 0.8),
        (chunks(&records, 2).await[0], 0.7),
        // Below the threshold: never a result.
        (chunks(&records, 4).await[0], 0.4),
    ];
    let (semantic, index) =
        common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let server = meaning(records, Some(semantic));

    let keyword = server
        .search(json!({"query": "walrus", "mode": "keyword"}))
        .await
        .ok();
    assert_eq!(ids(&keyword), [id(1), id(2)]);
    let item = &keyword["items"][0];
    assert_eq!(
        item["match"],
        json!({"by": ["keyword"], "matched_keywords": ["walrus"], "similarity": null})
    );
    assert_eq!(item["content"]["source"], "prompt");
    let meta = json!({"mode": "keyword", "effective_mode": "keyword", "degraded_reason": null, "paraphrase_threshold": 0.5});
    assert_eq!(keyword["meta"], meta);
    assert!(
        index.asked.lock().unwrap().is_empty(),
        "keyword mode asked the index"
    );

    let paraphrase = server
        .search(json!({"query": "walrus", "mode": "paraphrase"}))
        .await
        .ok();
    assert_eq!(ids(&paraphrase), [id(3), id(2)]);
    let item = &paraphrase["items"][0];
    assert_eq!(item["match"]["by"], json!(["paraphrase"]));
    assert_eq!(item["match"]["matched_keywords"], json!([]));
    assert_eq!(item["match"]["similarity"], 0.8);
    assert_eq!(paraphrase["meta"]["effective_mode"], "paraphrase");
    // AD-H5: enough chunks for 100 sessions, not for SEMANTIC_MAX_SESSIONS.
    assert_eq!(index.asked.lock().unwrap().last().unwrap().0, 1000);

    let hybrid = server.search(json!({"query": "walrus"})).await.ok();
    // 2 is in both lists, so above 1 and 3, which are in one each.
    assert_eq!(ids(&hybrid), [id(2), id(1), id(3)]);
    assert_eq!(
        hybrid["items"][0]["match"]["by"],
        json!(["keyword", "paraphrase"])
    );
    assert_eq!(hybrid["meta"]["mode"], "hybrid");
    assert_eq!(hybrid["meta"]["effective_mode"], "hybrid");
    assert_eq!(index.asked.lock().unwrap().last().unwrap().0, 100);

    // MCP keeps the graph: 4 shares two words with the best hits.
    let mcp = server
        .tool("search_sessions", &json!({"query": "walrus"}))
        .await;
    assert!(ids(&mcp).contains(&id(4)), "{mcp}");
    // MCP asks with the threshold, and never clarifies.
    assert_eq!(index.asked.lock().unwrap().last().unwrap().1, Some(0.5));
    assert!(mcp.get("clarification").is_none(), "{mcp}");
}

/// M4: paraphrase mode pages past SEMANTIC_MAX_SESSIONS, up to the depth cap.
#[tokio::test]
async fn paraphrase_pages_go_past_the_hybrid_quota() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    let mut scored = Vec::new();
    for n in 1..=105 {
        plain.add(n, None, &format!("text {n}"), "").await;
        let score = if n <= 35 { 0.9 - n as f32 / 100.0 } else { 0.5 };
        scored.push((chunks(&records, n).await[0], score));
    }
    let (semantic, _) = common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let server = meaning(records, Some(semantic));

    let pages = pages(&server, json!({"query": "walrus", "mode": "paraphrase"})).await;
    let numbers: Vec<_> = pages.iter().map(|p| p["page"]["number"].clone()).collect();
    assert_eq!(numbers, (1..=10).map(|n| json!(n)).collect::<Vec<_>>());
    let found: Vec<Uuid> = pages.iter().flat_map(ids).collect();
    assert_eq!(found, (1..=100).map(id).collect::<Vec<_>>());
    assert!(pages.iter().all(|p| p["page"]["size"] == 10));

    let in_status = json!({"query": "walrus", "mode": "paraphrase", "status": ["done"]});
    assert!(ids(&server.search(in_status).await.ok()).is_empty());
}

/// M5: pages of 10, at most 10 of them.
#[tokio::test]
async fn pages_hold_ten_up_to_the_depth_cap() {
    let server = Server::new().await;
    for n in 1..=25 {
        server.add(n, None, "walrus", "").await;
    }
    let pages = pages(&server, json!({"query": "walrus", "mode": "keyword"})).await;
    let sizes: Vec<usize> = pages.iter().map(|p| ids(p).len()).collect();
    assert_eq!(sizes, [10, 10, 5]);
    assert_eq!(pages[2]["page"]["number"], 3);

    for n in 26..=105 {
        server.add(n, None, "walrus", "").await;
    }
    let pages = self::pages(&server, json!({"query": "walrus"})).await;
    assert_eq!(pages.len(), 10);
    assert_eq!(pages[9]["page"]["number"], 10);
    let found: Vec<Uuid> = pages.iter().flat_map(ids).collect();
    assert_eq!(found.len(), 100);
}

/// M6: a cursor is bound to the query, mode, status and project, and REST and
/// MCP cursors do not mix.
#[tokio::test]
async fn a_cursor_fits_only_its_own_search() {
    let server = Server::new().await;
    let web = server.project(ORG_A, 1).await;
    for n in 1..=11 {
        server.add(n, None, "walrus", "").await;
    }
    let first = server.search(json!({"query": "walrus"})).await.ok();
    let cursor = first["page"]["next_cursor"].clone();
    for other in [
        json!({"query": "walrus", "mode": "keyword"}),
        json!({"query": "walrus", "status": ["todo"]}),
        json!({"query": "walrus", "project_id": web}),
        json!({"query": "walruses"}),
    ] {
        let mut args = other;
        args["cursor"] = cursor.clone();
        let reply = server.search(args).await;
        reply.assert_error(400, "invalid_argument", Some("cursor"));
    }
    // Hybrid is the default, so naming it changes nothing.
    let same = json!({"query": "walrus", "mode": "hybrid", "cursor": cursor});
    assert_eq!(ids(&server.search(same).await.ok()), [id(11)]);

    let mcp_args = json!({"query": "walrus", "limit": 5});
    let mcp = server.tool("search_sessions", &mcp_args).await;
    let into_rest = json!({"query": "walrus", "cursor": mcp["next_cursor"]});
    let reply = server.search(into_rest).await;
    reply.assert_error(400, "invalid_argument", Some("cursor"));
    let into_mcp = json!({"query": "walrus", "cursor": cursor});
    let refused = server.tool("search_sessions", &into_mcp).await;
    assert_eq!(refused["error"]["field"], "cursor", "{refused}");
}

/// M8, M9: paraphrase never falls back to words; hybrid does, and says so.
#[tokio::test]
async fn without_meaning_paraphrase_fails_and_hybrid_degrades() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    plain.add(1, None, "walrus", "").await;
    let down = common::fakes::index_down(SemanticSettings::default()).await;
    for (semantic, reason) in [(None, "off"), (Some(down), "vector_index_unavailable")] {
        let server = meaning(records.clone(), semantic);
        let reply = server
            .search(json!({"query": "walrus", "mode": "paraphrase"}))
            .await;
        assert_eq!(reply.status, 503, "{reply:?}");
        assert_eq!(reply.body["error"]["code"], "semantic_unavailable");
        assert_eq!(reply.body["error"]["reason"], reason);
        assert!(!reply.body.to_string().contains("walrus"));

        let hybrid = server.search(json!({"query": "walrus"})).await;
        assert_eq!(
            hybrid.headers.contains_key("x-store-revision"),
            reason == "off"
        );
        let hybrid = hybrid.ok();
        assert_eq!(ids(&hybrid), [id(1)]);
        let meta = json!({"mode": "hybrid", "effective_mode": "keyword", "degraded_reason": reason, "paraphrase_threshold": 0.5});
        assert_eq!(hybrid["meta"], meta);
    }

    // A query without words in keyword mode says why nothing was found.
    let server = meaning(records, None);
    let empty = server
        .search(json!({"query": "và của", "mode": "keyword"}))
        .await
        .ok();
    assert_eq!(empty["items"], json!([]));
    assert_eq!(empty["meta"]["degraded_reason"], "no_keywords");
}

/// M10, M11, M12: the ticket item.
#[tokio::test]
async fn a_ticket_shows_its_title_text_and_dates() {
    let records = common::records().await;
    let server = Server::reading(records.clone(), records.clone());
    let long = format!("{} walrus", "filler ".repeat(400));
    named(
        &server,
        1,
        Value::Null,
        json!("walrus in the prompt"),
        json!("done"),
    )
    .await;
    named(
        &server,
        2,
        json!("  "),
        json!("asked"),
        json!("walrus in the answer"),
    )
    .await;
    named(&server, 3, json!("Long one"), json!("asked"), json!(long)).await;
    // No prompt: a meaning hit can only show the answer.
    named(
        &server,
        4,
        json!("Answer only"),
        json!(" "),
        json!("about sea mammals"),
    )
    .await;

    let found = server
        .search(json!({"query": "walrus", "mode": "keyword"}))
        .await
        .ok();
    let by_id = |n: u128| {
        let items = found["items"].as_array().unwrap();
        items
            .iter()
            .find(|i| i["ticket_id"] == json!(id(n)))
            .unwrap()
            .clone()
    };
    let one = by_id(1);
    assert_eq!(one["title"], "_");
    assert_eq!(
        one["content"],
        json!({"source": "prompt", "text": "walrus in the prompt"})
    );
    assert_eq!(one["created_at"], at(1));
    assert_eq!(one["updated_at"], at(2));
    let two = by_id(2);
    assert_eq!(two["title"], "_");
    assert_eq!(
        two["content"],
        json!({"source": "answer", "text": "walrus in the answer"})
    );
    let three = by_id(3);
    assert_eq!(three["title"], "Long one");
    assert_eq!(three["content"]["source"], "answer");
    let text = three["content"]["text"].as_str().unwrap();
    assert!(
        text.ends_with("walrus") && text.chars().count() <= 2000,
        "{text}"
    );
    assert!(long.ends_with(text));

    let meant = [(chunks(&records, 4).await[0], 0.8)];
    let (semantic, _) = common::fakes::suggest_scored(meant, SemanticSettings::default()).await;
    let server = meaning(records, Some(semantic));
    let found = server
        .search(json!({"query": "walrus", "mode": "paraphrase"}))
        .await
        .ok();
    let four = &found["items"][0];
    assert_eq!(four["title"], "Answer only");
    assert_eq!(
        four["content"],
        json!({"source": "answer", "text": "about sea mammals"})
    );
}

/// Sessions as similar as each other are cut by id, whatever order the index
/// gives them in.
#[tokio::test]
async fn equal_similarities_are_cut_by_id() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    let mut scored = Vec::new();
    for n in 1..=12 {
        plain.add(n, None, &format!("text {n}"), "").await;
    }
    for n in (1..=12).rev() {
        scored.push((chunks(&records, n).await[0], 0.8));
    }
    let (semantic, _) = common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let server = meaning(records, Some(semantic));
    // Hybrid keeps SEMANTIC_MAX_SESSIONS (10) of the 12.
    let found = server.search(json!({"query": "walrus"})).await.ok();
    assert_eq!(ids(&found), (1..=10).map(id).collect::<Vec<_>>());
}

/// The clarification of a REST search, or `null`.
async fn clarify(server: &Server, args: Value) -> Value {
    server.search(args).await.ok()["clarification"].clone()
}

/// C1, C4–C8: why a page 1 found nothing, without meaning.
#[tokio::test]
async fn an_empty_first_page_says_why() {
    let records = common::records().await;
    let server = meaning(records.clone(), None);
    server.add(1, None, "walrus pelican", "").await;
    server.add(2, None, "walrus heron", "").await;
    let failed = json!([{
        "kind": "status_snapshot", "session_id": id(1), "stream_epoch": id(1), "seq": 1,
        "status": "failed", "active_subagent": null, "at": at(9),
    }]);
    server.ingest(ORG_A, failed).await;
    let keyword = |query: &str| json!({"query": query, "mode": "keyword"});

    // C8: found.
    assert_eq!(clarify(&server, keyword("walrus")).await, Value::Null);

    // C1: both matches have another status.
    let mut done = keyword("walrus");
    done["status"] = json!(["done"]);
    let c = clarify(&server, done).await;
    assert_eq!(c["reason"], "filtered_out");
    assert_eq!(c["ask_for"], json!(["widen_status"]));
    assert_eq!(c["status_counts"], json!({"todo": 1, "failed": 1}));
    assert_eq!(c["candidates"], json!([]));

    // C4, C5, C6, and keyword mode never asks the index (best_similarity null).
    for (query, reason, ask_for) in [
        (
            "và của",
            "no_keywords",
            json!(["feature_or_screen", "error_message"]),
        ),
        (
            "zebra",
            "too_short",
            json!(["feature_or_screen", "time_range", "error_message"]),
        ),
        (
            "zebra giraffe",
            "no_match",
            json!([
                "feature_or_screen",
                "file_or_component",
                "expected_vs_actual",
                "project"
            ]),
        ),
    ] {
        let c = clarify(&server, keyword(query)).await;
        assert_eq!(c["reason"], reason, "{query}");
        assert_eq!(c["ask_for"], ask_for, "{query}");
        assert_eq!(c["best_similarity"], Value::Null);
        assert_eq!(c["threshold"], 0.5);
        assert_eq!(c["status_counts"], Value::Null);
    }

    // C7: the questions are used up, whatever else applies.
    let mut last = keyword("zebra");
    last["clarify_round"] = json!(2);
    let c = clarify(&server, last).await;
    assert_eq!(c["reason"], "give_up");
    assert_eq!(c["ask_for"], json!([]));

    // Page 2 never asks.
    for n in 3..=12 {
        server.add(n, None, "walrus", "").await;
    }
    let first = server.search(keyword("walrus")).await.ok();
    let mut next = keyword("walrus");
    next["cursor"] = first["page"]["next_cursor"].clone();
    // Page 2 finds nothing now: every walrus is gone.
    for n in 1..=12 {
        let turn = json!([{
            "kind": "turn_upserted", "session_id": id(n), "turn_id": id(n + 1000),
            "content_hash": "h2", "prompt": "gone", "summary": "",
            "created_at": at(n), "updated_at": at(n + 1),
        }]);
        server.ingest(ORG_A, turn).await;
    }
    let page2 = server.search(next).await.ok();
    assert_eq!(
        (&page2["items"], &page2["clarification"]),
        (&json!([]), &Value::Null)
    );

    // Without search by meaning, a hybrid search is not degraded, just keyword.
    let c = clarify(&server, json!({"query": "zebra giraffe"})).await;
    assert_eq!(c["reason"], "no_match");
}

/// C2, C3, C9, and C1 by meaning: near misses and a missing semantic branch.
#[tokio::test]
async fn near_misses_are_offered_not_returned() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    let ours = plain.project(ORG_A, 1).await;
    plain
        .add(1, Some(ours), "a large tusked sea mammal", "")
        .await;
    plain.add(2, None, "seals on ice", "").await;
    plain.add(3, None, "penguins", "").await;
    plain.add(4, None, "cold water birds", "").await;
    plain.add(5, None, "otters", "").await;
    plain.add(6, None, "krill", "").await;
    let scored = [
        (chunks(&records, 4).await[0], 0.48),
        (chunks(&records, 1).await[0], 0.45),
        (chunks(&records, 2).await[0], 0.40),
        (chunks(&records, 3).await[0], 0.38),
        (chunks(&records, 5).await[0], 0.36),
        // Below the floor: only its similarity could show, and it is not best.
        (chunks(&records, 6).await[0], 0.20),
    ];
    let (semantic, index) =
        common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(semantic));

    // C2: at most 3, best first; none is a result.
    let found = server
        .search(json!({"query": "walrus", "mode": "paraphrase"}))
        .await
        .ok();
    assert_eq!(found["items"], json!([]));
    // Asked without a minimum, to see below the threshold.
    assert_eq!(index.asked.lock().unwrap().last().unwrap().1, None);
    let c = &found["clarification"];
    assert_eq!(c["reason"], "near_miss");
    assert_eq!(
        c["ask_for"],
        json!(["confirm_candidate", "feature_or_screen", "error_message"])
    );
    assert_eq!(c["best_similarity"], 0.48);
    let candidates = c["candidates"].as_array().unwrap();
    let got: Vec<_> = candidates.iter().map(|c| c["ticket_id"].clone()).collect();
    assert_eq!(got, [id(4), id(1), id(2)].map(|i| json!(i)));
    assert_eq!(
        candidates[1],
        json!({"ticket_id": id(1), "title": "session 1", "similarity": 0.45,
               "snippet": "a large tusked sea mammal"})
    );

    // C9: outside the asked project, near misses are neither offered nor
    // counted: 4, the best, is not in `ours`.
    let theirs = json!({"query": "walrus", "mode": "paraphrase", "project_id": ours});
    let c = clarify(&server, theirs).await;
    assert_eq!(c["reason"], "near_miss");
    assert_eq!(c["best_similarity"], 0.45);
    assert_eq!(c["candidates"][0]["ticket_id"], json!(id(1)));
    assert_eq!(c["candidates"].as_array().unwrap().len(), 1);

    // C7 with near misses: no candidates once the questions are used up.
    let last = json!({"query": "walrus", "mode": "paraphrase", "clarify_round": 2});
    let c = clarify(&server, last).await;
    assert_eq!(
        (&c["reason"], &c["candidates"]),
        (&json!("give_up"), &json!([]))
    );
    assert_eq!(c["ask_for"], json!([]));
    let args = json!({"query": "seal walrus", "mode": "paraphrase"});
    let hidden = server.post_to(ORG_A, "sessions/search", &server.limited, args);
    let c = hidden.await.ok()["clarification"].clone();
    assert_eq!(c["reason"], "no_match");
    assert_eq!(c["best_similarity"], Value::Null);
    assert_eq!(c["candidates"], json!([]));

    // C1 by meaning: a session past the threshold, but with another status.
    let mut strong = scored;
    strong[0].1 = 0.9;
    let (semantic, _) = common::fakes::suggest_scored(strong, SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(semantic));
    let done = json!({"query": "walrus", "mode": "paraphrase", "status": ["done"]});
    let c = clarify(&server, done).await;
    assert_eq!(c["reason"], "filtered_out");
    assert_eq!(c["status_counts"], json!({"todo": 1}));
    // C8 by meaning alone.
    let found = json!({"query": "walrus", "mode": "paraphrase"});
    assert_eq!(clarify(&server, found).await, Value::Null);

    // The edges: the threshold is a result, the floor a near miss, below it nothing.
    let edges = [
        (chunks(&records, 1).await[0], 0.5),
        (chunks(&records, 2).await[0], 0.35),
        (chunks(&records, 3).await[0], 0.34),
    ];
    let (semantic, _) = common::fakes::suggest_scored(edges, SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(semantic));
    let found = server
        .search(json!({"query": "walrus", "mode": "paraphrase"}))
        .await
        .ok();
    assert_eq!(ids(&found), [id(1)]);
    let (semantic, _) =
        common::fakes::suggest_scored(edges[1..].to_vec(), SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(semantic));
    let c = clarify(&server, json!({"query": "walrus", "mode": "paraphrase"})).await;
    let got: Vec<_> = c["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["ticket_id"].clone())
        .collect();
    assert_eq!(got, [json!(id(2))]);
    let (semantic, _) =
        common::fakes::suggest_scored(edges[2..].to_vec(), SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(semantic));
    let c = clarify(&server, json!({"query": "walrus", "mode": "paraphrase"})).await;
    assert_eq!(
        (&c["reason"], &c["best_similarity"]),
        (&json!("no_match"), &json!(0.34))
    );

    // Paraphrase embeds the whole query: no keyword reason, even for stopwords.
    let (nothing, _) = common::fakes::suggest_scored([], SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(nothing));
    let c = clarify(&server, json!({"query": "và của", "mode": "paraphrase"})).await;
    assert_eq!(c["reason"], "no_match");

    // No candidates wanted: near misses are no reason either.
    let none = SemanticSettings {
        clarify_candidates: 0,
        ..SemanticSettings::default()
    };
    let (semantic, _) = common::fakes::suggest_scored(scored, none).await;
    let server = meaning(records.clone(), Some(semantic));
    let c = clarify(
        &server,
        json!({"query": "seal walrus", "mode": "paraphrase"}),
    )
    .await;
    assert_eq!(
        (&c["reason"], &c["candidates"]),
        (&json!("no_match"), &json!([]))
    );
    assert_eq!(c["best_similarity"], 0.48);

    // C3: hybrid without its semantic branch, and no keyword hit.
    let down = common::fakes::index_down(SemanticSettings::default()).await;
    let server = meaning(records, Some(down));
    let c = clarify(&server, json!({"query": "zebra giraffe"})).await;
    assert_eq!(c["reason"], "semantic_degraded");
    assert_eq!(c["ask_for"], json!(["exact_terms", "error_message"]));
}

// ------------------------------------------------------------ graph (G1–G4)

/// Passes everything on, and notes the chunk cap of each graph lookup.
struct Counted(Arc<dyn Records>, Mutex<Vec<usize>>);

#[async_trait]
impl RecordStore for Counted {
    async fn begin(&self, org: Uuid) -> StoreResult<Box<dyn RecordTx>> {
        self.0.begin(org).await
    }
    async fn check(&self) -> StoreResult<()> {
        self.0.check().await
    }
    async fn sessions(
        &self,
        org: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
    ) -> StoreResult<HashMap<Uuid, Arc<SessionView>>> {
        self.0.sessions(org, ids, filter).await
    }
    async fn locate_chunks(
        &self,
        org: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
    ) -> StoreResult<Vec<ChunkLocation>> {
        self.0.locate_chunks(org, ids, filter, status).await
    }
    async fn aliases(&self, org: Uuid, key: &str) -> StoreResult<Vec<String>> {
        self.0.aliases(org, key).await
    }
    async fn session(&self, org: Uuid, id: Uuid) -> StoreResult<Option<Arc<SessionView>>> {
        self.0.session(org, id).await
    }
    async fn project(&self, org: Uuid, id: Uuid) -> StoreResult<Option<ProjectRecord>> {
        self.0.project(org, id).await
    }
    async fn list_sessions(
        &self,
        org: Uuid,
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: usize,
    ) -> StoreResult<Vec<Arc<SessionView>>> {
        self.0
            .list_sessions(org, filter, status, after, limit)
            .await
    }
    async fn lookup_keywords(
        &self,
        org: Uuid,
        keys: &[String],
        filter: &SessionFilter,
        max_chunks: Option<usize>,
    ) -> StoreResult<KeywordLookup> {
        self.1.lock().unwrap().extend(max_chunks);
        self.0.lookup_keywords(org, keys, filter, max_chunks).await
    }
    async fn visible_chunks(&self, org: Uuid, filter: &SessionFilter) -> StoreResult<u64> {
        self.0.visible_chunks(org, filter).await
    }
    async fn revision(&self, org: Uuid) -> StoreResult<u64> {
        self.0.revision(org).await
    }
    async fn memory_bytes(&self) -> StoreResult<Option<u64>> {
        self.0.memory_bytes().await
    }
    async fn stats(&self) -> StoreResult<StoreStats> {
        self.0.stats().await
    }
}

/// A server whose search reads through a [`Counted`] store.
fn counted(
    records: Arc<dyn Records>,
    graph: GraphSettings,
    semantic: Option<SemanticSearch>,
) -> (Server, Arc<Counted>) {
    let store = Arc::new(Counted(records.clone(), Mutex::default()));
    let search = Search::new(store.clone(), Arc::new(KeepAll))
        .with_graph(graph)
        .with_semantic(semantic);
    (Server::asking(records, Arc::new(search)), store)
}

/// G1: a query with no keyword hit still links sessions, through meaning.
#[tokio::test]
async fn meaning_seeds_the_graph_too() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    plain.add(1, None, "pelican heron gull", "").await;
    // Shares two words with 1, but nothing with the query.
    plain.add(2, None, "pelican heron", "").await;
    plain.add(3, None, "puffin", "").await;
    let scored = [(chunks(&records, 1).await[0], 0.8)];
    let (semantic, _) = common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(semantic));

    let mcp = server
        .tool("search_sessions", &json!({"query": "seabirds"}))
        .await;
    assert_eq!(ids(&mcp), [id(1), id(2)], "{mcp}");
    // REST runs no graph.
    let rest = server.search(json!({"query": "seabirds"})).await.ok();
    assert_eq!(ids(&rest), [id(1)]);

    // Without semantic seeds, nothing is linked.
    let no_seeds = GraphSettings {
        semantic_seeds: 0,
        ..GraphSettings::default()
    };
    let scored = [(chunks(&records, 1).await[0], 0.8)];
    let (semantic, _) = common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let (server, _) = counted(records, no_seeds, Some(semantic));
    let mcp = server
        .tool("search_sessions", &json!({"query": "seabirds"}))
        .await;
    assert_eq!(ids(&mcp), [id(1)]);
}

/// G1: a session both lists found is direct, never also linked.
#[tokio::test]
async fn a_linked_session_is_never_also_direct() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    plain.add(1, None, "walrus pelican heron", "").await;
    plain.add(2, None, "pelican heron", "").await;
    plain.add(3, None, "pelican heron gull", "").await;
    // 2 is found by meaning too: it may not get graph points on top.
    let scored = [(chunks(&records, 2).await[0], 0.8)];
    let (semantic, _) = common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let server = meaning(records, Some(semantic));
    let mcp = server
        .tool("search_sessions", &json!({"query": "walrus"}))
        .await;
    let items = mcp["items"].as_array().unwrap();
    assert_eq!(ids(&mcp), [id(1), id(2), id(3)], "{mcp}");
    // 2 has only its similarity, so no matched keyword; 3 only words.
    assert_eq!(items[1]["matched_keywords"], json!([]));
    assert!(!items[2]["matched_keywords"].as_array().unwrap().is_empty());
}

/// G2: related sessions say the same thing, also in other words.
#[tokio::test]
async fn related_finds_by_meaning_too() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    plain
        .add(1, None, "login fails in the oauth callback", "")
        .await;
    plain
        .add(2, None, "refresh tokens for the oauth callback", "")
        .await;
    // No shared words with 1.
    plain
        .add(3, None, "sign-in breaks after redirect", "")
        .await;
    let source = chunks(&records, 1).await;
    let scored = [
        // The source is never related to itself.
        (source[0], 0.99),
        (chunks(&records, 3).await[0], 0.8),
    ];
    let (semantic, index) =
        common::fakes::suggest_scored(scored, SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(semantic));
    let related = server.get(&format!("{}/related", path(1))).await;
    assert!(
        !related.headers.contains_key("x-store-revision"),
        "standby index"
    );
    let related = related.ok();
    let found = ids(&related);
    assert!(
        found.contains(&id(2)) && found.contains(&id(3)),
        "{related}"
    );
    assert!(!found.contains(&id(1)));
    assert_eq!(*index.asked_vectors.lock().unwrap(), source);

    // Index down: the graph alone, and not complete.
    let down = common::fakes::index_down(SemanticSettings::default()).await;
    let server = meaning(records.clone(), Some(down));
    let related = server.get(&format!("{}/related", path(1))).await;
    assert!(!related.headers.contains_key("x-store-revision"));
    assert_eq!(ids(&related.ok()), [id(2)]);

    // Without search by meaning: the graph alone, and complete.
    let server = meaning(records, None);
    let related = server.get(&format!("{}/related", path(1))).await;
    assert!(related.headers.contains_key("x-store-revision"));
    assert_eq!(ids(&related.ok()), [id(2)]);
    // MCP keeps its shape.
    let mcp = server
        .tool("related_sessions", &json!({"session_id": id(1)}))
        .await;
    assert_eq!(ids(&mcp), [id(2)]);
}

/// G3: the key cap grows with the visible chunks, from 200.
#[tokio::test]
async fn the_key_cap_grows_with_the_org() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    plain.add(1, None, "walrus commonword rareword", "").await;
    // Shares `rareword` and `commonword` with 1, but no pair of words.
    plain.add(2, None, "rareword kiwi commonword", "").await;
    for n in 3..=252 {
        plain
            .add(n, None, &format!("commonword filler{n}"), "")
            .await;
    }
    let search = |server: Server| async move {
        server
            .tool("search_sessions", &json!({"query": "walrus"}))
            .await
    };
    // 252 visible chunks: 1% is below the floor of 200, so `commonword`,
    // in 252 chunks, is too common, and 2 shares one word only.
    let (server, store) = counted(records.clone(), GraphSettings::default(), None);
    assert_eq!(ids(&search(server).await), [id(1)]);
    assert_eq!(*store.1.lock().unwrap(), [200]);

    // The same org at a larger share: 252 chunks, so `commonword` counts.
    let all = GraphSettings {
        max_share: 1.0,
        ..GraphSettings::default()
    };
    let (server, store) = counted(records.clone(), all, None);
    assert_eq!(ids(&search(server).await), [id(1), id(2)]);
    assert_eq!(*store.1.lock().unwrap(), [252]);

    // ... but never past the ceiling.
    let low_ceiling = GraphSettings {
        max_share: 1.0,
        max_chunks_ceil: 200,
        ..GraphSettings::default()
    };
    let (server, store) = counted(records.clone(), low_ceiling, None);
    assert_eq!(ids(&search(server).await), [id(1)]);
    assert_eq!(*store.1.lock().unwrap(), [200]);

    // Rounded up: 0.9 × 252 = 226.8.
    let most = GraphSettings {
        max_share: 0.9,
        ..GraphSettings::default()
    };
    let (server, store) = counted(records.clone(), most, None);
    search(server).await;
    assert_eq!(*store.1.lock().unwrap(), [227]);

    // The count is of what the scope sees.
    let ours = plain.project(ORG_A, 1).await;
    plain.add(300, Some(ours), "walrus", "").await;
    let only = |p: Uuid| SessionFilter {
        projects: ProjectScope::Only([p].into()),
        retention: Arc::new(KeepAll),
    };
    assert_eq!(records.visible_chunks(ORG_A, &only(ours)).await.unwrap(), 1);
    assert_eq!(records.visible_chunks(ORG_A, &only(X)).await.unwrap(), 0);
}

/// G4: the graph list is cached per revision; a miss gives the same list.
#[tokio::test]
async fn the_graph_list_is_cached_until_a_change() {
    let records = common::records().await;
    let plain = Server::reading(records.clone(), records.clone());
    plain.add(1, None, "walrus pelican heron", "").await;
    plain.add(2, None, "walrus", "").await;
    for n in 3..=6 {
        plain.add(n, None, &format!("pelican heron n{n}"), "").await;
    }
    let (server, store) = counted(records.clone(), GraphSettings::default(), None);
    let graph_lookups = || store.1.lock().unwrap().len();
    let first = server
        .tool("search_sessions", &json!({"query": "walrus", "limit": 2}))
        .await;
    assert_eq!(graph_lookups(), 1);
    assert!(first["next_cursor"].is_string(), "{first}");
    let args = json!({"query": "walrus", "limit": 2, "cursor": first["next_cursor"]});
    let second = server.tool("search_sessions", &args).await;
    assert_eq!(graph_lookups(), 1, "page 2 recomputed the graph");
    let all: Vec<Uuid> = [ids(&first), ids(&second)].concat();
    assert_eq!(
        all,
        [1, 2, 3, 4].map(id),
        "pages 1 and 2 hold different sessions"
    );

    // A change elsewhere is a new revision: computed again, the same list.
    plain.add(99, None, "unrelated", "").await;
    let again = server
        .tool("search_sessions", &json!({"query": "walrus", "limit": 2}))
        .await;
    assert_eq!(graph_lookups(), 2);
    assert_eq!(ids(&again), ids(&first));

    // No cache: every page computes it, with the same pages.
    let off = GraphSettings {
        cache_entries: 0,
        ..GraphSettings::default()
    };
    let (uncached, store) = counted(records, off, None);
    let first = uncached
        .tool("search_sessions", &json!({"query": "walrus", "limit": 2}))
        .await;
    let args = json!({"query": "walrus", "limit": 2, "cursor": first["next_cursor"]});
    let second = uncached.tool("search_sessions", &args).await;
    assert_eq!(store.1.lock().unwrap().len(), 2);
    assert_eq!([ids(&first), ids(&second)].concat(), all);

    // Another scope is another key: a narrower one never sees the broad list.
    let ours = plain.project(ORG_A, 1).await;
    plain.add(7, Some(ours), "walrus pelican heron", "").await;
    let broad = server
        .tool("search_sessions", &json!({"query": "walrus"}))
        .await;
    assert!(ids(&broad).contains(&id(3)), "{broad}");
    let cached = server;
    let narrow = json!({"query": "walrus", "project_id": ours});
    let narrow = cached.tool("search_sessions", &narrow).await;
    assert_eq!(ids(&narrow), [id(7)], "{narrow}");
}
