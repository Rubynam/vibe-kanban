//! User sign-in to session-store and the Web UI read proxy (spec 02, story
//! 8b-1). The local server signs the user in with the OAuth handoff, keeps
//! the refresh token on disk and the access token in memory, and forwards an
//! allowlist of read routes with that access token.
//!
//! Nothing here logs a token, an app code, a request body or a query.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;
use ts_rs::TS;
use utils::jwt::extract_expiration;
use uuid::Uuid;

use super::{
    client::{RawReply, ReadClient},
    config::SessionStoreConfig,
    readiness::{self, StoreStatus},
};
use crate::services::oauth_credentials::{Credentials, OAuthCredentials};

/// An access token with less than this left is refreshed before use.
pub const REFRESH_LEEWAY_SECS: i64 = 20;
/// How long `status` waits for the profile of a restored sign-in.
pub const STATUS_PROFILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// The largest request body the proxy forwards.
pub const MAX_PROXY_BODY_BYTES: usize = 64 * 1024;

/// What went wrong. Carries codes and statuses only, never a token.
#[derive(Debug, Error)]
pub enum SessionStoreAuthError {
    #[error("not signed in to session-store")]
    SignedOut,
    #[error("session-store is unreachable")]
    Unavailable,
    #[error("the sign-in expired or was already used")]
    HandoffExpired,
    #[error("the account is not a member of the configured organization")]
    OrgMismatch,
    #[error("session-store answered {status} {code}")]
    Rejected { status: u16, code: String },
    #[error("the route is not proxied")]
    RouteNotAllowed,
    #[error("the route names another organization")]
    ForbiddenScope,
    #[error("session-store answered with an unexpected body")]
    BadResponse,
    #[error("failed to store the session-store credentials: {0}")]
    Storage(#[source] std::io::Error),
}

impl SessionStoreAuthError {
    /// The HTTP status the local server answers with.
    pub fn status(&self) -> u16 {
        match self {
            Self::SignedOut => 401,
            Self::Unavailable => 503,
            Self::HandoffExpired => 400,
            Self::OrgMismatch => 403,
            Self::Rejected { status, .. } => *status,
            Self::RouteNotAllowed => 404,
            Self::ForbiddenScope => 403,
            Self::BadResponse => 502,
            Self::Storage(_) => 500,
        }
    }

