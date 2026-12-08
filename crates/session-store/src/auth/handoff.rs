//! The OAuth handoff, ported from `crates/remote`: a client without a secret
//! signs a user in through the browser and proves with `app_verifier` that it
//! is the one that started the login.
//!
//! init -> browser: start -> provider -> callback -> client: redeem

use std::{sync::Arc, time::Duration as StdDuration};

use chrono::{DateTime, Duration, Utc};
use rand::{Rng, distr::Alphanumeric};
use reqwest::StatusCode;
use subtle::ConstantTimeEq;
use thiserror::Error;
use url::{Origin, Url};
use uuid::Uuid;

use crate::{
    auth::{
        authenticator::{AuthError, InvalidReason},
        clock::Clock,
        jwt::{JwtService, TokenPair},
        ports::{
            HandoffRow, HandoffStatus, IdentityStore, NewHandoff, ProviderProfile, StoreError,
        },
        provider::{AuthorizationProvider, ProviderError, ProviderRegistry, ProviderUser},
        sst::sha256_hex,
    },
    config::AuthConfig,
};

/// Length of `state` and `app_code`.
const SECRET_LENGTH: usize = 48;
pub const HANDOFF_TTL: Duration = Duration::minutes(10);
const USER_FETCH_MAX_ATTEMPTS: usize = 5;
const USER_FETCH_RETRY_DELAY: StdDuration = StdDuration::from_millis(500);

#[derive(Debug, Error)]
pub enum HandoffError {
    #[error("unknown sign-in provider")]
    UnknownProvider,
    #[error("unknown sign-in attempt")]
    UnknownHandoff,
    #[error("return_to must be a loopback http URL or the configured web UI origin")]
    InvalidReturnTo,
    #[error("app_challenge must be a hex SHA-256")]
    InvalidChallenge,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// `error=` on the way back to the client. Nothing from the provider is echoed.
#[derive(Debug, Clone, Copy)]
enum BrowserError {
    Expired,
    InvalidState,
    AccessDenied,
    ProviderError,
}

impl BrowserError {
    fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::InvalidState => "invalid_state",
            Self::AccessDenied => "access_denied",
            Self::ProviderError => "provider_error",
        }
    }
}

#[derive(Debug)]
pub struct HandoffInit {
    pub handoff_id: Uuid,
    pub authorize_url: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug)]
pub struct Redeemed {
    pub tokens: TokenPair,
    pub user_id: Uuid,
    pub email: String,
}

pub struct OAuthHandoffService {
    identity: Arc<dyn IdentityStore>,
    providers: ProviderRegistry,
    jwt: Arc<JwtService>,
    public_base: String,
    web_ui_origin: Option<Origin>,
    clock: Clock,
}

impl OAuthHandoffService {
    pub fn new(
        identity: Arc<dyn IdentityStore>,
        providers: ProviderRegistry,
        jwt: Arc<JwtService>,
        cfg: &AuthConfig,
        clock: Clock,
    ) -> Self {
        Self {
            identity,
            providers,
            jwt,
            public_base: cfg.public_base(),
            web_ui_origin: cfg.web_ui_origin.as_ref().map(Url::origin),
            clock,
        }
    }

