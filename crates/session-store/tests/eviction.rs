//! The memory cap and eviction (spec 02 CAP-6), over HTTP (REST and `/mcp`)
//! where possible.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::Body,
    http::{Request, header},
};
use chrono::{DateTime, Duration, Utc};
use http_body_util::BodyExt;
use rand::{Rng, SeedableRng, rngs::StdRng};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use session_store::{
    auth::{Clock, provider::ProviderRegistry, sst},
    config::SessionStoreConfig,
    domain::{EvictionKey, Payload, SessionStatus, eviction_key},
    http, in_memory_state,
    state::AppState,
};
use tower::ServiceExt;
use uuid::Uuid;

const ORG_A: Uuid = Uuid::from_u128(0xA);
const ORG_B: Uuid = Uuid::from_u128(0xB);
const ORGS: [Uuid; 2] = [ORG_A, ORG_B];
const EPOCH: Uuid = Uuid::from_u128(0xE1);
/// What the store adds for each evicted id it remembers.
const EVICTED_ID_BYTES: u64 = 27;

const fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// The turn of session `n`.
const fn turn_id(n: u128) -> Uuid {
    Uuid::from_u128(n | 1 << 64)
}

fn at(second: i64) -> String {
    let base: DateTime<Utc> = "2026-12-09T10:00:00Z".parse().unwrap();
    (base + Duration::seconds(second)).to_rfc3339()
}

// --------------------------------------------------------------- events

/// `n` written with letters only, `len` of them, so that every number is one
/// word that shares nothing with the others.
fn letters(mut n: u128, len: usize) -> String {
    let mut out = vec![b'a'; len];
    for byte in out.iter_mut().rev() {
        *byte = b'a' + (n % 26) as u8;
        n /= 26;
    }
    String::from_utf8(out).unwrap()
}

/// The word only session `n` has.
fn own_word(n: u128) -> String {
    format!("zq{}x", letters(n, 5))
}

/// `words` words of session `n` alone: every session of the same `words` has
/// the same estimated size.
fn own_text(n: u128, words: usize) -> String {
    // Stemming leaves a final `x` alone.
    let words = (0..words).map(|i| format!("{}{}x", own_word(n), letters(i as u128, 3)));
    words.collect::<Vec<_>>().join(" ")
}

fn upserted(n: u128) -> Value {
    json!({
        "kind": "session_upserted", "session_id": id(n), "project_id": null, "name": "n",
        "executor": "CLAUDE_CODE", "created_at": at(0), "updated_at": at(0),
    })
}

fn turn(n: u128, text: &str) -> Value {
    json!({
        "kind": "turn_upserted", "session_id": id(n), "turn_id": turn_id(n),
        "content_hash": sst::sha256_hex(text), "prompt": text, "summary": null,
        "created_at": at(0), "updated_at": at(0),
    })
}

fn snapshot(n: u128, status: &str, second: i64) -> Value {
    json!({
        "kind": "status_snapshot", "session_id": id(n), "stream_epoch": EPOCH, "seq": 1,
        "status": status, "active_subagent": null, "at": at(second),
    })
}

fn deleted(n: u128) -> Value {
    json!({"kind": "session_deleted", "session_id": id(n)})
}

/// Session `n` with one turn of `text`, in `status` since `second`; `todo`
/// sends no status.
fn session_with(n: u128, status: &str, second: i64, text: &str) -> Vec<Value> {
    let mut events = vec![upserted(n), turn(n, text)];
    if status != "todo" {
        events.push(snapshot(n, status, second));
    }
    events
}

/// A session of the standard size.
fn session(n: u128, status: &str, second: i64) -> Vec<Value> {
    session_with(n, status, second, &own_text(n, WORDS))
}

const WORDS: usize = 60;

// -------------------------------------------------------------- harness

struct Server {
    app: Router,
    /// The production wiring, as `run` builds it.
    state: AppState,
    /// Local server and personal token of each org.
    local: [String; 2],
    personal: [String; 2],
}