    /// The `error.code` of the envelope the local server answers with.
    pub fn code(&self) -> &str {
        match self {
            Self::SignedOut => "session_store_signed_out",
            Self::Unavailable => "unavailable",
            Self::HandoffExpired => "handoff_expired",
            Self::OrgMismatch => "org_mismatch",
            Self::Rejected { code, .. } => code,
            Self::RouteNotAllowed => "route_not_proxied",
            Self::ForbiddenScope => "forbidden_scope",
            Self::BadResponse => "bad_response",
            Self::Storage(_) => "internal",
        }
    }
}

type Result<T, E = SessionStoreAuthError> = std::result::Result<T, E>;

// ------------------------------------------------------ pending handoffs ---

struct PendingHandoff {
    app_verifier: String,
    expires_at: DateTime<Utc>,
}

/// Sign-ins started and not yet completed, by handoff id. Separate from the
/// VK Cloud handoffs. An entry is used once and is dropped after the
/// store's `expires_at`.
#[derive(Default)]
pub struct PendingHandoffs {
    inner: Mutex<HashMap<Uuid, PendingHandoff>>,
}

impl PendingHandoffs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, handoff_id: Uuid, app_verifier: String, expires_at: DateTime<Utc>) {
        let now = Utc::now();
        let mut map = self.inner.lock().expect("handoff map lock");
        map.retain(|_, pending| pending.expires_at > now);
        map.insert(
            handoff_id,
            PendingHandoff {
                app_verifier,
                expires_at,
            },
        );
    }

    /// Removes the entry; returns its verifier unless it has expired.
    pub fn take(&self, handoff_id: &Uuid) -> Option<String> {
        let pending = self
            .inner
            .lock()
            .expect("handoff map lock")
            .remove(handoff_id)?;
        (pending.expires_at > Utc::now()).then_some(pending.app_verifier)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().expect("handoff map lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ----------------------------------------------------------- wire types ---

/// Answer of `POST /api/session-store/auth/init`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(rename = "SessionStoreInitResponse")]
pub struct InitResponse {
    pub handoff_id: Uuid,
    pub authorize_url: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct RedeemResponse {
    access_token: String,
    refresh_token: String,
    user_id: Uuid,
    email: String,
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: String,
}

#[derive(Deserialize)]
struct MeResponse {
    user: MeUser,
    memberships: Vec<Membership>,
}

#[derive(Deserialize)]
struct MeUser {
    id: Uuid,
    email: String,
}

#[derive(Deserialize)]
struct Membership {
    org_id: Uuid,
}

/// The signed-in user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Profile {
    pub user_id: Uuid,
    pub email: String,
}

/// Answer of `GET /api/session-store/auth/status`. Never holds a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, TS)]
#[ts(rename = "SessionStoreAuthStatus")]
pub struct AuthStatus {
    pub configured: bool,
    pub signed_in: bool,
    pub user_id: Option<Uuid>,
    pub email: Option<String>,
    pub org_id: Uuid,
}

// ---------------------------------------------------------------- proxy ---

/// Matches `method` and `path` (after `/v1/`) against the proxy allowlist.
/// Returns the route name for logs and the path segments to forward.
pub fn allowed_route<'p>(
    method: &Method,
    path: &'p str,
    org_id: Uuid,
) -> Result<(&'static str, Vec<&'p str>)> {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return Err(SessionStoreAuthError::RouteNotAllowed);
    }
    let (route, org) = match (method, segments.as_slice()) {
        (&Method::GET, ["me"]) => return Ok(("me", segments)),
        (&Method::POST, ["orgs", org, "sessions", "search"]) => ("sessions.search", *org),
        (&Method::GET, ["orgs", org, "sessions"]) => ("sessions.list", *org),
        (&Method::GET, ["orgs", org, "sessions", id]) if *id != "search" => ("sessions.get", *org),
        (&Method::GET, ["orgs", org, "sessions", _, "related"]) => ("sessions.related", *org),
        _ => return Err(SessionStoreAuthError::RouteNotAllowed),
    };
    if Uuid::parse_str(org).ok() != Some(org_id) {
        return Err(SessionStoreAuthError::ForbiddenScope);
    }
    Ok((route, segments))
}

// -------------------------------------------------------------- service ---

/// Sign-in, credentials and the read proxy of one configured session-store.
pub struct SessionStoreAuth {
    client: ReadClient,
    org_id: Uuid,
    credentials: Arc<OAuthCredentials>,
    /// One refresh at a time: the store revokes the whole sign-in when an
    /// old refresh token is reused outside its overlap window.
    refresh_lock: tokio::sync::Mutex<()>,
    pending: Arc<PendingHandoffs>,
    profile: tokio::sync::RwLock<Option<Profile>>,
}

impl SessionStoreAuth {
    /// Builds the service and loads the saved refresh token, if any.
    pub async fn new(
        config: &SessionStoreConfig,
        credentials_path: PathBuf,
        pending: Arc<PendingHandoffs>,
    ) -> Result<Self, reqwest::Error> {
        let credentials = Arc::new(OAuthCredentials::new(credentials_path));
        if let Err(err) = credentials.load().await {
            tracing::warn!(error = %err, "failed to load the session-store credentials");
        }
        Ok(Self {
            client: ReadClient::new(config)?,
            org_id: config.org_id,
            credentials,
            refresh_lock: tokio::sync::Mutex::new(()),
            pending,
            profile: tokio::sync::RwLock::new(None),
        })
    }

    pub fn org_id(&self) -> Uuid {
        self.org_id
    }

