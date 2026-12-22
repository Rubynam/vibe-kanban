//! Liveness and readiness probes. Only readiness depends on the store.

use axum::{Json, extract::State};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    domain::{EmbedderDeployment, EmbedderType},
    error::ApiError,
    services::index_status::IndexState,
    state::AppState,
};

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
}

/// Needs no auth, so it never holds a URL, a key or org data. A `u64` is typed
/// `number` in TypeScript, since that is what `JSON.parse` makes of it.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ReadyResponse {
    pub status: &'static str,
    pub store_instance_id: Uuid,
    /// An estimate of what the stored records and their index take. Absent,
    /// like its cap, when they are in a database.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub memory_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub max_bytes: Option<u64>,
    /// Since this process started. A store that kept its data needs none.
    pub backfill_seen: bool,
    pub index: IndexBody,
    /// Absent when the index is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub embedder: Option<EmbedderBody>,
}

/// The configured embedder, whether it answers or not: `index.state` says that.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct EmbedderBody {
    /// With `cloud`, a vendor receives the session text of every org.
    pub deployment: EmbedderDeployment,
    pub model_id: &'static str,
}

impl From<EmbedderType> for EmbedderBody {
    fn from(embedder: EmbedderType) -> Self {
        Self {
            deployment: embedder.into(),
            model_id: embedder.spec().model_id,
        }
    }
}

/// Information only: whatever it says, the server can serve.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct IndexBody {
    pub state: IndexState,
    /// Changes the index does not have yet. Absent when it is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub waiting: Option<u64>,
    /// How long the oldest of them waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional, type = "number"))]
    pub oldest_secs: Option<u64>,
}

pub async fn healthz() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

pub async fn readyz(State(state): State<AppState>) -> Result<Json<ReadyResponse>, ApiError> {
    state.ingest.check().await?;
    let memory_bytes = state.ingest.memory_bytes().await?;
    let index = match &state.index {
        Some(index) => {
            let backlog = index.status.backlog().await?;
            IndexBody {
                state: index.status.state(),
                waiting: Some(backlog.waiting),
                oldest_secs: Some(backlog.oldest.as_secs()),
            }
        }
        None => IndexBody {
            state: IndexState::Off,
            waiting: None,
            oldest_secs: None,
        },
    };
    Ok(Json(ReadyResponse {
        status: "ok",
        store_instance_id: state.store_instance_id,
        memory_bytes,
        max_bytes: memory_bytes.map(|_| state.max_bytes),
        backfill_seen: state.ingest.backfill_seen(),
        index,
        embedder: state.index.map(|index| index.embedder.into()),
    }))
}