#[derive(Debug)]
struct Reply {
    status: u16,
    revision: Option<u64>,
    content_type: String,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_default()
    }

    #[track_caller]
    fn outcomes(&self) -> Vec<String> {
        assert_eq!(self.status, 200, "{self:?}");
        let body = self.json();
        let results = body["results"].as_array().unwrap().iter();
        results
            .map(|r| r["outcome"].as_str().unwrap().into())
            .collect()
    }

    #[track_caller]
    fn assert_storage_full(&self) {
        assert_eq!(self.status, 507, "{self:?}");
        let body = self.json();
        assert_eq!(body["error"]["code"], "storage_full");
        assert_eq!(body["error"].get("index"), None, "{self:?}");
    }

    fn ids(&self) -> Vec<Uuid> {
        let body = self.json();
        let items = body["items"].as_array().unwrap().iter();
        // REST search names a session `ticket_id`, the other reads `session_id`.
        let id = |i: &Value| i.get("ticket_id").unwrap_or(&i["session_id"]).clone();
        let ids = items.map(|i| serde_json::from_value(id(i)).unwrap());
        ids.collect()
    }
}

impl Server {
    fn new(max_bytes: u64) -> Self {
        let secrets: [String; 4] =
            std::array::from_fn(|_| sst::generate().expose_secret().to_owned());
        let token = |i: usize, org: Uuid, kind: &str| {
            json!({
                "id": id(i as u128 + 1), "name": "t", "org_id": org, "kind": kind,
                "sha256": sst::sha256_hex(&secrets[i]), "all_projects": true,
            })
        };
        let tenancy = json!({
            "orgs": [{"id": ORG_A, "name": "A"}, {"id": ORG_B, "name": "B"}],
            "tokens": [
                token(0, ORG_A, "local_server"),
                token(1, ORG_B, "local_server"),
                token(2, ORG_A, "personal"),
                token(3, ORG_B, "personal"),
            ],
        });
        let vars = [
            ("SESSION_STORE_CONFIG", "unused".to_owned()),
            ("SESSION_STORE_PUBLIC_URL", "http://localhost".to_owned()),
            ("SESSION_STORE_JWT_SECRET", "A".repeat(44)),
            ("SESSION_STORE_MAX_BYTES", max_bytes.to_string()),
        ];
        let cfg = SessionStoreConfig::from_vars(vars.map(|(k, v)| (k.to_owned(), v))).unwrap();
        let tenancy = serde_json::from_value(tenancy).unwrap();
        let state = in_memory_state(&cfg, &tenancy, ProviderRegistry::default(), Clock::system());
        let [local_a, local_b, personal_a, personal_b] = secrets;
        Self {
            app: http::router(state.clone()),
            state,
            local: [local_a, local_b],
            personal: [personal_a, personal_b],
        }
    }

    fn org(org: Uuid) -> usize {
        ORGS.iter().position(|o| *o == org).unwrap()
    }