    /// Starts a sign-in. The verifier stays here; only its SHA-256 is sent.
    pub async fn init(&self, provider: &str, return_to: &str) -> Result<InitResponse> {
        let app_verifier = new_secret();
        let body = json!({
            "provider": provider,
            "return_to": return_to,
            "app_challenge": sha256_hex(&app_verifier),
        });
        let reply = self
            .client
            .post_json(&["oauth", "web", "init"], None, &body)
            .await
            .map_err(|_| SessionStoreAuthError::Unavailable)?;
        if !reply.status.is_success() {
            return Err(rejected(&reply));
        }
        let init: InitResponse =
            serde_json::from_slice(&reply.body).map_err(|_| SessionStoreAuthError::BadResponse)?;
        self.pending
            .insert(init.handoff_id, app_verifier, init.expires_at);
        Ok(init)
    }

    /// Redeems a sign-in. Saves the credentials only when the account is a
    /// member of the configured org; otherwise signs the new session out.
    pub async fn complete(&self, handoff_id: Uuid, app_code: &str) -> Result<Profile> {
        let app_verifier = self
            .pending
            .take(&handoff_id)
            .ok_or(SessionStoreAuthError::HandoffExpired)?;
        let body = json!({
            "handoff_id": handoff_id,
            "app_code": app_code,
            "app_verifier": app_verifier,
        });
        let reply = self
            .client
            .post_json(&["oauth", "web", "redeem"], None, &body)
            .await
            .map_err(|_| SessionStoreAuthError::Unavailable)?;
        if reply.status.is_server_error() {
            return Err(SessionStoreAuthError::Unavailable);
        }
        if !reply.status.is_success() {
            // An unknown, used or expired handoff.
            return Err(SessionStoreAuthError::HandoffExpired);
        }
        let redeemed: RedeemResponse =
            serde_json::from_slice(&reply.body).map_err(|_| SessionStoreAuthError::BadResponse)?;

        let checked = self.check_membership(&redeemed.access_token).await;
        if let Err(err) = checked {
            self.remote_logout(&redeemed.access_token).await;
            if matches!(err, SessionStoreAuthError::OrgMismatch) {
                tracing::warn!("session-store sign-in refused: account not in the org");
            }
            return Err(err);
        }
        let expires_at = match extract_expiration(&redeemed.access_token) {
            Ok(at) => at,
            Err(_) => {
                self.remote_logout(&redeemed.access_token).await;
                return Err(SessionStoreAuthError::BadResponse);
            }
        };

        // Revoke the previous sign-in, best effort, so its refresh token
        // does not stay valid on the store.
        if self.credentials.get().await.is_some()
            && let Ok(old) = self.access_token().await
        {
            self.remote_logout(&old).await;
        }

        let _guard = self.refresh_lock.lock().await;
        self.credentials
            .save(&Credentials {
                access_token: Some(redeemed.access_token),
                refresh_token: redeemed.refresh_token,
                expires_at: Some(expires_at),
            })
            .await
            .map_err(SessionStoreAuthError::Storage)?;
        let profile = Profile {
            user_id: redeemed.user_id,
            email: redeemed.email,
        };
        *self.profile.write().await = Some(profile.clone());
        tracing::info!("signed in to session-store");
        Ok(profile)
    }

    /// `{configured, signed_in, user_id, email, org_id}`; never a token.
    pub async fn status(&self) -> AuthStatus {
        let mut signed_in = self.credentials.get().await.is_some();
        let mut profile = self.profile.read().await.clone();
        if signed_in && profile.is_none() {
            // After a restart only the refresh token is known.
            // Bounded: a store that does not answer must not hold status
            // up; signed_in then comes from the file alone.
            match tokio::time::timeout(STATUS_PROFILE_TIMEOUT, self.fetch_profile()).await {
                Ok(Ok(fetched)) => profile = Some(fetched),
                Ok(Err(SessionStoreAuthError::SignedOut)) => signed_in = false,
                Ok(Err(_)) | Err(_) => {}
            }
        }
        let profile = profile.filter(|_| signed_in);
        AuthStatus {
            configured: true,
            signed_in,
            user_id: profile.as_ref().map(|p| p.user_id),
            email: profile.map(|p| p.email),
            org_id: self.org_id,
        }
    }

    /// The state of the store and its embedder. Needs no sign-in.
    pub async fn store_status(&self) -> StoreStatus {
        readiness::read(&self.client).await
    }

