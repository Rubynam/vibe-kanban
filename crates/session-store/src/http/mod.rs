//! HTTP shell: routes, the 404 fallback, the body limit and the
//! `X-Store-Instance` header stamped on every response.

pub mod auth_routes;
pub mod health;
pub mod json;
pub mod rate_limit;

use axum::{
    Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{HeaderName, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::get,
};
use tower::ServiceBuilder;
use tower_http::{limit::RequestBodyLimitLayer, set_header::SetResponseHeaderLayer};

use crate::{error::ApiError, state::AppState};

pub const STORE_INSTANCE_HEADER: HeaderName = HeaderName::from_static("x-store-instance");

/// Request bodies are capped at 1 MiB (spine Operational Envelope, Edge).
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

pub fn router(state: AppState) -> Router {
    let instance = HeaderValue::from_str(&state.store_instance_id.to_string())
        .expect("a UUID is always a valid header value");

    Router::new()
        .route("/healthz", get(health::healthz))
        .route("/readyz", get(health::readyz))
        .nest("/v1", auth_routes::router(&state))
        .fallback(not_found)
        .with_state(state)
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
