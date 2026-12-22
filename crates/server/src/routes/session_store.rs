//! Sign-in to session-store and the Web UI read proxy (spec 02, story 8b-1),
//! and the store's embedder status. The status is read-only: no route here
//! sends embedder config, which only the remote stack sets (AD-19).
//!
//! Every route answers `503 session_store_not_configured` unless the three
//! `SESSION_STORE_*` variables are valid. Errors use the session-store
//! envelope `{"error": {"code", "message"}}`, so the Web UI reads proxied
//! and local errors the same way. These routes sit outside the server-error
//! log layer, whose lines hold the full URI: a callback URI holds the app
//! code, a proxied one the read's query.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{
        Path, Query, RawQuery, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde::Deserialize;
use serde_json::json;
use services::services::session_store::{
    SessionStoreAuth, SessionStoreAuthError, auth::MAX_PROXY_BODY_BYTES,
};
use uuid::Uuid;

type AuthState = Option<Arc<SessionStoreAuth>>;

/// The routes, with `auth` as their state; `None` when not configured.
pub fn router<S>(auth: AuthState) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/session-store/auth/init", post(init))
        .route("/session-store/auth/complete", get(complete))
        .route("/session-store/auth/status", get(status))
        .route("/session-store/auth/logout", post(logout))
        .route("/session-store/status", get(store_status))
        .route("/session-store/v1/{*path}", any(proxy))
        .with_state(auth)
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let mut res = (
        status,
        Json(json!({"error": {"code": code, "message": message}})),
    )
        .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn not_configured() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "session_store_not_configured",
        "session-store is not configured on this local server",
    )
}

fn auth_error(err: &SessionStoreAuthError) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::BAD_GATEWAY);
    error_response(status, err.code(), &err.to_string())
}

fn json_no_store<T: serde::Serialize>(body: &T) -> Response {
    let mut res = Json(body).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

// ----------------------------------------------------------------- auth ---

#[derive(Debug, Deserialize)]
struct InitPayload {
    provider: String,
    return_to: String,
}

async fn init(
    State(auth): State<AuthState>,
    payload: Result<Json<InitPayload>, JsonRejection>,
) -> Response {
    let Some(auth) = auth else {
        return not_configured();
    };
    let Ok(Json(payload)) = payload else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            "the body must be {\"provider\", \"return_to\"}",
        );
    };
    match auth.init(&payload.provider, &payload.return_to).await {
        Ok(init) => json_no_store(&init),
        Err(err) => auth_error(&err),
    }
}

#[derive(Debug, Deserialize)]
struct CompleteQuery {
    #[serde(default)]
    handoff_id: Option<String>,
    #[serde(default)]
    app_code: Option<String>,
    #[serde(default)]
    error: Option<String>,
    /// `desktop`: the page does not close itself, as on the VK Cloud page.
    #[serde(default)]
    source: Option<String>,
}

async fn complete(
    State(auth): State<AuthState>,
    query: Result<Query<CompleteQuery>, QueryRejection>,
) -> Response {
    let Some(auth) = auth else {
        return not_configured();
    };
    let query = query.map(|Query(q)| q).unwrap_or(CompleteQuery {
        handoff_id: None,
        app_code: None,
        error: None,
        source: None,
    });
    let desktop = query.source.as_deref() == Some("desktop");

    if let Some(error) = query.error.as_deref() {
        // The code comes from the URL: keep it to `[a-z_]`.
        let code: String = error
            .chars()
            .filter(|c| c.is_ascii_lowercase() || *c == '_')
            .take(64)
            .collect();
        let message = if code == "expired" {
            "Session-store sign-in expired. Please try again.".to_string()
        } else {
            format!("Session-store sign-in failed ({code}). Please try again.")
        };
        return html_page(StatusCode::BAD_REQUEST, &message, false, desktop);
    }
    let (Some(handoff_id), Some(app_code)) = (
        query
            .handoff_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok()),
        query.app_code.as_deref(),
    ) else {
        return html_page(
            StatusCode::BAD_REQUEST,
            "The session-store sign-in link is incomplete. Please try again.",
            false,
            desktop,
        );
    };

    match auth.complete(handoff_id, app_code).await {
        Ok(_) => html_page(
            StatusCode::OK,
            "Signed in to session-store. You can return to the app.",
            true,
            desktop,
        ),
        Err(SessionStoreAuthError::HandoffExpired) => html_page(
            StatusCode::BAD_REQUEST,
            "Session-store sign-in expired. Please try again.",
            false,
            desktop,
        ),
        Err(SessionStoreAuthError::OrgMismatch) => html_page(
            StatusCode::FORBIDDEN,
            &format!(
                "This account is not a member of the session-store organization this app \
                 uses ({}). Sign in with another account, or ask an owner of that \
                 organization to add you.",
                auth.org_id()
            ),
            false,
            desktop,
        ),
        Err(SessionStoreAuthError::Unavailable) => html_page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Session-store could not be reached. Please try again.",
            false,
            desktop,
        ),
        Err(err) => {
            tracing::warn!(code = err.code(), "session-store sign-in failed");
            html_page(
                StatusCode::BAD_GATEWAY,
                "Session-store sign-in failed. Please try again.",
                false,
                desktop,
            )
        }
    }
}

