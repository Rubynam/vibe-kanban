use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::{
    auth::{Clock, provider::ProviderRegistry},
    config::SessionStoreConfig,
    config_file::TenancyConfig,
    in_memory_state,
};

const MAX_BYTES: u64 = 536_870_912;

fn app() -> (Router, String) {
    let vars = [
        ("SESSION_STORE_CONFIG", "unused".to_string()),
        ("SESSION_STORE_PUBLIC_URL", "http://localhost".to_string()),
        ("SESSION_STORE_JWT_SECRET", "A".repeat(44)),
        ("SESSION_STORE_MAX_BYTES", MAX_BYTES.to_string()),
    ];
    let cfg = SessionStoreConfig::from_vars(vars.map(|(k, v)| (k.to_string(), v))).unwrap();
    let state = in_memory_state(
        &cfg,
        &TenancyConfig::default(),
        ProviderRegistry::default(),
        Clock::system(),
    );
    let id = state.store_instance_id.to_string();
    (router(state), id)
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, String, Value) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let instance = res
        .headers()
        .get(&STORE_INSTANCE_HEADER)
        .expect("every response carries X-Store-Instance")
        .to_str()
        .unwrap()
        .to_string();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, instance, body)
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn healthz_is_ok() {
    let (app, id) = app();
    let (status, instance, body) = send(&app, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(instance, id);
    assert_eq!(body, json!({"status": "ok"}));
}

#[tokio::test]
async fn readyz_reports_instance_and_caps() {
    let (app, id) = app();
    let (status, instance, body) = send(&app, get("/readyz")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(instance, id);
    assert_eq!(
        body,
        json!({
            "status": "ok",
            "store_instance_id": id,
            "memory_bytes": 0,
            "max_bytes": MAX_BYTES,
            "backfill_seen": false,
            "index": {"state": "off"},
        })
    );
}

#[tokio::test]
async fn unknown_route_is_not_found_envelope() {
    let (app, id) = app();
    let (status, instance, body) = send(&app, get("/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(instance, id);
    assert_eq!(body["error"]["code"], "not_found");
    assert!(body["error"]["message"].is_string());
}

#[tokio::test]
async fn oversized_body_is_payload_too_large_envelope() {
    let (app, id) = app();
    let req = Request::post("/healthz")
        .header(header::CONTENT_LENGTH, MAX_BODY_BYTES + 1)
        .body(Body::from(vec![b'a'; MAX_BODY_BYTES + 1]))
        .unwrap();
    let (status, instance, body) = send(&app, req).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(instance, id);
    assert_eq!(body["error"]["code"], "payload_too_large");
}

#[tokio::test]
async fn instance_id_is_stable_within_a_process() {
    let (app, id) = app();
    for uri in ["/healthz", "/readyz", "/nope", "/healthz"] {
        let (_, instance, _) = send(&app, get(uri)).await;
        assert_eq!(instance, id, "{uri}");
    }
}

#[tokio::test]
async fn each_boot_mints_a_new_instance_id() {
    let (a, id_a) = app();
    let (b, id_b) = app();
    assert_ne!(id_a, id_b);
    let (_, _, ready_a) = send(&a, get("/readyz")).await;
    let (_, _, ready_b) = send(&b, get("/readyz")).await;
    assert_ne!(ready_a["store_instance_id"], ready_b["store_instance_id"]);
    assert_eq!(uuid::Uuid::parse_str(&id_a).unwrap().get_version_num(), 7);
}

/// FR9, AD-19: no JSON request body takes a field that would select the
/// model. Session routes are checked in `session_api::args`; the OAuth query
/// strings (`StartQuery`, `CallbackQuery`) read only their own fields.
#[test]
fn no_request_body_takes_a_model() {
    fn takes_model<T: serde::de::DeserializeOwned>(mut body: Value) -> bool {
        assert!(serde_json::from_value::<T>(body.clone()).is_ok(), "{body}");
        body["model"] = json!("openai/text-embedding-3-small");
        serde_json::from_value::<T>(body).is_ok()
    }
    let id = "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
    assert!(!takes_model::<events::IngestRequest>(
        json!({"events": [], "backfill": true})
    ));
    assert!(!takes_model::<crate::services::ingest::Event>(json!({
        "kind": "project_upserted",
        "local_project_id": id,
        "name": "p",
        "updated_at": "2026-12-21T00:00:00Z",
    })));
    assert!(!takes_model::<auth_routes::InitRequest>(json!({
        "provider": "github",
        "return_to": "http://localhost/",
        "app_challenge": "c",
    })));
    assert!(!takes_model::<auth_routes::RedeemRequest>(json!({
        "handoff_id": id,
        "app_code": "c",
        "app_verifier": "v",
    })));
    assert!(!takes_model::<auth_routes::RefreshRequest>(
        json!({"refresh_token": "t"})
    ));
    assert!(!takes_model::<auth_routes::AgentTokenRequest>(
        json!({"session_id": id})
    ));
}