    /// Signs out on the store when it can, and always locally.
    pub async fn logout(&self) -> Result<()> {
        if self.credentials.get().await.is_some()
            && let Ok(token) = self.access_token().await
        {
            self.remote_logout(&token).await;
        }
        let _guard = self.refresh_lock.lock().await;
        self.forget().await
    }

    /// Forwards one allowlisted read with the user's access token. A 401
    /// from the store refreshes and retries once. Logs the method, route,
    /// status and duration only.
    pub async fn proxy(
        &self,
        method: Method,
        path: &str,
        query: Option<&str>,
        body: Vec<u8>,
    ) -> Result<RawReply> {
        let started = Instant::now();
        let (route, result) = match allowed_route(&method, path, self.org_id) {
            Ok((route, segments)) => {
                let body = (!body.is_empty()).then_some(body);
                (route, self.authed(&method, &segments, query, body).await)
            }
            Err(err) => ("not_allowed", Err(err)),
        };
        let status = match &result {
            Ok(reply) => reply.status.as_u16(),
            Err(err) => err.status(),
        };
        tracing::info!(
            method = %method,
            route,
            status,
            duration_ms = started.elapsed().as_millis() as u64,
            "session-store proxy"
        );
        result
    }

    /// A valid access token, refreshed first when less than
    /// [`REFRESH_LEEWAY_SECS`] remain.
    pub async fn access_token(&self) -> Result<String> {
        if let Some(token) = self.fresh_token().await? {
            return Ok(token);
        }
        let _guard = self.refresh_lock.lock().await;
        if let Some(token) = self.fresh_token().await? {
            return Ok(token);
        }
        self.refresh().await
    }

