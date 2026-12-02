//! Liveness and readiness probes.

use axum::{Json, extract::State};
use serde::Serialize;
use uuid::Uuid;

use crate::state::AppState;

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ReadyResponse {
    pub status: &'static str,
    pub store_instance_id: Uuid,
    pub memory_bytes: u64,
    pub max_bytes: u64,
    pub backfill_seen: bool,
}

pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

pub async fn readyz(State(state): State<AppState>) -> Json<ReadyResponse> {
    Json(ReadyResponse {
        status: "ok",
        store_instance_id: state.store_instance_id,
        // The in-memory store and backfill tracking arrive in later stories.
        memory_bytes: 0,
        max_bytes: state.max_bytes,
        backfill_seen: false,
    })
}
