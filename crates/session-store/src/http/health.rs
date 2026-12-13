//! Liveness and readiness probes. Only readiness depends on the store.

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
    /// An estimate of what the stored records and their index take. Absent,
    /// like its cap, when they are in a database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Since this process started. A store that kept its data needs none.
    pub backfill_seen: bool,
}

pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

pub async fn readyz(State(state): State<AppState>) -> Result<Json<ReadyResponse>, ApiError> {
    state.ingest.check().await?;
    let memory_bytes = state.ingest.memory_bytes().await?;
    Ok(Json(ReadyResponse {
        status: "ok",
        store_instance_id: state.store_instance_id,
        memory_bytes,
        max_bytes: memory_bytes.map(|_| state.max_bytes),
        backfill_seen: state.ingest.backfill_seen(),
    }))
}