    async fn authed(
        &self,
        method: &Method,
        segments: &[&str],
        query: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<RawReply> {
        let token = self.access_token().await?;
        let reply = self
            .client
            .send(method.clone(), segments, query, Some(&token), body.clone())
            .await
            .map_err(|_| SessionStoreAuthError::Unavailable)?;
        if reply.status != StatusCode::UNAUTHORIZED {
            return Ok(reply);
        }
        let token = self.refresh_after_rejection(&token).await?;
        let reply = self
            .client
            .send(method.clone(), segments, query, Some(&token), body)
            .await
            .map_err(|_| SessionStoreAuthError::Unavailable)?;
        if reply.status == StatusCode::UNAUTHORIZED {
            // Refused even with a fresh token: the sign-in is gone.
            let _guard = self.refresh_lock.lock().await;
            self.forget().await?;
            return Err(SessionStoreAuthError::SignedOut);
        }
        Ok(reply)
    }

    async fn fresh_token(&self) -> Result<Option<String>> {
        let creds = self
            .credentials
            .get()
            .await
            .ok_or(SessionStoreAuthError::SignedOut)?;
        let leeway = ChronoDuration::seconds(REFRESH_LEEWAY_SECS);
        Ok(creds
            .access_token
            .clone()
            .filter(|_| !creds.expires_soon(leeway)))
    }

    /// After the store refused `rejected`: use a newer token if another
    /// request already refreshed, else refresh.
    async fn refresh_after_rejection(&self, rejected: &str) -> Result<String> {
        let _guard = self.refresh_lock.lock().await;
        if let Some(token) = self.fresh_token().await?
            && token != rejected
        {
            return Ok(token);
        }
        self.refresh().await
    }

    /// Call with `refresh_lock` held. Saves the new refresh token before the
    /// new access token is used; a 401 signs out, a network error keeps the
    /// credentials.
    async fn refresh(&self) -> Result<String> {
        let creds = self
            .credentials
            .get()
            .await
            .ok_or(SessionStoreAuthError::SignedOut)?;
        // Spawned: once sent, a rotation is saved even if the caller is
        // dropped (as by the timeout of `status`), so the token the store
        // considers current is never lost.
        let (client, store) = (self.client.clone(), self.credentials.clone());
        let outcome = tokio::spawn(rotate(client, store, creds.refresh_token))
            .await
            .map_err(|_| SessionStoreAuthError::Unavailable)?;
        if matches!(outcome, Err(SessionStoreAuthError::SignedOut)) {
            self.forget().await?;
        }
        outcome
    }

    async fn check_membership(&self, access_token: &str) -> Result<()> {
        let me = self.me(access_token).await?;
        if me.memberships.iter().any(|m| m.org_id == self.org_id) {
            Ok(())
        } else {
            Err(SessionStoreAuthError::OrgMismatch)
        }
    }

    async fn me(&self, access_token: &str) -> Result<MeResponse> {
        let reply = self
            .client
            .send(Method::GET, &["me"], None, Some(access_token), None)
            .await
            .map_err(|_| SessionStoreAuthError::Unavailable)?;
        if !reply.status.is_success() {
            return Err(rejected(&reply));
        }
        serde_json::from_slice(&reply.body).map_err(|_| SessionStoreAuthError::BadResponse)
    }

    async fn fetch_profile(&self) -> Result<Profile> {
        let reply = self.authed(&Method::GET, &["me"], None, None).await?;
        if !reply.status.is_success() {
            return Err(rejected(&reply));
        }
        let me: MeResponse =
            serde_json::from_slice(&reply.body).map_err(|_| SessionStoreAuthError::BadResponse)?;
        let profile = Profile {
            user_id: me.user.id,
            email: me.user.email,
        };
        *self.profile.write().await = Some(profile.clone());
        Ok(profile)
    }

    /// Best effort: the local sign-out happens whatever the store says.
    async fn remote_logout(&self, access_token: &str) {
        let sent = self
            .client
            .send(
                Method::POST,
                &["oauth", "logout"],
                None,
                Some(access_token),
                None,
            )
            .await;
        if let Ok(reply) = sent
            && !reply.status.is_success()
        {
            tracing::debug!(
                status = reply.status.as_u16(),
                "session-store logout refused"
            );
        }
    }

    /// Deletes the credentials file and the cached profile.
    async fn forget(&self) -> Result<()> {
        *self.profile.write().await = None;
        self.credentials
            .clear()
            .await
            .map_err(SessionStoreAuthError::Storage)
    }
}

/// `POST /v1/tokens/refresh`, then saves the new pair: the refresh token
/// to the file before the access token is used. A 401 means signed out; a
/// network error or another status keeps the credentials.
async fn rotate(
    client: ReadClient,
    store: Arc<OAuthCredentials>,
    refresh_token: String,
) -> Result<String> {
    let body = json!({"refresh_token": refresh_token});
    let reply = match client.post_json(&["tokens", "refresh"], None, &body).await {
        Ok(reply) => reply,
        Err(_) => {
            tracing::warn!("session-store token refresh failed: unreachable");
            return Err(SessionStoreAuthError::Unavailable);
        }
    };
    if reply.status == StatusCode::UNAUTHORIZED {
        tracing::warn!("session-store refused the refresh token; signed out");
        return Err(SessionStoreAuthError::SignedOut);
    }
    if !reply.status.is_success() {
        tracing::warn!(
            status = reply.status.as_u16(),
            "session-store token refresh failed"
        );
        return Err(SessionStoreAuthError::Unavailable);
    }
    let tokens: RefreshResponse =
        serde_json::from_slice(&reply.body).map_err(|_| SessionStoreAuthError::BadResponse)?;
    let expires_at =
        extract_expiration(&tokens.access_token).map_err(|_| SessionStoreAuthError::BadResponse)?;
    store
        .save(&Credentials {
            access_token: Some(tokens.access_token.clone()),
            refresh_token: tokens.refresh_token,
            expires_at: Some(expires_at),
        })
        .await
        .map_err(SessionStoreAuthError::Storage)?;
    Ok(tokens.access_token)
}

fn rejected(reply: &RawReply) -> SessionStoreAuthError {
    if reply.status.is_server_error() {
        return SessionStoreAuthError::Unavailable;
    }
    SessionStoreAuthError::Rejected {
        status: reply.status.as_u16(),
        code: reply
            .error_code()
            .unwrap_or_else(|| reply.status.as_u16().to_string()),
    }
}

/// 64 hex characters from two random UUIDs (244 random bits).
fn new_secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub fn sha256_hex(input: &str) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(64);
    for byte in Sha256::digest(input.as_bytes()) {
        let _ = write!(output, "{byte:02x}");
    }
    output
}
