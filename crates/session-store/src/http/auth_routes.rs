//! Sign-in, token refresh, the current user, and agent-token issuance, under
//! `/v1`. Spec 02 has no token-management routes: its `sst_` tokens are static.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower_http::set_header::SetResponseHeaderLayer;
use url::Url;
use uuid::Uuid;

use crate::{
    auth::{
        AuthError, Authenticator, Role,
        extract::{Authed, AuthedUser, TokensAgent},
        handoff::HandoffError,
        layer::{require_org_auth, require_user_auth},
    },
    error::ApiError,
    http::{
        json::ApiJson,
        rate_limit::{limit_by_ip, limit_by_token},
    },
    state::AppState,
};

pub fn router(state: &AppState) -> Router<AppState> {
    let auth: Arc<dyn Authenticator> = state.auth.service.clone();
    let limits = &state.rate_limits;

    let public = Router::new()
        .route("/auth/methods", get(methods))
        .route("/oauth/web/init", post(init))
        .route("/oauth/{provider}/start", get(start))
        .route("/oauth/{provider}/callback", get(callback))
        .route("/oauth/web/redeem", post(redeem))
        .route("/tokens/refresh", post(refresh))
        .route_layer(middleware::from_fn_with_state(limits.clone(), limit_by_ip));

    let user = Router::new()
        .route("/me", get(me))
        .route("/oauth/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(
            auth.clone(),
            require_user_auth,
        ))
        .route_layer(middleware::from_fn_with_state(
            limits.clone(),
            limit_by_token,
        ));

    let mut router = public.merge(user);
    if state.auth.service.issues_agent_tokens() {
        let org = Router::new()
            .route("/orgs/{org_id}/tokens/agent", post(issue_agent_token))
            .route_layer(middleware::from_fn_with_state(auth, require_org_auth))
            .route_layer(middleware::from_fn_with_state(
                limits.clone(),
                limit_by_token,
            ));
        router = router.merge(org);
    }
    // Responses carry tokens and one-time codes.
    router.route_layer(SetResponseHeaderLayer::overriding(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    ))
}

impl From<HandoffError> for ApiError {
    fn from(err: HandoffError) -> Self {
        let field = match err {
            HandoffError::Store(err) => return (&AuthError::from(err)).into(),
            HandoffError::UnknownProvider | HandoffError::UnknownHandoff => {
                return Self::NotFound(err.to_string());
            }
            HandoffError::InvalidReturnTo => "return_to",
            HandoffError::InvalidChallenge => "app_challenge",
        };
        Self::InvalidArgument {
            field: Some(field),
            message: err.to_string(),
        }
    }
}

fn expose<S: serde::Serializer>(secret: &SecretString, ser: S) -> Result<S::Ok, S::Error> {
    ser.serialize_str(secret.expose_secret())
}

/// 302, not axum's 303 or 307, as the contract says.
fn found(url: Url) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, url.to_string())]).into_response()
}

