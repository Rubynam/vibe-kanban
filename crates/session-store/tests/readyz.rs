//! What `/readyz` says about the embedder (FR6). It needs no auth, so every body
//! here is compared as a whole: a field added to the answer fails these tests
//! until someone checks that it holds no URL, key or org data (NFR2, AD-19).

mod common;

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{Router, body::Body, http::Request};
use common::fakes::{
    NoChanges, Recorded, suggest_in_standby, suggest_when_ready, suggest_while_building,
    suggest_while_embedder_away,
};
use http_body_util::BodyExt;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use session_store::{
    adapters::in_memory::records::InMemoryRecordStore,
    auth::{Clock, provider::ProviderRegistry, sst},
    config::SessionStoreConfig,
    domain::EmbedderType,
    http,
    ports::{Backlog, IndexFeed, IndexLease, RecordStoreError},
    services::{index_health::IndexHealth, index_status::IndexStatus},
    state_over,
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0xA);
const S1: Uuid = Uuid::from_u128(0x51);
const T1: Uuid = Uuid::from_u128(0x71);
const MAX_BYTES: u64 = 1_048_576;

/// A server in memory that has a session of one org, with the index `status`
/// and the embedder `embedder`, if any.
async fn server(index: Option<(Arc<IndexStatus>, EmbedderType)>) -> Router {
    let writer = sst::generate().expose_secret().to_owned();
    let tenancy = json!({
        "orgs": [{"id": ORG, "name": "walrusorg"}],
        "tokens": [{
            "id": Uuid::from_u128(1), "name": "walrustoken", "org_id": ORG,
            "kind": "local_server", "sha256": sst::sha256_hex(&writer), "all_projects": true,
        }],
    });
    let vars = [
        ("SESSION_STORE_CONFIG", "unused".to_owned()),
        ("SESSION_STORE_PUBLIC_URL", "http://localhost".to_owned()),
        ("SESSION_STORE_JWT_SECRET", "A".repeat(44)),
        ("SESSION_STORE_MAX_BYTES", MAX_BYTES.to_string()),
    ];
    let cfg = SessionStoreConfig::from_vars(vars.map(|(k, v)| (k.to_owned(), v))).unwrap();
    let mut state = state_over(
        Arc::new(InMemoryRecordStore::default()),
        None,
        &cfg,
        &serde_json::from_value(tenancy).unwrap(),
        ProviderRegistry::default(),
        Clock::system(),
        CancellationToken::new(),
    );
    if let Some((status, embedder)) = index {
        state = state.with_index(status, embedder);
    }
    let app = http::router(state);

    let at = "2026-12-22T10:00:00Z";
    let events = json!({"events": [
        {
            "kind": "session_upserted", "session_id": S1, "project_id": null,
            "name": "walrussession", "executor": "CLAUDE_CODE", "created_at": at, "updated_at": at,
        },
        {
            "kind": "turn_upserted", "session_id": S1, "turn_id": T1, "content_hash": "h",
            "prompt": "walrusprompt", "summary": "walrussummary", "created_at": at, "updated_at": at,
        },
    ]});
    let request = Request::post(format!("/v1/orgs/{ORG}/events"))
        .header("authorization", format!("Bearer {writer}"))
        .body(Body::from(events.to_string()))
        .unwrap();
    assert_eq!(app.clone().oneshot(request).await.unwrap().status(), 200);
    app
}