    pub fn provider_names(&self) -> Vec<&'static str> {
        self.providers.names()
    }

    pub async fn initiate(
        &self,
        provider: &str,
        return_to: &str,
        app_challenge: &str,
    ) -> Result<HandoffInit, HandoffError> {
        let provider = self.provider(provider)?;
        let return_to = Url::parse(return_to)
            .ok()
            .filter(|url| self.is_allowed_return_to(url))
            .ok_or(HandoffError::InvalidReturnTo)?;
        if app_challenge.len() != 64 || !app_challenge.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(HandoffError::InvalidChallenge);
        }
        let row = self
            .identity
            .create_handoff(NewHandoff {
                provider: provider.name().into(),
                state: random_secret(),
                return_to: return_to.into(),
                app_challenge: app_challenge.to_ascii_lowercase(),
                expires_at: self.clock.now() + HANDOFF_TTL,
            })
            .await?;
        Ok(HandoffInit {
            handoff_id: row.id,
            authorize_url: format!(
                "{}/v1/oauth/{}/start?handoff_id={}",
                self.public_base, row.provider, row.id
            ),
            expires_at: row.expires_at,
        })
    }

    /// Where to send the browser: the provider, or back with an error.
    pub async fn start(&self, provider: &str, handoff_id: Uuid) -> Result<Url, HandoffError> {
        let provider = self.provider(provider)?;
        let row = self
            .identity
            .handoff(handoff_id)
            .await?
            .filter(|row| row.provider == provider.name())
            .ok_or(HandoffError::UnknownHandoff)?;
        if let Err(error) = self.check_pending(&row) {
            return return_url(&row, &[("error", error.as_str())]);
        }
        Ok(provider.authorize_url(&row.state, &self.redirect_uri(provider)))
    }

    /// Where to send the browser when the provider returns it: back to the
    /// client, with an app code or an error.
    pub async fn callback(
        &self,
        provider: &str,
        state: &str,
        code: Option<&str>,
        provider_error: Option<&str>,
    ) -> Result<Url, HandoffError> {
        let provider = self.provider(provider)?;
        let row = self
            .identity
            .handoff_by_state(state)
            .await?
            .filter(|row| row.provider == provider.name())
            .ok_or(HandoffError::UnknownHandoff)?;
        if let Err(error) = self.check_pending(&row) {
            return return_url(&row, &[("error", error.as_str())]);
        }

        let profile = match (provider_error, code) {
            (Some("access_denied"), _) => Err(BrowserError::AccessDenied),
            (Some(_), _) | (None, None) => Err(BrowserError::ProviderError),
            (None, Some(code)) => self.fetch_profile(provider, code).await.map_err(|err| {
                tracing::warn!(provider = provider.name(), error = %err, "sign-in failed");
                BrowserError::ProviderError
            }),
        };
        let profile = match profile {
            Ok(profile) => profile,
            Err(error) => {
                let code = error.as_str();
                self.identity
                    .set_handoff_status(row.id, HandoffStatus::Error, Some(code))
                    .await?;
                return return_url(&row, &[("error", code)]);
            }
        };

        let user = self.identity.upsert_oauth_user(&profile).await?;
        self.identity.ensure_personal_org(user.id).await?;
        let session = self.identity.create_auth_session(user.id).await?;
        let app_code = random_secret();
        self.identity
            .mark_authorized(row.id, user.id, session.id, &sha256_hex(&app_code))
            .await?;
        return_url(
            &row,
            &[("handoff_id", &row.id.to_string()), ("app_code", &app_code)],
        )
    }

    /// Both secrets are checked before the handoff is used up, so someone who
    /// only saw its id cannot spoil the login.
    pub async fn redeem(
        &self,
        handoff_id: Uuid,
        app_code: &str,
        app_verifier: &str,
    ) -> Result<Redeemed, AuthError> {
        let invalid = || AuthError::InvalidToken(InvalidReason::HandoffInvalid);
        let row = self
            .identity
            .handoff(handoff_id)
            .await?
            .ok_or_else(invalid)?;
        let expected_code = row.app_code_sha256.as_deref().ok_or_else(invalid)?;
        let code_ok = digest_matches(app_code, expected_code);
        let verifier_ok = digest_matches(app_verifier, &row.app_challenge);
        if !(code_ok && verifier_ok) {
            return Err(invalid());
        }

        let row = self
            .identity
            .take_redeemable(handoff_id)
            .await?
            .ok_or_else(invalid)?;
        let (Some(user_id), Some(sid)) = (row.user_id, row.auth_session_id) else {
            return Err(invalid());
        };
        let user = self.identity.user(user_id).await?.ok_or_else(invalid)?;
        let refresh_jti = Uuid::new_v4();
        self.identity.set_current_refresh(sid, refresh_jti).await?;
        self.identity.touch_auth_session(sid).await?;
        let tokens =
            self.jwt
                .user_pair(user_id, sid, &row.provider, refresh_jti, self.clock.now())?;
        tracing::info!(%user_id, auth_session_id = %sid, provider = row.provider, "user signed in");
        Ok(Redeemed {
            tokens,
            user_id,
            email: user.email,
        })
    }

    fn provider(&self, name: &str) -> Result<&dyn AuthorizationProvider, HandoffError> {
        self.providers
            .get(name)
            .ok_or(HandoffError::UnknownProvider)
    }

    fn redirect_uri(&self, provider: &dyn AuthorizationProvider) -> String {
        format!("{}/v1/oauth/{}/callback", self.public_base, provider.name())
    }

    fn is_allowed_return_to(&self, url: &Url) -> bool {
        let loopback = url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        loopback || self.web_ui_origin.as_ref() == Some(&url.origin())
    }

    fn check_pending(&self, row: &HandoffRow) -> Result<(), BrowserError> {
        if row.expires_at <= self.clock.now() {
            Err(BrowserError::Expired)
        } else if row.status != HandoffStatus::Pending {
            Err(BrowserError::InvalidState)
        } else {
            Ok(())
        }
    }

    async fn fetch_profile(
        &self,
        provider: &dyn AuthorizationProvider,
        code: &str,
    ) -> Result<ProviderProfile, ProviderError> {
        let token = provider
            .exchange_code(code, &self.redirect_uri(provider))
            .await?;
        // GitHub may answer 403 for a moment after it issued the token.
        let mut attempt = 1;
        let user = loop {
            match provider.fetch_user(&token).await {
                Err(ProviderError::Status(StatusCode::FORBIDDEN))
                    if attempt < USER_FETCH_MAX_ATTEMPTS =>
                {
                    attempt += 1;
                    tokio::time::sleep(USER_FETCH_RETRY_DELAY).await;
                }
                result => break result?,
            }
        };
        Ok(profile(provider.name(), user))
    }
}

fn profile(provider: &str, user: ProviderUser) -> ProviderProfile {
    let username = user
        .login
        .or_else(|| Some(user.email.as_deref()?.split('@').next()?.to_owned()))
        .unwrap_or_else(|| format!("{provider}-{}", user.id));
    ProviderProfile {
        provider: provider.into(),
        email: user
            .email
            .unwrap_or_else(|| format!("{}@users.noreply.{provider}.com", user.id)),
        provider_user_id: user.id,
        username: Some(username),
        display_name: user.name,
        avatar_url: user.avatar_url,
    }
}

fn return_url(row: &HandoffRow, params: &[(&str, &str)]) -> Result<Url, HandoffError> {
    let mut url = Url::parse(&row.return_to).map_err(|_| HandoffError::InvalidReturnTo)?;
    url.query_pairs_mut().extend_pairs(params);
    Ok(url)
}

fn digest_matches(secret: &str, expected_hex: &str) -> bool {
    sha256_hex(secret)
        .as_bytes()
        .ct_eq(expected_hex.as_bytes())
        .into()
}

fn random_secret() -> String {
    rand::rng()
        .sample_iter(Alphanumeric)
        .take(SECRET_LENGTH)
        .map(char::from)
        .collect()
}
