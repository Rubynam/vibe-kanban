//! What only the Postgres store does (spec 05 CAP-1 and CAP-2): it outlives the
//! process, survives losing its database for a while, and gives nothing away
//! when a statement fails. Does nothing without `SESSION_STORE_TEST_DATABASE_URL`.

mod common;

use std::{
    io::Write,
    net::SocketAddr,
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
    http, state_over,
};
use sqlx::{Connection, PgConnection};
use tokio::{net::TcpListener, task::JoinSet};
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
        let token = if path.ends_with("/events") {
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
    let before = server.read_all().await;
    let keywords = count(&url, "chunk_keyword").await;
    execute(
        &url,
        "UPDATE store_meta SET normalizer_version = 0;
         DELETE FROM chunk_keyword WHERE count > 0 AND key <> 'xong';
         UPDATE chunk_keyword SET key = 'old', key_id = gen_random_uuid()",
    )
    .await;

    let server = Server::boot(&url).await;
    assert_eq!(server.read_all().await, before);
    assert_eq!(count(&url, "chunk_keyword").await, keywords);
}

/// Connections to the database that a test can cut.
struct Proxy {
    addr: SocketAddr,
    target: String,
    connections: Option<tokio::task::JoinHandle<()>>,
}

impl Proxy {
    async fn new(target: String) -> Self {
        let addr = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr();
        let mut proxy = Self {
            addr: addr.unwrap(),
            target,
            connections: None,
        };
        proxy.start().await;
        proxy
    }

    async fn start(&mut self) {
        let listener = TcpListener::bind(self.addr).await.unwrap();
        let target = self.target.clone();
        self.connections = Some(tokio::spawn(async move {
            // Dropped with this task, which cuts them.
            let mut open = JoinSet::new();
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let target = target.clone();
                open.spawn(async move {
                    let mut server = tokio::net::TcpStream::connect(target).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                });
            }
        }));
    }

    async fn stop(&mut self) {
        let connections = self.connections.take().unwrap();
        connections.abort();
        let _ = connections.await;
    }
}

#[tokio::test]
async fn requests_fail_while_the_database_is_away_and_work_after() {
    let Some(url) = common::empty_database().await else {
        return;
    };
    let mut proxied = url::Url::parse(&url).unwrap();
    let host = proxied.host_str().unwrap();
    let target = format!("{host}:{}", proxied.port().unwrap_or(5432));
    let mut proxy = Proxy::new(target).await;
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

    proxy.start().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let ready = server.request("GET", "/readyz", Value::Null).await;
    assert_eq!(ready.status, 200, "{ready:?}");
    assert_eq!(server.read_all().await, before);
    let reply = server.send(json!([running(S1)])).await;
    assert_eq!(reply.revision.as_deref(), Some("2"));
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