    async fn request(&self, method: &str, uri: &str, token: Option<&str>, body: Value) -> Reply {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        let res = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let headers = res.headers();
        let revision = headers.get("x-store-revision");
        let revision = revision.map(|v| v.to_str().unwrap().parse().unwrap());
        let content_type = headers.get(header::CONTENT_TYPE);
        let content_type = content_type.map_or("", |v| v.to_str().unwrap()).to_owned();
        let status = res.status().as_u16();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            revision,
            content_type,
            text: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    async fn post_events(&self, org: Uuid, events: Vec<Value>, backfill: bool) -> Reply {
        let uri = format!("/v1/orgs/{org}/events");
        let body = json!({"events": events, "backfill": backfill});
        let token = &self.local[Self::org(org)];
        self.request("POST", &uri, Some(token), body).await
    }

    async fn send(&self, events: impl IntoIterator<Item = Value>) -> Reply {
        self.post_events(ORG_A, events.into_iter().collect(), false)
            .await
    }

    #[track_caller]
    fn apply(&self, events: impl IntoIterator<Item = Value>) -> impl Future<Output = Reply> {
        let events: Vec<Value> = events.into_iter().collect();
        async move {
            let reply = self.send(events).await;
            assert!(reply.outcomes().iter().all(|o| o == "applied"), "{reply:?}");
            reply
        }
    }

    async fn read(&self, org: Uuid, path: &str) -> Reply {
        let uri = format!("/v1/orgs/{org}/{path}");
        let token = &self.personal[Self::org(org)];
        self.request("GET", &uri, Some(token), Value::Null).await
    }

    async fn search(&self, org: Uuid, query: &str) -> Reply {
        let uri = format!("/v1/orgs/{org}/sessions/search");
        let token = &self.personal[Self::org(org)];
        let body = json!({"query": query});
        self.request("POST", &uri, Some(token), body).await
    }

    /// `search_sessions` over the mounted `/mcp`: the ids it found.
    async fn mcp_search(&self, org: Uuid, query: &str) -> Vec<Uuid> {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": "search_sessions", "arguments": {"query": query, "limit": 20},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        });
        let token = &self.personal[Self::org(org)];
        let req = Request::post("/mcp")
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "search_sessions")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), 200);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{result}");
        let items = result["structuredContent"]["items"].as_array().unwrap();
        let ids = items.iter().map(|i| i["session_id"].clone());
        ids.map(|id| serde_json::from_value(id).unwrap()).collect()
    }

    /// Every session of the org, read page by page over HTTP.
    async fn listed(&self, org: Uuid) -> BTreeSet<Uuid> {
        let mut found = BTreeSet::new();
        let mut path = "sessions?limit=20".to_owned();
        loop {
            let reply = self.read(org, &path).await;
            assert_eq!(reply.status, 200, "{reply:?}");
            found.extend(reply.ids());
            match reply.json()["next_cursor"].as_str() {
                Some(cursor) => path = format!("sessions?limit=20&cursor={cursor}"),
                None => return found,
            }
        }
    }

    async fn bytes(&self) -> u64 {
        self.state.ingest.memory_bytes().await.unwrap().unwrap()
    }

    async fn revision(&self, org: Uuid) -> u64 {
        self.read(org, "sessions?limit=1").await.revision.unwrap()
    }

    async fn metrics(&self) -> String {
        let reply = self.request("GET", "/metrics", None, Value::Null).await;
        assert_eq!(reply.status, 200, "{reply:?}");
        assert!(reply.content_type.starts_with("text/plain"), "{reply:?}");
        reply.text
    }

    /// The value of one line of `/metrics`.
    async fn metric(&self, line: &str) -> u64 {
        let text = self.metrics().await;
        let found = text
            .lines()
            .find_map(|l| l.strip_prefix(line)?.strip_prefix(' '));
        found
            .unwrap_or_else(|| panic!("no {line} in {text}"))
            .parse()
            .unwrap()
    }
}

/// The estimated size of a session of the standard size, alone in a store.
async fn session_size() -> u64 {
    let server = Server::new(u64::MAX >> 1);
    server.apply(session(1, "done", 0)).await;
    server.bytes().await
}

/// A store with room for five sessions of the standard size, and half of one.
async fn room_for_five() -> (Server, u64) {
    let size = session_size().await;
    (Server::new(5 * size + size / 2), size)
}

// ---------------------------------------------------------------- order

#[tokio::test]
async fn below_the_cap_nothing_is_evicted() {
    let (server, _) = room_for_five().await;
    for n in 1..=5 {
        server.apply(session(n, "done", n as i64)).await;
    }
    assert_eq!(server.listed(ORG_A).await.len(), 5);
    let evicted = "session_store_evicted_sessions_total{status=\"done\"}";
    assert_eq!(server.metric(evicted).await, 0);
}

#[tokio::test]
async fn done_go_oldest_first_then_idle_and_failed_together() {
    let (server, size) = room_for_five().await;
    let max = 5 * size + size / 2;
    server
        .apply(
            [
                session(1, "done", 50),
                session(2, "done", 10),
                session(3, "idle", 20),
                session(4, "failed", 5),
                session(5, "running", 0),
            ]
            .concat(),
        )
        .await;
    assert_eq!(server.bytes().await, 5 * size);

    // Each new session takes the place of one.
    for (n, gone) in (10..).zip([2, 1, 4, 3]) {
        let before = server.listed(ORG_A).await;
        server.apply(session(n, "todo", 0)).await;
        let after = server.listed(ORG_A).await;
        let lost: Vec<_> = before.difference(&after).copied().collect();
        assert_eq!(lost, [id(gone)], "adding {n}");
        assert!(after.contains(&id(n)));
        let bytes = server.bytes().await;
        assert!(bytes <= max, "{bytes} > {max}");
        assert_eq!(
            server
                .read(ORG_A, &format!("sessions/{}", id(gone)))
                .await
                .status,
            404
        );
    }

    // Only `todo` and `running` are left.
    let (before, bytes, revision) = (
        server.listed(ORG_A).await,
        server.bytes().await,
        server.revision(ORG_A).await,
    );
    server
        .send(session(20, "todo", 0))
        .await
        .assert_storage_full();
    assert_eq!(server.listed(ORG_A).await, before);
    assert_eq!(server.bytes().await, bytes);
    assert_eq!(server.revision(ORG_A).await, revision);
    assert_eq!(server.metric("session_store_storage_full_total").await, 1);
    for (status, count) in [("done", 2), ("idle", 1), ("failed", 1)] {
        let line = format!("session_store_evicted_sessions_total{{status=\"{status}\"}}");
        assert_eq!(server.metric(&line).await, count, "{status}");
    }

    // A delete frees room.
    assert_eq!(server.apply([deleted(5)]).await.outcomes(), ["applied"]);
    server.apply(session(20, "todo", 0)).await;
}

