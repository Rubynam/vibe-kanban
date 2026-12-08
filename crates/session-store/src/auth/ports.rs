//! Storage the authenticator needs. Only `auth` and the adapters use these;
//! `http` and `mcp` see [`Authenticator`](super::Authenticator) instead.
//!
//! Secrets never reach a store in clear: it gets SHA-256 digests.

use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use thiserror::Error;
use uuid::Uuid;

use crate::auth::{
    authenticator::AuthError,
    context::{ApiTokenKind, Role},
};

#[derive(Debug, Error)]
pub enum StoreError {
    /// The adapter lacks this operation. Its endpoint must not be mounted.
    #[error("unsupported in this mode")]
    Unsupported,
    #[error("backend unavailable")]
    Unavailable,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl From<StoreError> for AuthError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::Unavailable => Self::Unavailable,
            StoreError::Unsupported | StoreError::Other(_) => Self::Internal(format!("{err:#}")),
        }
    }
}

/// What a provider said about the person who signed in.
#[derive(Debug, Clone)]
pub struct ProviderProfile {
    pub provider: String,
    pub provider_user_id: String,
    pub email: String,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: Uuid,
    pub email: String,
    pub username: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MembershipRow {
    pub org_id: Uuid,
    pub org_name: String,
    pub role: Role,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffStatus {
    Pending,
    Authorized,
    Redeemed,
    Error,
    Expired,
}

/// No `Debug`: `state` must not be logged.
pub struct NewHandoff {
    pub provider: String,
    pub state: String,
    pub return_to: String,
    pub app_challenge: String,
    pub expires_at: DateTime<Utc>,
}

/// No `Debug`: `state` must not be logged.
#[derive(Clone)]
pub struct HandoffRow {
    pub id: Uuid,
    pub provider: String,
    pub state: String,
    pub return_to: String,
    /// Lowercase hex SHA-256 of the client's `app_verifier`.
    pub app_challenge: String,
    pub app_code_sha256: Option<String>,
    pub status: HandoffStatus,
    pub error_code: Option<String>,
    pub user_id: Option<Uuid>,
    pub auth_session_id: Option<Uuid>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct AuthSessionRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub refresh_token_id: Option<Uuid>,
    pub refresh_token_issued_at: Option<DateTime<Utc>>,
    pub previous_refresh_token_id: Option<Uuid>,
    pub previous_refresh_token_grace_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotateOutcome {
    Rotated {
        issued_at: DateTime<Utc>,
    },
    /// `old` was no longer the current refresh token. Nothing changed.
    Lost,
}

#[async_trait]
pub trait IdentityStore: Send + Sync {
    /// Creates or updates the user known by (`provider`, `provider_user_id`).
    async fn upsert_oauth_user(&self, profile: &ProviderProfile) -> Result<UserRow, StoreError>;
    async fn user(&self, user_id: Uuid) -> Result<Option<UserRow>, StoreError>;
    /// A no-op where orgs are static.
    async fn ensure_personal_org(&self, user_id: Uuid) -> Result<(), StoreError>;
    async fn membership(&self, org_id: Uuid, user_id: Uuid) -> Result<Option<Role>, StoreError>;
    async fn memberships(&self, user_id: Uuid) -> Result<Vec<MembershipRow>, StoreError>;
    async fn org_exists(&self, org_id: Uuid) -> Result<bool, StoreError>;

    async fn create_handoff(&self, handoff: NewHandoff) -> Result<HandoffRow, StoreError>;
    async fn handoff(&self, id: Uuid) -> Result<Option<HandoffRow>, StoreError>;
    async fn handoff_by_state(&self, state: &str) -> Result<Option<HandoffRow>, StoreError>;
    async fn set_handoff_status(
        &self,
        id: Uuid,
        status: HandoffStatus,
        error_code: Option<&str>,
    ) -> Result<(), StoreError>;
    /// Changes a pending handoff only, so of two racing callbacks the first
    /// wins and the app code of the second is never redeemable.
    async fn mark_authorized(
        &self,
        id: Uuid,
        user_id: Uuid,
        auth_session_id: Uuid,
        app_code_sha256: &str,
    ) -> Result<(), StoreError>;
    /// Atomically moves an authorized, unexpired handoff to redeemed. `None`
    /// if it was not in that state, so a handoff is returned at most once.
    async fn take_redeemable(&self, id: Uuid) -> Result<Option<HandoffRow>, StoreError>;

    async fn create_auth_session(&self, user_id: Uuid) -> Result<AuthSessionRow, StoreError>;
    /// `None` and a row with `revoked_at` both mean revoked.
    async fn auth_session(&self, id: Uuid) -> Result<Option<AuthSessionRow>, StoreError>;
    async fn set_current_refresh(&self, id: Uuid, jti: Uuid) -> Result<(), StoreError>;
    /// Atomically replaces `old` by `new`, keeping `old` as the previous token
    /// for `overlap_secs`.
    async fn rotate_refresh(
        &self,
        id: Uuid,
        old: Uuid,
        new: Uuid,
        overlap_secs: i64,
    ) -> Result<RotateOutcome, StoreError>;
    async fn revoke_auth_session(&self, id: Uuid) -> Result<(), StoreError>;
    async fn touch_auth_session(&self, id: Uuid) -> Result<(), StoreError>;
}

#[derive(Debug, Clone)]
pub struct ApiTokenRow {
    pub id: Uuid,
    pub org_id: Uuid,
    pub kind: ApiTokenKind,
    pub name: String,
    /// For display. Empty where only the hash is known.
    pub prefix: String,
    pub all_projects: bool,
    pub project_ids: BTreeSet<Uuid>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// No `Debug`: token hashes are not logged.
pub struct NewApiToken {
    pub org_id: Uuid,
    pub kind: ApiTokenKind,
    pub name: String,
    pub prefix: String,
    pub token_sha256: String,
    pub all_projects: bool,
    pub project_ids: BTreeSet<Uuid>,
    pub created_by: Uuid,
    pub expires_at: Option<DateTime<Utc>>,
}

#[async_trait]
pub trait TokenStore: Send + Sync {
    async fn api_token_by_hash(&self, sha256_hex: &str) -> Result<Option<ApiTokenRow>, StoreError>;
    async fn api_token_by_id(&self, id: Uuid) -> Result<Option<ApiTokenRow>, StoreError>;
    async fn create_api_token(&self, token: NewApiToken) -> Result<ApiTokenRow, StoreError>;
    async fn list_api_tokens(
        &self,
        org_id: Uuid,
        created_by: Option<Uuid>,
    ) -> Result<Vec<ApiTokenRow>, StoreError>;
    async fn revoke_api_token(&self, org_id: Uuid, id: Uuid) -> Result<bool, StoreError>;
    async fn touch_api_token(&self, id: Uuid) -> Result<(), StoreError>;
}

/// What the authenticator reads from the session record. Record stores
/// implement it.
#[async_trait]
pub trait SessionLocator: Send + Sync {
    /// The current project of a live, retained session of the org.
    async fn current_project(
        &self,
        org_id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<Uuid>, StoreError>;
    async fn projects_exist(&self, org_id: Uuid, ids: &[Uuid]) -> Result<bool, StoreError>;
}