async fn status(State(auth): State<AuthState>) -> Response {
    let Some(auth) = auth else {
        return not_configured();
    };
    json_no_store(&auth.status().await)
}

async fn logout(State(auth): State<AuthState>) -> Response {
    let Some(auth) = auth else {
        return not_configured();
    };
    match auth.logout().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => auth_error(&err),
    }
}

// --------------------------------------------------------------- status ---

/// 200 even when the store is down: that is a state to show, not an error.
async fn store_status(State(auth): State<AuthState>) -> Response {
    let Some(auth) = auth else {
        return not_configured();
    };
    json_no_store(&auth.store_status().await)
}

// ---------------------------------------------------------------- proxy ---

async fn proxy(
    State(auth): State<AuthState>,
    method: Method,
    Path(path): Path<String>,
    RawQuery(query): RawQuery,
    body: Body,
) -> Response {
    let Some(auth) = auth else {
        return not_configured();
    };
    // The browser's `Authorization` and cookies are never read: the request
    // to the store is built from the method, path, query and body only.
    let Ok(body) = to_bytes(body, MAX_PROXY_BODY_BYTES).await else {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "request bodies are capped at 64 KiB",
        );
    };
    match auth
        .proxy(method, &path, query.as_deref(), body.to_vec())
        .await
    {
        Ok(reply) => {
            let mut res = Response::new(Body::from(reply.body));
            *res.status_mut() = reply.status;
            let headers = res.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            for (name, value) in [
                ("x-store-instance", reply.instance),
                ("x-store-revision", reply.revision),
            ] {
                if let Some(value) = value.and_then(|v| HeaderValue::from_str(&v).ok()) {
                    headers.insert(name, value);
                }
            }
            res
        }
        Err(err) => auth_error(&err),
    }
}

// ----------------------------------------------------------------- page ---

/// A standalone result page for the sign-in tab. `message` is built here,
/// from fixed text, a UUID and a `[a-z_]` code, so it needs no escaping.
fn html_page(status: StatusCode, message: &str, success: bool, desktop: bool) -> Response {
    let script = if success && !desktop {
        "<script>window.addEventListener('load', () => {\
           try { window.close(); } catch (err) {}\
           setTimeout(() => { window.close(); }, 150);\
         });</script>"
    } else {
        ""
    };
    let subtitle = if success {
        "You can close this tab and return to the app."
    } else {
        "Please close this tab and try again from the app."
    };
    let body = format!(
        r#"<!doctype html>
<html>
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Session-store sign-in</title>
    {script}
    <style>
      body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
        background: #f2f2f2; color: #333; min-height: 100vh; margin: 0;
        display: flex; align-items: center; justify-content: center; }}
      .content {{ display: flex; flex-direction: column; align-items: center; gap: 4px;
        padding: 24px; max-width: 480px; text-align: center; }}
      .title {{ font-size: 13px; font-weight: 500; color: #0d0d0d; margin: 0; }}
      .subtitle {{ font-size: 12px; color: #636363; margin: 0; }}
    </style>
  </head>
  <body>
    <div class="content">
      <p class="title">{message}</p>
      <p class="subtitle">{subtitle}</p>
    </div>
  </body>
</html>"#
    );
    let mut res = (status, body).into_response();
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

#[cfg(test)]
mod tests;