#[tokio::test]
async fn equal_age_goes_by_org_then_session_and_the_loser_gets_a_revision() {
    let (server, _) = room_for_five().await;
    server.apply(session(0x90, "done", 0)).await;
    let b = server
        .post_events(ORG_B, session(0x10, "idle", 100), false)
        .await;
    assert_eq!(b.outcomes(), ["applied"; 3]);
    let b = server
        .post_events(ORG_B, session(0x11, "done", 0), false)
        .await;
    assert_eq!(b.outcomes(), ["applied"; 3]);
    server.apply(session(0x20, "done", 0)).await;
    server.apply(session(0x30, "running", 0)).await;

    // Org A < org B, then 0x20 < 0x90.
    let order = [(ORG_A, 0x20), (ORG_A, 0x90), (ORG_B, 0x11), (ORG_B, 0x10)];
    for (n, (org, gone)) in (1..).zip(order) {
        let (a, b) = (server.revision(ORG_A).await, server.revision(ORG_B).await);
        let reply = server.apply(session(n, "todo", 0)).await;
        assert!(!server.listed(org).await.contains(&id(gone)), "{n}");
        // The ingesting org's rises by one in all; the loser's by one.
        assert_eq!(reply.revision, Some(a + 1));
        assert_eq!(server.revision(ORG_A).await, a + 1);
        let lost = u64::from(org == ORG_B);
        assert_eq!(server.revision(ORG_B).await, b + lost, "{n}");
    }
    assert!(server.listed(ORG_B).await.is_empty());
}

#[tokio::test]
async fn a_session_of_the_batch_itself_can_be_evicted() {
    let (server, _) = room_for_five().await;
    for n in 1..=5 {
        server.apply(session(n, "todo", 0)).await;
    }
    let reply = server.apply(session(9, "done", 0)).await;
    assert_eq!(reply.outcomes(), ["applied"; 3]);
    assert!(!server.listed(ORG_A).await.contains(&id(9)));
    assert_eq!(
        server.search(ORG_A, &own_text(9, 1)).await.ids(),
        Vec::<Uuid>::new()
    );
}

// ----------------------------------------------------------- refusals

#[tokio::test]
async fn evicting_all_is_not_enough() {
    let (server, size) = room_for_five().await;
    server
        .apply([session(1, "done", 0), session(2, "idle", 0)].concat())
        .await;
    let (bytes, revision) = (server.bytes().await, server.revision(ORG_A).await);

    let big = own_text(3, WORDS * 7);
    let reply = server.send(session_with(3, "todo", 0, &big)).await;
    reply.assert_storage_full();
    assert_eq!(server.listed(ORG_A).await, [id(1), id(2)].into());
    assert_eq!(server.bytes().await, bytes);
    assert_eq!(server.revision(ORG_A).await, revision);
    assert_eq!(server.search(ORG_A, &own_text(1, 1)).await.ids(), [id(1)]);

    // A batch that does not raise usage is never refused, even at the cap.
    server.apply([deleted(1), deleted(2)]).await;
    for n in 4..=8 {
        server.apply(session(n, "running", 0)).await;
    }
    assert_eq!(server.bytes().await, 5 * size);
    server
        .send(session(9, "todo", 0))
        .await
        .assert_storage_full();
    let shorter = own_text(4, WORDS / 2);
    server.apply([turn(4, &shorter)]).await;
    assert!(server.bytes().await < 5 * size);

    // A delete at the cap is applied and makes room.
    assert_eq!(server.apply([deleted(5)]).await.outcomes(), ["applied"]);
    assert!(!server.listed(ORG_A).await.contains(&id(5)));
    server.apply(session(9, "todo", 0)).await;
    assert!(server.listed(ORG_A).await.contains(&id(9)));
}

