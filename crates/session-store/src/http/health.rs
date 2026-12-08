//! Liveness and readiness probes.

use axum::{Json, extract::State};
use serde::Serialize;
use uuid::Uuid;

use crate::{error::ApiError, state::AppState};

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ReadyResponse {
    pub status: &'static str,
    pub store_instance_id: Uuid,
    /// An estimate of what the stored records and their index take.
    pub memory_bytes: u64,
    pub max_bytes: u64,
    pub backfill_seen: bool,
}

pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

pub async fn readyz(State(state): State<AppState>) -> Result<Json<ReadyResponse>, ApiError> {
    Ok(Json(ReadyResponse {
        status: "ok",
        store_instance_id: state.store_instance_id,
        memory_bytes: state.ingest.memory_bytes().await?,
        max_bytes: state.max_bytes,
        backfill_seen: state.ingest.backfill_seen(),
    }))
}