/// `/readyz`, asked without a token.
async fn readyz(app: &Router) -> (u16, Value) {
    let request = Request::get("/readyz").body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Checks the whole body. Only the id and the size differ between runs.
async fn assert_ready(app: &Router, index: Value, embedder: Option<Value>) {
    let (status, body) = readyz(app).await;
    assert_eq!(status, 200, "{body}");
    let mut expected = json!({
        "status": "ok",
        "store_instance_id": body["store_instance_id"],
        "memory_bytes": body["memory_bytes"],
        "max_bytes": MAX_BYTES,
        "backfill_seen": false,
        "index": index,
    });
    if let Some(embedder) = embedder {
        expected["embedder"] = embedder;
    }
    assert_eq!(body, expected);
    assert!(body["memory_bytes"].as_u64().unwrap() > 0, "{body}");
    let id = body["store_instance_id"].as_str().unwrap();
    assert_ne!(Uuid::parse_str(id).unwrap(), ORG);
    let text = body.to_string();
    for secret in ["walrus", &ORG.to_string(), &S1.to_string()] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
}

fn index(state: &str) -> Value {
    json!({"state": state, "waiting": 0, "oldest_secs": 0})
}

#[tokio::test]
async fn it_names_the_configured_embedder() {
    let bodies = EmbedderType::all().map(|embedder| {
        let (deployment, model_id) = match embedder {
            EmbedderType::OnPremise(_) => ("on_premise", "qwen3-embedding-0.6b"),
            EmbedderType::Cloud(_) => ("cloud", "openai/text-embedding-3-small"),
        };
        (
            embedder,
            json!({"deployment": deployment, "model_id": model_id}),
        )
    });
    for (embedder, body) in bodies {
        let standby = suggest_in_standby([], Recorded::default()).await;
        let app = server(Some((standby.status.clone(), embedder))).await;
        assert_ready(&app, index("standby"), Some(body)).await;
    }
}

#[tokio::test]
async fn it_names_the_embedder_whether_or_not_it_can_be_used() {
    let embedder = EmbedderType::default();
    let body = json!({"deployment": "on_premise", "model_id": "qwen3-embedding-0.6b"});

    for (state, searcher) in [
        ("ready", suggest_when_ready([]).await),
        ("building", suggest_while_building([]).await),
        ("embedder_unavailable", suggest_while_embedder_away().await),
    ] {
        let app = server(Some((searcher.status.clone(), embedder))).await;
        assert_ready(&app, index(state), Some(body.clone())).await;
    }

    // Nothing listens on port 1.
    let away = common::qdrant(&"http://127.0.0.1:1".parse().unwrap(), "");
    let status = status(Arc::new(NoChanges::default()), away).await;
    let app = server(Some((status, embedder))).await;
    assert_ready(&app, index("qdrant_unavailable"), Some(body)).await;
}

#[tokio::test]
async fn it_names_no_embedder_when_the_index_is_off() {
    let app = server(None).await;
    // Absent, not `null`.
    assert_ready(&app, json!({"state": "off"}), None).await;
}

#[tokio::test]
async fn an_unreadable_store_says_nothing_of_the_embedder() {
    let away = common::qdrant(&"http://127.0.0.1:1".parse().unwrap(), "");
    let status = status(Arc::new(Unreadable), away).await;
    let app = server(Some((status, EmbedderType::default()))).await;
    let (status, body) = readyz(&app).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"]["code"], "unavailable");
    assert_eq!(body.as_object().unwrap().len(), 1, "{body}");
    assert!(!body.to_string().contains("walrus"), "{body}");
}

async fn status(
    feed: Arc<dyn IndexFeed>,
    index: session_store::adapters::qdrant::QdrantIndex,
) -> Arc<IndexStatus> {
    let every = Duration::from_secs(60);
    let health = IndexHealth::watch(Arc::new(index), None, every, CancellationToken::new());
    Arc::new(IndexStatus::new(feed, health.await))
}

/// A record store that is away.
struct Unreadable;

fn away<T>() -> Result<T, RecordStoreError> {
    let cause = anyhow::anyhow!("postgres://u:walruspassword@db/store is away");
    Err(RecordStoreError::Unavailable(cause))
}

#[async_trait]
impl IndexFeed for Unreadable {
    async fn lease(&self) -> Result<Option<Box<dyn IndexLease>>, RecordStoreError> {
        away()
    }
    async fn backlog(&self) -> Result<Backlog, RecordStoreError> {
        away()
    }
    async fn has_changes(&self, _: Uuid) -> Result<bool, RecordStoreError> {
        away()
    }
    async fn active_collection(&self) -> Result<Option<String>, RecordStoreError> {
        away()
    }
}