// ------------------------------------------------------- evicted ids

#[tokio::test]
async fn events_of_an_evicted_session_change_nothing_until_a_backfill() {
    let (server, _) = room_for_five().await;
    for n in 1..=5 {
        server.apply(session(n, "todo", 0)).await;
    }
    // Evicts itself.
    server.apply(session(9, "done", 0)).await;
    let bytes = server.bytes().await;

    let ordinary = [
        turn(9, "changed"),
        json!({
            "kind": "status_changed", "session_id": id(9), "stream_epoch": EPOCH, "seq": 2,
            "status": "todo", "active_subagent": null, "at": at(1),
        }),
        upserted(9),
        json!({"kind": "session_moved", "session_id": id(9), "project_id": null}),
        snapshot(9, "running", 9),
        json!({"kind": "project_upserted", "local_project_id": id(0x77), "name": "p",
               "updated_at": at(0)}),
    ];
    let reply = server.send(ordinary).await;
    let mut expected = vec!["evicted"; 5];
    expected.push("applied");
    assert_eq!(reply.outcomes(), expected);
    assert!(!server.listed(ORG_A).await.contains(&id(9)));
    assert!(server.bytes().await > bytes, "the project was applied");

    // A backfill brings it back whole, once there is room.
    server.apply([deleted(1)]).await;
    let reply = server.post_events(ORG_A, session(9, "done", 0), true).await;
    assert_eq!(reply.outcomes(), ["applied"; 3]);
    let got = server.read(ORG_A, &format!("sessions/{}", id(9))).await;
    assert_eq!(got.status, 200, "{got:?}");
    let got = got.json();
    assert_eq!(got["session"]["status"], "done");
    assert_eq!(got["turns"][0]["turn_id"], json!(turn_id(9)));
    assert_eq!(server.search(ORG_A, &own_text(9, 1)).await.ids(), [id(9)]);
}

#[tokio::test]
async fn deleting_an_evicted_session_forgets_its_id() {
    let size = session_size().await;
    let server = Server::new(size + size / 2);
    server.apply(session(1, "done", 0)).await;
    server.apply(session(2, "todo", 0)).await;
    assert!(server.listed(ORG_A).await.contains(&id(2)));
    let bytes = server.bytes().await;

    assert_eq!(server.send([turn(1, "x")]).await.outcomes(), ["evicted"]);
    assert_eq!(server.apply([deleted(1)]).await.outcomes(), ["applied"]);
    assert_eq!(server.bytes().await, bytes - EVICTED_ID_BYTES);
    let reply = server.send([turn(1, "x")]).await;
    assert_eq!(reply.status, 404, "{reply:?}");
    assert_eq!(reply.json()["error"]["index"], 0);
}

// -------------------------------------------------------------- metrics

#[tokio::test]
async fn metrics_need_no_auth_and_hold_no_ids() {
    let (server, _) = room_for_five().await;
    for n in 1..=7 {
        server.apply(session(n, "done", n as i64)).await;
    }
    server.search(ORG_A, &own_text(7, 1)).await;
    server.search(ORG_A, "nothing").await;
    let ready = server.request("GET", "/readyz", None, Value::Null).await;

    let text = server.metrics().await;
    let memory = server.metric("session_store_memory_bytes").await;
    assert_eq!(json!(memory), ready.json()["memory_bytes"]);
    let max = server.metric("session_store_memory_max_bytes").await;
    assert_eq!(json!(max), ready.json()["max_bytes"]);
    assert_eq!(server.metric("session_store_sessions").await, 5);
    let evicted = "session_store_evicted_sessions_total{status=\"done\"}";
    assert_eq!(server.metric(evicted).await, 2);
    let searches = "session_store_search_duration_seconds_count";
    assert_eq!(server.metric(searches).await, 2);
    let searches = "session_store_search_duration_seconds_bucket{le=\"+Inf\"}";
    assert_eq!(server.metric(searches).await, 2);
    for n in 1..=7 {
        assert!(!text.contains(&id(n).to_string()), "{text}");
    }
    for org in ORGS {
        assert!(!text.contains(&org.to_string()), "{text}");
    }
}

