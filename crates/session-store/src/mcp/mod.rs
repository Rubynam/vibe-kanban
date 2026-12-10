//! The read-only `/mcp` adapter (AD-17): MCP Streamable HTTP over
//! [`SessionQuery`]. It depends only on `session_api`, `services::query` and
//! `auth`, plus the crate-wide error envelope.

mod map;
mod server;
mod sessions;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tokio_util::sync::CancellationToken;
use url::Url;

pub use self::{
    server::{SessionStoreMcp, TOOL_DEADLINE},
    sessions::CappedSessions,
};
use crate::{
    auth::{Authenticator, require_mcp_auth},
    error::ApiError,
    services::query::SessionQuery,
};

/// Request bodies are capped at 1 MiB, like every other route.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Open legacy sessions at most, unless configured otherwise.
pub const DEFAULT_MAX_LEGACY_SESSIONS: usize = 20;

#[derive(Debug, Clone)]
pub struct McpConfig {
    /// The canonical external URL. Its host is the only accepted `Host`.
    pub public_url: Url,
    /// Serve clients older than 2026-07-28, which need `initialize`.
    pub legacy_sessions: bool,
    /// An `initialize` beyond this many open legacy sessions gets `503`.
    pub max_legacy_sessions: usize,
    /// Cancelled on shutdown, so open legacy streams do not block it.
    pub shutdown: CancellationToken,
}

impl McpConfig {
    /// Legacy sessions on, the default cap, and a shutdown token of its own.
    pub fn new(public_url: Url) -> Self {
        Self {
            public_url,
            legacy_sessions: true,
            max_legacy_sessions: DEFAULT_MAX_LEGACY_SESSIONS,
            shutdown: CancellationToken::new(),
        }
    }
}

/// The rmcp service without authentication; use [`router`] to serve it.
///
/// # Panics
///
/// If `public_url` has no host: rmcp reads an empty host list as "allow any".
pub fn service(
    query: Arc<dyn SessionQuery>,
    cfg: &McpConfig,
) -> StreamableHttpService<SessionStoreMcp, CappedSessions<LocalSessionManager>> {
    let host = cfg
        .public_url
        .host_str()
        .expect("the public URL must have a host");
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(cfg.legacy_sessions)
        .with_json_response(true)
        .with_allowed_hosts([host])
        .enforce_origin_validation()
        .with_max_request_body_bytes(MAX_REQUEST_BYTES)
        .with_stateless_protocol_metadata_required(false)
        .with_sse_keep_alive(Some(Duration::from_secs(15)))
        .with_cancellation_token(cfg.shutdown.clone());

    let server = SessionStoreMcp::new(query);
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(CappedSessions::new(
            LocalSessionManager::default(),
            cfg.max_legacy_sessions,
        )),
        config,
    )
}

/// `/mcp` with authentication in front of rmcp on every request. The caller
/// adds the rate limit in front of it.
pub fn router(
    query: Arc<dyn SessionQuery>,
    auth: Arc<dyn Authenticator>,
    cfg: &McpConfig,
) -> Router {
    Router::new()
        .route_service("/mcp", service(query, cfg))
        .route_layer(middleware::from_fn(sessions::refuse_over_cap))
        .route_layer(middleware::map_request(drop_last_event_id))
        .route_layer(middleware::map_response(envelope_payload_too_large))
        .route_layer(middleware::from_fn_with_state(auth, require_mcp_auth))
}

/// Disables stream resumption. rmcp does not bind a legacy session to its
/// token, so any valid token could replay another caller's cached results.
async fn drop_last_event_id(mut req: Request) -> Request {
    req.headers_mut().remove("last-event-id");
    req
}

/// rmcp answers 413 in plain text; the contract wants the envelope. Other
/// errors rmcp raises itself (400, 403, 404, 405) keep its own format.
async fn envelope_payload_too_large(res: Response) -> Response {
    if res.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return ApiError::PayloadTooLarge.into_response();
    }
    res
}
