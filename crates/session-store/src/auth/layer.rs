//! axum middleware that authenticates a request before its handler runs.

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::auth::{
    authenticator::{AuthError, Authenticator, Resource},
    context::{AuthContext, Scope},
};

/// Middleware for `/mcp`: puts an [`AuthContext`] into the request extensions,
/// or answers 401 / 403 / 503 without calling the inner service.
pub async fn require_mcp_auth(
    State(auth): State<Arc<dyn Authenticator>>,
    mut req: Request,
    next: Next,
) -> Response {
    let ctx = match authenticate(auth.as_ref(), req.headers()).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    // rmcp keeps the request head for the life of the call. Nothing behind this
    // layer needs the bearer, so it cannot be logged or leaked from there.
    req.headers_mut().remove(header::AUTHORIZATION);
    req.extensions_mut().insert(ctx);
    next.run(req).await
}

async fn authenticate(
    auth: &dyn Authenticator,
    headers: &HeaderMap,
) -> Result<AuthContext, AuthError> {
    let token = bearer(headers).ok_or(AuthError::Missing)?;
    let ctx = auth.authenticate(token, Resource::Mcp).await?;
    ctx.require(Scope::SessionsRead)?;
    Ok(ctx)
}

/// The token of `Authorization: Bearer …`; the scheme is case-insensitive.
fn bearer(headers: &HeaderMap) -> Option<&str> {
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
