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
    auth::{Clock, provider::ProviderRegistry, sst},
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
        search::Search,
        semantic::SemanticSettings,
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

/// Minute `m` of a fixed hour in the past.
fn at(m: u128) -> String {
    format!("2026-01-05T10:{m:02}:00Z")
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

fn ids(body: &Value) -> Vec<Uuid> {
    let items = body["items"].as_array().unwrap().iter();
    let ids = items.map(|i| serde_json::from_value(i["session_id"].clone()).unwrap());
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

    let found = server.search(json!({"query": "loi dang nhap"})).await.ok();
    assert_eq!(ids(&found), [id(1), id(2)]);
    assert_eq!(found["next_cursor"], Value::Null);
    let hit = &found["items"][0];
    assert_eq!(hit["matched_keywords"], json!(["lỗi", "nhập"]));
    assert_eq!(hit["project_id"], json!(web));
    assert_eq!(hit["status"], "todo");
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(snippet.contains("Lỗi đăng nhập") && snippet.chars().count() <= 300);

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

    let first = server.search(json!({"query": "walrus", "limit": 2})).await;
    let first = first.ok();
    let cursor = &first["next_cursor"];
    let args = json!({"query": "walrus", "limit": 20, "cursor": cursor});
    let rest = server.search(args).await.ok();
    assert_eq!([ids(&first), ids(&rest)].concat(), [1, 2, 3, 4, 5].map(id));
    assert_eq!(rest["next_cursor"], Value::Null);
    let other = json!({"query": "penguin", "cursor": cursor});
    let reply = server.search(other).await;
    reply.assert_error(400, "invalid_argument", Some("cursor"));

    let first = server.get("sessions?limit=2").await.ok();
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = server.get(&format!("sessions?cursor={cursor}")).await.ok();
    assert_eq!([ids(&first), ids(&rest)].concat(), [5, 4, 3, 2, 1].map(id));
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
        (json!({"query": "a", "limit": 0}), "limit"),
        (json!({"query": "a", "limit": 21}), "limit"),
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
    let longest = json!({"query": "ỗ".repeat(500), "limit": 20});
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
    for args in [
        json!({"query": "lỗi đăng nhập", "limit": 3, "status": ["todo", "idle"]}),
        json!({"query": "oauth", "project_id": web}),
        json!({"query": "oauth", "limit": 21}),
        json!({"query": "oauth", "project_id": X}),
    ] {
        let rest = server.search(args.clone()).await.body;
        assert_eq!(rest, server.tool("search_sessions", &args).await);
    }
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

    let mut args = json!({"query": "vì sao đăng nhập lặp lại", "limit": 1});
    for n in [2, 1] {
        let rest = server.search(args.clone()).await.ok();
        assert_eq!(ids(&rest), [id(n)]);
        assert_eq!(rest["items"][0]["matched_keywords"], json!([]));
        let snippet = rest["items"][0]["snippet"].as_str().unwrap();
        assert!(snippet.starts_with(text), "{snippet}");
        assert_eq!(rest, server.tool("search_sessions", &args).await);
        args["cursor"] = rest["next_cursor"].clone();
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
        })
    }
    async fn related(&self, _: &QueryScope, _: RelatedRequest) -> Result<RelatedPage, QueryError> {
        unreachable!()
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
        assert_eq!(reply.body, json!({"items": [], "next_cursor": null}));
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
    for n in [1, 2] {
        server.add(n, None, "walrus-text", "walrus-summary").await;
    }
    let args = json!({"query": "walrus", "limit": 1});
    let cursor = server.search(args).await.ok()["next_cursor"].clone();
    let cursor = cursor.as_str().unwrap();
    for (args, status) in [
        (json!({"query": "walrus", "cursor": cursor}), 200),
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
    let tokens = [&server.personal, &server.local];
    for forbidden in ["walrus", cursor, list_cursor, tokens[0], tokens[1]] {
        assert!(!logs.contains(forbidden), "{forbidden} in {logs}");
    }
}