// ------------------------------------------------------------- at scale

const STATUSES: [(&str, u32); 6] = [
    ("done", 40),
    ("idle", 25),
    ("failed", 20),
    ("running", 2),
    ("todo", 2),
    ("pending", 1),
];

struct Generated {
    org: Uuid,
    n: u128,
    status: SessionStatus,
    second: i64,
    text: String,
}

impl Generated {
    fn key(&self) -> Option<EvictionKey> {
        let since: DateTime<Utc> = at(self.second).parse().unwrap();
        let payload = Payload::chunk(
            self.org,
            id(self.n),
            Uuid::nil(),
            self.status,
            "x",
            None,
            since,
        );
        eviction_key(&payload)
    }

    fn events(&self) -> Vec<Value> {
        session_with(self.n, self.status.as_str(), self.second, &self.text)
    }
}

/// Sessions of both orgs in random statuses and ages, with natural-like text:
/// words of a shared vocabulary, and one of their own.
fn generate(count: u128, seed: u64) -> Vec<Generated> {
    let mut rng = StdRng::seed_from_u64(seed);
    let total: u32 = STATUSES.iter().map(|(_, w)| w).sum();
    (1..=count)
        .map(|n| {
            let mut pick = rng.random_range(0..total);
            let (status, _) = STATUSES
                .iter()
                .find(|(_, w)| {
                    let found = pick < *w;
                    pick = pick.saturating_sub(*w);
                    found
                })
                .unwrap();
            let words = rng.random_range(20..80);
            let mut text: Vec<String> = (0..words)
                .map(|_| {
                    let w = 3000f64.powf(rng.random::<f64>()) as u128;
                    format!("v{}", letters(w, 3))
                })
                .collect();
            text.push(own_word(n));
            Generated {
                org: ORGS[((n - 1) / 10 % 2) as usize],
                n,
                status: serde_json::from_value(json!(status)).unwrap(),
                // Few distinct ages, so that ties happen.
                second: rng.random_range(0..200),
                text: text.join(" "),
            }
        })
        .collect()
}

const CAP: u64 = 2 << 20;

