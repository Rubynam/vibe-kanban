use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Duration;
use reqwest::Client;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

const USER_AGENT: &str = "VibeKanbanRemote/1.0";

pub(super) const VALIDATE_TOKEN_MAX_RETRIES: u32 = 3;
const RETRY_INTERVAL_SECONDS: u64 = 2;

#[derive(Debug, Clone)]
pub struct AuthorizationGrant {
    pub access_token: SecretString,
    pub token_type: String,
    pub scopes: Vec<String>,
    pub refresh_token: Option<SecretString>,
    pub expires_in: Option<Duration>,
    pub id_token: Option<SecretString>,
}

#[derive(Debug)]
pub struct ProviderUser {
    pub id: String,
    pub login: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Error)]
pub enum TokenValidationError {
    #[error("provider token invalid or revoked")]
    InvalidOrRevoked,
    #[error("provider validation temporarily unavailable: {0}")]
    Temporary(String),
}

impl TokenValidationError {
    fn temporary(message: impl Into<String>) -> Self {
        Self::Temporary(message.into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderTokenDetails {
    pub provider: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
}

#[async_trait]
pub trait AuthorizationProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn scopes(&self) -> &[&str];
    fn authorize_url(&self, state: &str, redirect_uri: &str) -> Result<Url>;
    async fn exchange_code(&self, code: &str, redirect_uri: &str) -> Result<AuthorizationGrant>;
    async fn fetch_user(&self, access_token: &SecretString) -> Result<ProviderUser>;
    async fn validate_token(
        &self,
        token_details: &ProviderTokenDetails,
        max_retries: u32,
    ) -> Result<Option<ProviderTokenDetails>, TokenValidationError>;
}

#[derive(Default)]
pub struct ProviderRegistry {
    providers: HashMap<String, Arc<dyn AuthorizationProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<P>(&mut self, provider: P)
    where
        P: AuthorizationProvider + 'static,
    {
        let key = provider.name().to_lowercase();
        self.providers.insert(key, Arc::new(provider));
    }

    pub fn get(&self, provider: &str) -> Option<Arc<dyn AuthorizationProvider>> {
        let key = provider.to_lowercase();
        self.providers.get(&key).cloned()
    }

    pub fn names(&self) -> Vec<String> {
        let mut names = self.providers.keys().cloned().collect::<Vec<_>>();
        names.sort();
        names
    }
}

pub(crate) struct GitHubOAuthProvider {
    client: Client,
    client_id: String,
    client_secret: SecretString,
}

impl GitHubOAuthProvider {
    pub(crate) fn new(client_id: String, client_secret: SecretString) -> Result<Self> {
        let client = Client::builder().user_agent(USER_AGENT).build()?;
        Ok(Self {
            client,
            client_id,
            client_secret,
        })
    }

    fn parse_scopes(scope: Option<String>) -> Vec<String> {
        scope
            .unwrap_or_default()
            .split(',')
            .filter_map(|value| {
                let trimmed = value.trim();
                (!trimmed.is_empty()).then_some(trimmed.to_string())
            })
            .collect()
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum GitHubTokenResponse {
    Success {
        access_token: String,
        scope: Option<String>,
        token_type: String,
    },
    Error {
        error: String,
        error_description: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
struct GitHubUser {
    id: i64,
    login: String,
    email: Option<String>,
    name: Option<String>,
    avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubEmail {
    email: String,
    primary: bool,
    verified: bool,
}

#[async_trait]
impl AuthorizationProvider for GitHubOAuthProvider {
    fn name(&self) -> &'static str {
        "github"
    }

    fn scopes(&self) -> &[&str] {
        &["read:user", "user:email"]
    }

    fn authorize_url(&self, state: &str, redirect_uri: &str) -> Result<Url> {
        let mut url = Url::parse("https://github.com/login/oauth/authorize")?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("client_id", &self.client_id);
            qp.append_pair("state", state);
            qp.append_pair("redirect_uri", redirect_uri);
            qp.append_pair("allow_signup", "false");
            qp.append_pair("scope", &self.scopes().join(" "));
        }
        Ok(url)
    }

    async fn exchange_code(&self, code: &str, redirect_uri: &str) -> Result<AuthorizationGrant> {
        let response = self
            .client
            .post("https://github.com/login/oauth/access_token")
            .header("Accept", "application/json")
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.expose_secret()),
                ("code", code),
                ("redirect_uri", redirect_uri),
            ])
            .send()
            .await?
            .error_for_status()?;

        match response.json::<GitHubTokenResponse>().await? {
            GitHubTokenResponse::Success {
                access_token,
                scope,
                token_type,
            } => Ok(AuthorizationGrant {
                access_token: SecretString::new(access_token.into()),
                token_type,
                scopes: Self::parse_scopes(scope),
                refresh_token: None,
                expires_in: None,
                id_token: None,
            }),
            GitHubTokenResponse::Error {
                error,
                error_description,
            } => {
                let detail = error_description.unwrap_or_else(|| error.clone());
                anyhow::bail!("github token exchange failed: {detail}")
            }
        }
    }

    async fn fetch_user(&self, access_token: &SecretString) -> Result<ProviderUser> {
        let bearer = format!("Bearer {}", access_token.expose_secret());

        let user: GitHubUser = self
            .client
            .get("https://api.github.com/user")
            .header("Accept", "application/vnd.github+json")
            .header("Authorization", &bearer)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let email = if user.email.is_some() {
            user.email
        } else {
            let response = self
                .client
                .get("https://api.github.com/user/emails")
                .header("Accept", "application/vnd.github+json")
                .header("Authorization", bearer)
                .send()
                .await?;

            if response.status().is_success() {
                let emails: Vec<GitHubEmail> = response
                    .json()
                    .await
                    .context("failed to parse GitHub email response")?;
                emails
                    .into_iter()
                    .find(|entry| entry.primary && entry.verified)
                    .map(|entry| entry.email)
            } else {
                None
            }
        };

        Ok(ProviderUser {
            id: user.id.to_string(),
            login: Some(user.login),
            email,
            name: user.name,
            avatar_url: user.avatar_url,
        })
    }

    async fn validate_token(
        &self,
        token_details: &ProviderTokenDetails,
        max_retries: u32,
    ) -> Result<Option<ProviderTokenDetails>, TokenValidationError> {
        let mut attempt = 0;
        let access_token = SecretString::new(token_details.access_token.clone().into_boxed_str());

        loop {
            attempt += 1;

            let response = match self
                .client
                .get("https://api.github.com/rate_limit")
                .header(
                    "Authorization",
                    format!("Bearer {}", access_token.expose_secret()),
                )
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    if attempt >= max_retries {
                        return Err(TokenValidationError::temporary(format!(
                            "request failed: {err}"
                        )));
                    }
                    tokio::time::sleep(tokio::time::Duration::from_secs(RETRY_INTERVAL_SECONDS))
                        .await;
                    continue;
                }
            };

            match response.status() {
                reqwest::StatusCode::OK => {
                    // GitHub tokens don't expire
                    return Ok(None);
                }
                reqwest::StatusCode::UNAUTHORIZED => {
                    return Err(TokenValidationError::InvalidOrRevoked);
                }
                reqwest::StatusCode::FORBIDDEN => {
                    // Check if rate limited
                    let rate_limit_remaining = response
                        .headers()
                        .get("x-ratelimit-remaining")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<i32>().ok())
                        .unwrap_or(1);

                    if rate_limit_remaining == 0 {
                        if attempt <= max_retries {
                            // Get reset time and wait
                            if let Some(reset_str) = response
                                .headers()
                                .get("x-ratelimit-reset")
                                .and_then(|v| v.to_str().ok())
                                && let Ok(reset_time) = reset_str.parse::<i64>()
                            {
                                let now = chrono::Utc::now().timestamp();
                                let wait_seconds = (reset_time - now).clamp(0, 5);
                                tokio::time::sleep(tokio::time::Duration::from_secs(
                                    wait_seconds as u64,
                                ))
                                .await;
                                continue;
                            }
                        }
                        return Err(TokenValidationError::temporary("rate limited by GitHub"));
                    } else {
                        return Err(TokenValidationError::temporary(
                            "access forbidden during validation",
                        ));
                    }
                }
                status => {
                    if status.is_server_error() && attempt <= max_retries {
                        tokio::time::sleep(tokio::time::Duration::from_secs(
                            RETRY_INTERVAL_SECONDS,
                        ))
                        .await;
                        continue;
                    }
                    return Err(TokenValidationError::temporary(format!(
                        "unexpected validation status: {status}"
                    )));
                }
            }
        }
    }
}
