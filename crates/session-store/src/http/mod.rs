//! HTTP shell: routes (`/mcp` included), the 404 fallback, the body limit and
//! the `X-Store-Instance` header stamped on every response.

pub mod auth_routes;
pub mod events;
pub mod health;
pub mod json;
pub mod metrics;
pub mod rate_limit;
pub mod sessions;

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use tower::ServiceBuilder;
use tower_http::{limit::RequestBodyLimitLayer, set_header::SetResponseHeaderLayer};

use crate::{
    auth::{AuthContext, Authenticator, require_org_auth},
    error::ApiError,
    http::rate_limit::limit_by_token,
    mcp,
    state::AppState,
};

pub const STORE_INSTANCE_HEADER: HeaderName = HeaderName::from_static("x-store-instance");
/// The revision of the path org, on the responses of its routes.
pub const STORE_REVISION_HEADER: HeaderName = HeaderName::from_static("x-store-revision");

/// Request bodies are capped at 1 MiB (spine Operational Envelope, Edge).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

pub fn router(state: AppState) -> Router {
    let instance = HeaderValue::from_str(&state.store_instance_id.to_string())
        .expect("a UUID is always a valid header value");

    // Rate limit (the `/v1` buckets) → auth → rmcp. No `X-Store-Revision`:
    // a call does not name an org.
    let auth: Arc<dyn Authenticator> = state.auth.service.clone();
    let mcp = mcp::router(state.query.clone(), auth, &state.mcp).route_layer(
        middleware::from_fn_with_state(state.rate_limits.clone(), limit_by_token),
    );

    Router::new()
        .route("/healthz", get(health::healthz))
        .route("/readyz", get(health::readyz))
        .route("/metrics", get(metrics::metrics))
        .nest(
            "/v1",
            auth_routes::router(&state)
                .merge(events::router(&state))
                .merge(sessions::router(&state)),
        )
        .fallback(not_found)
        .with_state(state)
        .merge(mcp)
        .layer(
            // Outermost first: the header layer wraps everything, so 404s,
            // 413s and errors all carry X-Store-Instance.
            ServiceBuilder::new()
                .layer(SetResponseHeaderLayer::overriding(
                    STORE_INSTANCE_HEADER,
                    instance,
                ))
                .layer(middleware::map_response(envelope_payload_too_large))
                .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
                .layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
}

/// Adds what every `/orgs/{org_id}/…` route needs: the rate limit, an
/// [`AuthContext`] for the path org, and `X-Store-Revision`.
fn org_routes(routes: Router<AppState>, state: &AppState) -> Router<AppState> {
    let auth: Arc<dyn Authenticator> = state.auth.service.clone();
    routes
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            stamp_revision,
        ))
        .route_layer(middleware::from_fn_with_state(auth, require_org_auth))
        .route_layer(middleware::from_fn_with_state(
            state.rate_limits.clone(),
            limit_by_token,
        ))
}

fn revision_header(revision: u64) -> (HeaderName, HeaderValue) {
    (STORE_REVISION_HEADER, revision.into())
}

/// On a response that may be different later although the revision is the same.
#[derive(Clone)]
struct Incomplete;

/// Stamps the revision from before the handler ran, unless the handler set it.
/// A client reloads data stamped too old, but would keep data stamped too new.
/// It does not keep data without a stamp, so [`Incomplete`] data gets none.
async fn stamp_revision(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let Some(org_id) = req.extensions().get::<AuthContext>().map(|c| c.org_id) else {
        return Err(ApiError::Internal("the route has no org auth".into()));
    };
    let (name, revision) = revision_header(state.ingest.revision(org_id).await?);
    let mut res = next.run(req).await;
    if res.extensions().get::<Incomplete>().is_none() {
        res.headers_mut().entry(name).or_insert(revision);
    }
    Ok(res)
}

async fn not_found() -> ApiError {
    ApiError::NotFound("no route matches this path".into())
}

/// The body-limit layers answer 413 with a plain-text body; rewrite it into
/// the error envelope so every error has the same shape.
async fn envelope_payload_too_large<B>(res: Response<B>) -> Response
where
    B: axum::body::HttpBody<Data = axum::body::Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError>,
{
    let is_json = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if res.status() == StatusCode::PAYLOAD_TOO_LARGE && !is_json {
        return ApiError::PayloadTooLarge.into_response();
    }
    res.map(Body::new)
}

#[cfg(test)]
mod tests;
