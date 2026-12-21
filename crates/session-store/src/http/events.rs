//! `POST /v1/orgs/{org_id}/events`: the one write path for sessions (AD-5).

use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    auth::extract::{Authed, SessionsWrite},
    error::ApiError,
    http::{json::ApiJson, org_routes, revision_header},
    ports::RecordStoreError,
    services::ingest::{BatchError, Event, EventError, IngestError, Outcome},
    state::AppState,
};

pub fn router(state: &AppState) -> Router<AppState> {
    org_routes(
        Router::new().route("/orgs/{org_id}/events", post(ingest)),
        state,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IngestRequest {
    /// Read one by one, so that an error can say which one is bad.
    events: Vec<Value>,
    /// Set by the local server's backfill job; only `/readyz` reports it.
    #[serde(default)]
    backfill: bool,
}

#[derive(Serialize)]
struct IngestResponse {
    revision: u64,
    results: Vec<ResultBody>,
}

#[derive(Serialize)]
struct ResultBody {
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<Uuid>,
}

async fn ingest(
    State(state): State<AppState>,
    Authed(ctx, _): Authed<SessionsWrite>,
    ApiJson(req): ApiJson<IngestRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let events = req.events.into_iter();
    let events = events.map(|e| Event::deserialize(e).map_err(|_| EventError::Malformed));
    let ingested = state
        .ingest
        .ingest(ctx.org_id, events.collect(), req.backfill)
        .await?;

    let results: Vec<_> = ingested
        .results
        .into_iter()
        .map(|r| ResultBody {
            outcome: match r.outcome {
                Outcome::Applied => "applied",
                Outcome::Ignored => "ignored",
                Outcome::Evicted => "evicted",
            },
            project_id: r.project_id,
        })
        .collect();
    let revision = ingested.revision;
    tracing::info!(
        org_id = %ctx.org_id,
        events = results.len(),
        revision,
        backfill = req.backfill,
        "events ingested"
    );
    Ok((
        [revision_header(revision)],
        Json(IngestResponse { revision, results }),
    ))
}

impl From<RecordStoreError> for ApiError {
    fn from(err: RecordStoreError) -> Self {
        match err {
            RecordStoreError::Unavailable(source) => {
                tracing::warn!(error = %source, "record store unavailable");
                Self::Unavailable
            }
            RecordStoreError::Other(source) => Self::Internal(format!("{source:#}")),
            // About the whole batch, so without an `index`.
            RecordStoreError::Full => Self::StorageFull,
        }
    }
}

impl From<IngestError> for ApiError {
    fn from(err: IngestError) -> Self {
        let BatchError { index, source } = match err {
            IngestError::Store(err) => return err.into(),
            IngestError::Batch(err) => err,
        };
        let message = source.to_string();
        let error = match source {
            // Not the fault of this event.
            EventError::Store(err) => return err.into(),
            EventError::Status(_) => Self::IllegalTransition(message),
            EventError::UnknownSession | EventError::UnknownProject => Self::NotFound(message),
            EventError::Malformed => Self::InvalidArgument {
                field: None,
                message,
            },
            EventError::Invalid { field, .. } => Self::InvalidArgument {
                field: Some(field.into()),
                message,
            },
        };
        Self::InBatch {
            index,
            error: Box::new(error),
        }
    }
}