async fn methods(State(state): State<AppState>) -> Json<Value> {
    Json(json!({"providers": state.auth.handoff.provider_names()}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitRequest {
    provider: String,
    return_to: String,
    app_challenge: String,
}

#[derive(Serialize)]
struct InitResponse {
    handoff_id: Uuid,
    authorize_url: String,
    expires_at: DateTime<Utc>,
}

async fn init(
    State(state): State<AppState>,
    ApiJson(req): ApiJson<InitRequest>,
) -> Result<Json<InitResponse>, ApiError> {
    let init = state
        .auth
        .handoff
        .initiate(&req.provider, &req.return_to, &req.app_challenge)
        .await?;
    Ok(Json(InitResponse {
        handoff_id: init.handoff_id,
        authorize_url: init.authorize_url,
        expires_at: init.expires_at,
    }))
}

#[derive(Deserialize)]
struct StartQuery {
    handoff_id: Uuid,
}

async fn start(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    query: Result<Query<StartQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::InvalidArgument {
        field: Some("handoff_id"),
        message: "handoff_id must be a UUID".into(),
    })?;
    let url = state
        .auth
        .handoff
        .start(&provider, query.handoff_id)
        .await?;
    Ok(found(url))
}

#[derive(Deserialize)]
struct CallbackQuery {
    state: String,
    code: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::InvalidArgument {
        field: Some("state"),
        message: "state is required".into(),
    })?;
    let url = state
        .auth
        .handoff
        .callback(
            &provider,
            &query.state,
            query.code.as_deref(),
            query.error.as_deref(),
        )
        .await?;
    Ok(found(url))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RedeemRequest {
    handoff_id: Uuid,
    app_code: SecretString,
    app_verifier: SecretString,
}

#[derive(Serialize)]
struct RedeemResponse {
    #[serde(serialize_with = "expose")]
    access_token: SecretString,
    #[serde(serialize_with = "expose")]
    refresh_token: SecretString,
    user_id: Uuid,
    email: String,
}

async fn redeem(
    State(state): State<AppState>,
    ApiJson(req): ApiJson<RedeemRequest>,
) -> Result<Json<RedeemResponse>, AuthError> {
    let redeemed = state
        .auth
        .handoff
        .redeem(
            req.handoff_id,
            req.app_code.expose_secret(),
            req.app_verifier.expose_secret(),
        )
        .await?;
    Ok(Json(RedeemResponse {
        access_token: redeemed.tokens.access_token,
        refresh_token: redeemed.tokens.refresh_token,
        user_id: redeemed.user_id,
        email: redeemed.email,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshRequest {
    refresh_token: SecretString,
}

#[derive(Serialize)]
struct RefreshResponse {
    #[serde(serialize_with = "expose")]
    access_token: SecretString,
    #[serde(serialize_with = "expose")]
    refresh_token: SecretString,
}

async fn refresh(
    State(state): State<AppState>,
    ApiJson(req): ApiJson<RefreshRequest>,
) -> Result<Json<RefreshResponse>, AuthError> {
    let tokens = state
        .auth
        .service
        .refresh(req.refresh_token.expose_secret())
        .await?;
    Ok(Json(RefreshResponse {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
    }))
}

async fn logout(
    State(state): State<AppState>,
    AuthedUser(user): AuthedUser,
) -> Result<StatusCode, AuthError> {
    state.auth.service.logout(&user).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn me(
    State(state): State<AppState>,
    AuthedUser(user): AuthedUser,
) -> Result<Json<Value>, AuthError> {
    let (user, memberships) = state.auth.service.profile(&user).await?;
    let memberships: Vec<_> = memberships
        .into_iter()
        .map(|m| {
            let role = match m.role {
                Role::Admin => "admin",
                Role::Member => "member",
            };
            json!({"org_id": m.org_id, "org_name": m.org_name, "role": role})
        })
        .collect();
    Ok(Json(json!({
        "user": {"id": user.id, "email": user.email, "username": user.username},
        "memberships": memberships,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentTokenRequest {
    session_id: Uuid,
}

#[derive(Serialize)]
struct AgentTokenResponse {
    #[serde(serialize_with = "expose")]
    token: SecretString,
    jti: Uuid,
    expires_at: DateTime<Utc>,
}

async fn issue_agent_token(
    State(state): State<AppState>,
    Authed(ctx, _): Authed<TokensAgent>,
    ApiJson(req): ApiJson<AgentTokenRequest>,
) -> Result<Response, AuthError> {
    let token = state
        .auth
        .service
        .issue_agent_token(&ctx, req.session_id)
        .await?;
    let Some(token) = token else {
        return Ok(ApiError::NotFound("session not found".into()).into_response());
    };
    tracing::info!(jti = %token.jti, session_id = %req.session_id, "agent token issued");
    let body = AgentTokenResponse {
        token: token.token,
        jti: token.jti,
        expires_at: token.expires_at,
    };
    Ok((StatusCode::CREATED, Json(body)).into_response())
}
