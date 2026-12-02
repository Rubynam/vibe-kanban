use axum::{
    Json, Router,
    http::StatusCode,
    routing::{IntoMakeService, any, get},
};
use tower_http::{compression::CompressionLayer, validate_request::ValidateRequestHeaderLayer};
use utils::response::ApiResponse;

use crate::{DeploymentImpl, middleware};

pub mod acp_registry;
pub mod approvals;
pub mod config;
pub mod containers;
pub mod filesystem;
// pub mod github;
pub mod attachments;
pub mod events;
pub mod execution_processes;
pub mod frontend;
pub mod health;
pub mod oauth;
pub mod organizations;
pub mod preview;
pub mod releases;
pub mod remote;
pub mod repo;
pub mod scratch;
pub mod search;
pub mod sessions;
pub mod tags;
pub mod terminal;
pub mod workspaces;

pub fn router(deployment: DeploymentImpl) -> IntoMakeService<Router> {
    let local_routes = Router::new()
        .route("/health", get(health::health_check))
        .merge(config::router())
        .merge(acp_registry::router())
        .merge(containers::router(&deployment))
        .merge(workspaces::router(&deployment))
        .merge(execution_processes::router(&deployment))
        .merge(tags::router(&deployment))
        .merge(oauth::router())
        .merge(organizations::router())
        .merge(filesystem::router())
        .merge(repo::router())
        .merge(events::router(&deployment))
        .merge(approvals::router())
        .merge(scratch::router(&deployment))
        .merge(search::router(&deployment))
        .merge(preview::api_router())
        .merge(releases::router())
        .merge(sessions::router(&deployment))
        .merge(terminal::router())
        .nest("/remote", remote::router())
        .nest("/attachments", attachments::routes())
        .with_state(deployment.clone());

    let api_routes = Router::new()
        .merge(local_routes)
        .layer(ValidateRequestHeaderLayer::custom(
            middleware::validate_origin,
        ))
        .layer(axum::middleware::from_fn(middleware::log_server_errors))
        .with_state(deployment);

    mount_api(api_routes)
        .layer(CompressionLayer::new())
        .into_make_service()
}

/// Mounts the API under `/api` next to the frontend. Unknown `/api/*` paths
/// (including the removed relay, host proxy, WebRTC and SSH routes) return 404
/// instead of falling through to the frontend.
fn mount_api(api_routes: Router) -> Router {
    Router::new()
        .route("/", get(frontend::serve_frontend_root))
        .route("/{*path}", get(frontend::serve_frontend))
        .route("/api/{*rest}", any(api_not_found))
        .nest("/api", api_routes)
}

async fn api_not_found() -> (StatusCode, Json<ApiResponse<()>>) {
    (
        StatusCode::NOT_FOUND,
        Json(ApiResponse::<()>::error("Not found")),
    )
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    use super::*;

    async fn status(router: Router, method: &str, path: &str) -> StatusCode {
        router
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn removed_relay_routes_return_404() {
        let router = mount_api(Router::new().route("/health", get(|| async { "ok" })));

        assert_eq!(
            status(router.clone(), "GET", "/api/health").await,
            StatusCode::OK
        );
        for (method, path) in [
            ("GET", "/api/relay-auth/client/hosts"),
            ("POST", "/api/relay-auth/server/enrollment-code"),
            ("GET", "/api/host/some-host/api/info"),
            ("POST", "/api/webrtc/offer"),
            ("GET", "/api/ssh-session"),
            ("POST", "/api/open-remote-editor/workspace"),
        ] {
            assert_eq!(
                status(router.clone(), method, path).await,
                StatusCode::NOT_FOUND,
                "{method} {path}"
            );
        }
    }
}
