//! axum middleware that authenticates a request before its handler runs.

use std::sync::Arc;

use axum::{
    extract::{Path, Request, State, rejection::PathRejection},
    http::{HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use tracing::Instrument;
use uuid::Uuid;

use crate::{
    auth::{
        authenticator::{AuthError, Authenticator, Resource},
        context::{AuthContext, Scope},
    },
    error::ApiError,
};

/// Middleware for `/mcp`: puts an [`AuthContext`] into the request extensions,
/// or answers 401 / 403 / 503 without calling the inner service.
pub async fn require_mcp_auth(
    State(auth): State<Arc<dyn Authenticator>>,
    req: Request,
    next: Next,
) -> Response {
    let ctx = match authenticate_mcp(auth.as_ref(), req.headers()).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    run_verified(ctx, req, next).await
}

async fn authenticate_mcp(
    auth: &dyn Authenticator,
    headers: &HeaderMap,
) -> Result<AuthContext, AuthError> {
    let token = bearer(headers).ok_or(AuthError::Missing)?;
    let ctx = auth.authenticate(token, Resource::Mcp).await?;
    ctx.require(Scope::SessionsRead)?;
    Ok(ctx)
}

/// The org of a `/v1/orgs/{org_id}/…` path; other parameters are ignored.
#[derive(Debug, Deserialize)]
pub struct OrgPath {
    pub org_id: Uuid,
}

/// Middleware for `/v1/orgs/{org_id}/…`: puts an [`AuthContext`] for the path
/// org into the request extensions. The handler checks the scope by taking an
/// [`Authed`](super::extract::Authed).
pub async fn require_org_auth(
    State(auth): State<Arc<dyn Authenticator>>,
    path: Result<Path<OrgPath>, PathRejection>,
    req: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer(req.headers()) else {
        return AuthError::Missing.into_response();
    };
    let Ok(Path(OrgPath { org_id })) = path else {
        return ApiError::NotFound("no route matches this path".into()).into_response();
    };
    let ctx = match auth.authenticate(token, Resource::RestOrg { org_id }).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    let (principal, principal_id) = ctx.principal.log_fields();
    let span = tracing::info_span!(
        "v1_org_request",
        request_id = %Uuid::new_v4(),
        %org_id,
        principal,
        %principal_id,
    );
    run_verified(ctx, req, next).instrument(span).await
}

/// Middleware for routes about the user, such as `/v1/me`: puts a
/// [`UserIdentity`](super::UserIdentity) into the request extensions.
pub async fn require_user_auth(
    State(auth): State<Arc<dyn Authenticator>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(token) = bearer(req.headers()) else {
        return AuthError::Missing.into_response();
    };
    match auth.authenticate_user(token).await {
        Ok(user) => run_verified(user, req, next).await,
        Err(err) => err.into_response(),
    }
}

/// Runs the inner service with `caller` instead of the bearer. rmcp keeps the
/// request head for the life of the call, and nothing behind this layer needs
/// the bearer, so it cannot be logged or leaked from there.
async fn run_verified<T>(caller: T, mut req: Request, next: Next) -> Response
where
    T: Clone + Send + Sync + 'static,
{
    req.headers_mut().remove(header::AUTHORIZATION);
    req.extensions_mut().insert(caller);
    next.run(req).await
}

/// The token of `Authorization: Bearer …`; the scheme is case-insensitive.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use async_trait::async_trait;
    use axum::{Router, body::Body, middleware, routing::get};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::auth::{ApiTokenKind, Principal, ProjectScope, UserIdentity};

    struct AcceptAll;

    #[async_trait]
    impl Authenticator for AcceptAll {
        async fn authenticate(&self, _: &str, _: Resource) -> Result<AuthContext, AuthError> {
            Ok(AuthContext {
                org_id: Uuid::nil(),
                principal: Principal::ApiToken {
                    token_id: Uuid::nil(),
                    kind: ApiTokenKind::Personal,
                },
                scopes: BTreeSet::from([Scope::SessionsRead]),
                projects: ProjectScope::All,
                token_session_id: None,
            })
        }

        async fn authenticate_user(&self, _: &str) -> Result<UserIdentity, AuthError> {
            Err(AuthError::Missing)
        }
    }

    #[tokio::test]
    async fn inner_service_gets_the_context_but_not_the_bearer() {
        let auth: Arc<dyn Authenticator> = Arc::new(AcceptAll);
        let app = Router::new()
            .route(
                "/",
                get(|req: Request| async move {
                    assert!(req.extensions().get::<AuthContext>().is_some());
                    assert!(!req.headers().contains_key(header::AUTHORIZATION));
                }),
            )
            .layer(middleware::from_fn_with_state(auth, require_mcp_auth));
        let req = Request::get("/")
            .header(header::AUTHORIZATION, "Bearer x")
            .body(Body::empty())
            .unwrap();
        assert!(app.oneshot(req).await.unwrap().status().is_success());
    }

    #[test]
    fn bearer_parsing() {
        let parse = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
            bearer(&headers).map(str::to_owned)
        };
        assert_eq!(parse("Bearer sst_x").as_deref(), Some("sst_x"));
        assert_eq!(parse("bearer  sst_x ").as_deref(), Some("sst_x"));
        for bad in ["", "Bearer", "Bearer ", "Basic abc", "sst_x"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
        assert_eq!(bearer(&HeaderMap::new()), None);
    }
}