/// Sends the sessions of each org in batches of 10, checking each commit.
/// Returns what is left in each org.
async fn ingest_all(server: &Server, sessions: &[Generated]) -> [BTreeSet<Uuid>; 2] {
    let mut keys: HashMap<Uuid, Option<EvictionKey>> = HashMap::new();
    for (i, batch) in sessions.chunks(10).enumerate() {
        let org = ORGS[i % 2];
        let mut before: Vec<Uuid> = Vec::new();
        for org in ORGS {
            before.extend(server.listed(org).await);
        }
        for s in batch {
            keys.insert(id(s.n), s.key());
            before.push(id(s.n));
        }
        let events = batch.iter().flat_map(|s| s.events()).collect();
        let reply = server.post_events(org, events, false).await;
        assert!(reply.outcomes().iter().all(|o| o == "applied"));

        let bytes = server.bytes().await;
        assert!(bytes <= CAP, "{bytes} > {CAP}");
        let mut after = BTreeSet::new();
        for org in ORGS {
            after.extend(server.listed(org).await);
        }
        let lost: Vec<Uuid> = before.into_iter().filter(|s| !after.contains(s)).collect();
        // Every session lost comes before every evictable one kept.
        let latest_lost = lost.iter().map(|s| keys[s].expect("evictable")).max();
        let first_kept = after.iter().filter_map(|s| keys[s]).min();
        if let (Some(lost), Some(kept)) = (latest_lost, first_kept) {
            assert!(lost < kept, "{lost:?} evicted before {kept:?}");
        }
    }
    let mut left = [BTreeSet::new(), BTreeSet::new()];
    for (i, org) in ORGS.into_iter().enumerate() {
        left[i] = server.listed(org).await;
    }
    left
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_times_the_cap_keeps_the_first_in_order_out() {
    let sessions = generate(700, 6);
    let server = Server::new(CAP);
    let left = ingest_all(&server, &sessions).await;

    let all: Vec<&Generated> = sessions.iter().collect();
    let evicted: Vec<&&Generated> = all
        .iter()
        .filter(|s| !left[Server::org(s.org)].contains(&id(s.n)))
        .collect();
    assert!(evicted.len() > 200, "only {} evicted", evicted.len());

    // Reads see none of them.
    for org in ORGS {
        assert_eq!(server.listed(org).await, left[Server::org(org)]);
    }
    for s in evicted.iter().step_by(10) {
        let got = server.read(s.org, &format!("sessions/{}", id(s.n))).await;
        assert_eq!(got.status, 404, "{got:?}");
        assert_eq!(
            server.search(s.org, &own_word(s.n)).await.ids(),
            Vec::<Uuid>::new()
        );
    }
    let evicted_ids: BTreeSet<Uuid> = evicted.iter().map(|s| id(s.n)).collect();
    for s in all
        .iter()
        .filter(|s| !evicted_ids.contains(&id(s.n)))
        .step_by(10)
    {
        // Then the sessions that share words with it.
        let found = server.search(s.org, &own_word(s.n)).await.ids();
        assert_eq!(found.first(), Some(&id(s.n)));
        assert!(found.iter().all(|r| !evicted_ids.contains(r)), "{found:?}");
        let related = server
            .read(s.org, &format!("sessions/{}/related", id(s.n)))
            .await;
        let related = related.ids();
        assert!(
            related.iter().all(|r| !evicted_ids.contains(r)),
            "{related:?}"
        );
        let found = server.search(s.org, &s.text[..40]).await.ids();
        assert!(found.iter().all(|r| !evicted_ids.contains(r)), "{found:?}");
    }

    // `/metrics` counts them.
    for status in [
        SessionStatus::Done,
        SessionStatus::Idle,
        SessionStatus::Failed,
    ] {
        let count = evicted.iter().filter(|s| s.status == status).count() as u64;
        let line = format!("session_store_evicted_sessions_total{{status=\"{status}\"}}");
        assert_eq!(server.metric(&line).await, count, "{status}");
    }
    let kept = (left[0].len() + left[1].len()) as u64;
    assert_eq!(server.metric("session_store_sessions").await, kept);

    // The same events give the same store.
    let again = Server::new(CAP);
    assert_eq!(ingest_all(&again, &sessions).await, left);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_never_meet_an_evicted_session() {
    let sessions = generate(400, 7);
    let server = Arc::new(Server::new(CAP / 2));
    let done = Arc::new(AtomicBool::new(false));
    let checked = Arc::new(AtomicUsize::new(0));
    let searches = Arc::new(AtomicUsize::new(0));
    // A keyword of a missing session would make search fail: it reads the
    // text of every chunk it ranks.
    let query = "vaab vaac vaad vaae vaaf vaag vaah vaba vbaa";
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (server, done, checked, searches) = (
                server.clone(),
                done.clone(),
                checked.clone(),
                searches.clone(),
            );
            tokio::spawn(async move {
                while !done.load(Ordering::Relaxed) {
                    for org in ORGS {
                        let found = server.search(org, query).await;
                        assert_eq!(found.status, 200, "{found:?}");
                        checked.fetch_add(found.ids().len(), Ordering::Relaxed);
                        // The same search over `/mcp`, timed by the same histogram.
                        let found = server.mcp_search(org, query).await;
                        checked.fetch_add(found.len(), Ordering::Relaxed);
                        searches.fetch_add(2, Ordering::Relaxed);
                    }
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    for batch in sessions.chunks(10) {
        let events = batch.iter().flat_map(|s| s.events()).collect();
        let reply = server.post_events(batch[0].org, events, false).await;
        reply.outcomes();
    }
    done.store(true, Ordering::Relaxed);
    for reader in readers {
        reader.await.unwrap();
    }
    let evicted = "session_store_evicted_sessions_total{status=\"done\"}";
    assert!(server.metric(evicted).await > 50);
    assert!(checked.load(Ordering::Relaxed) > 0);
    let timed = server
        .metric("session_store_search_duration_seconds_count")
        .await;
    assert_eq!(timed, searches.load(Ordering::Relaxed) as u64);
}
