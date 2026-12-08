//! The port that turns a bearer into an [`AuthContext`], and its HTTP errors.

use async_trait::async_trait;
use axum::{
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    auth::context::{AuthContext, Scope, UserIdentity},
    error::ApiError,
};

/// What the bearer is used for. Picks the accepted token kinds and audience.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    /// The org comes from the token.
    Mcp,
    /// The org comes from the path and is checked against the token.
    RestOrg { org_id: Uuid },
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("missing bearer")]
    Missing,
    #[error("invalid token: {0:?}")]
    InvalidToken(InvalidReason),
    #[error("insufficient scope: {required:?}")]
    InsufficientScope { required: Scope },
    #[error("forbidden org")]
    ForbiddenOrg,
    /// A valid API token on a route that is about the signed-in user.
    #[error("not a user token")]
    UserRequired,
    #[error("auth backend unavailable")]
    Unavailable,
    /// The message is logged, never returned to the caller.
    #[error("internal auth error: {0}")]
    Internal(String),
}

impl From<InvalidReason> for AuthError {
    fn from(reason: InvalidReason) -> Self {
        Self::InvalidToken(reason)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidReason {
    BadSignature,
    WrongKind,
    WrongAudience,
    Expired,
    TtlTooLong,
    BadClaims,
    Revoked,
    SessionGone,
    OrgGone,
    HandoffInvalid,
}

impl InvalidReason {
    /// The `error_description` value in `WWW-Authenticate`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadSignature => "bad_signature",
            Self::WrongKind => "wrong_kind",
            Self::WrongAudience => "wrong_audience",
            Self::Expired => "expired",
            Self::TtlTooLong => "ttl_too_long",
            Self::BadClaims => "bad_claims",
            Self::Revoked => "revoked",
            Self::SessionGone => "session_gone",
            Self::OrgGone => "org_gone",
            Self::HandoffInvalid => "handoff_invalid",
        }
    }
}

#[async_trait]
pub trait Authenticator: Send + Sync {
    /// Runs the full check chain on every call; revocation is never cached.
    async fn authenticate(
        &self,
        bearer: &str,
        resource: Resource,
    ) -> Result<AuthContext, AuthError>;

    /// User access JWT only, without an org.
    async fn authenticate_user(&self, bearer: &str) -> Result<UserIdentity, AuthError>;
}

impl AuthError {
    /// `resource_metadata` is never emitted: OAuth discovery is deferred.
    fn challenge(&self) -> Option<String> {
        match self {
            Self::Missing => Some(r#"Bearer realm="session-store""#.into()),
            Self::InvalidToken(reason) => Some(format!(
                r#"Bearer realm="session-store", error="invalid_token", error_description="{}""#,
                reason.as_str()
            )),
            Self::InsufficientScope { required } => Some(format!(
                r#"Bearer error="insufficient_scope", scope="{}""#,
                required.as_str()
            )),
            Self::ForbiddenOrg | Self::UserRequired => {
                Some(r#"Bearer error="insufficient_scope""#.into())
            }
            Self::Unavailable | Self::Internal(_) => None,
        }
    }
}

impl From<&AuthError> for ApiError {
    fn from(err: &AuthError) -> Self {
        match err {
            AuthError::Missing => Self::Unauthorized("a bearer token is required".into()),
            AuthError::InvalidToken(InvalidReason::HandoffInvalid) => {
                Self::Unauthorized("the sign-in is not valid or no longer open".into())
            }
            AuthError::InvalidToken(_) => {
                Self::Unauthorized("the bearer token is not valid".into())
            }
            AuthError::InsufficientScope { required } => Self::ForbiddenScope(format!(
                "the bearer token lacks the {} scope",
                required.as_str()
            )),
            AuthError::ForbiddenOrg => {
                Self::ForbiddenScope("the bearer token has no access to this organization".into())
            }
            AuthError::UserRequired => {
                Self::ForbiddenScope("this endpoint needs a signed-in user".into())
            }
            AuthError::Unavailable => Self::Unavailable,
            AuthError::Internal(detail) => Self::Internal(detail.clone()),
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let mut res = ApiError::from(&self).into_response();
        if let Some(challenge) = self.challenge() {
            res.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::try_from(challenge).expect("challenges are ASCII"),
            );
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_challenge_per_error() {
        let cases = [
            (
                AuthError::Missing,
                401,
                Some(r#"Bearer realm="session-store""#),
            ),
            (
                AuthError::InvalidToken(InvalidReason::TtlTooLong),
                401,
                Some(
                    r#"Bearer realm="session-store", error="invalid_token", error_description="ttl_too_long""#,
                ),
            ),
            (
                AuthError::InsufficientScope {
                    required: Scope::SessionsRead,
                },
                403,
                Some(r#"Bearer error="insufficient_scope", scope="sessions:read""#),
            ),
            (
                AuthError::ForbiddenOrg,
                403,
                Some(r#"Bearer error="insufficient_scope""#),
            ),
            (
                AuthError::UserRequired,
                403,
                Some(r#"Bearer error="insufficient_scope""#),
            ),
            (AuthError::Unavailable, 503, None),
            (AuthError::Internal("detail".into()), 500, None),
        ];
        for (err, status, challenge) in cases {
            let res = err.into_response();
            assert_eq!(res.status().as_u16(), status);
            assert_eq!(
                res.headers()
                    .get(header::WWW_AUTHENTICATE)
                    .map(|v| v.to_str().unwrap()),
                challenge
            );
        }
    }
}
