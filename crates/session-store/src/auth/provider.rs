//! GitHub and Google sign-in, ported from `crates/remote`. The provider's own
//! tokens are used once, to read the profile, and then dropped.

use std::{collections::BTreeMap, error::Error as _, sync::Arc, time::Duration};

use async_trait::async_trait;
use reqwest::{Client, RequestBuilder, StatusCode, redirect};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, de::DeserializeOwned};
use thiserror::Error;
use url::Url;

use crate::config::ProviderCredentials;

const USER_AGENT: &str = "session-store/1.0";
const TIMEOUT: Duration = Duration::from_secs(10);

/// Carries nothing the provider sent, so it is safe to log.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("provider answered {0}")]
    Status(StatusCode),
    #[error("provider request failed: {0}")]
    Transport(String),
    #[error("provider sent an unexpected response")]
    BadResponse,
}

impl From<reqwest::Error> for ProviderError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_decode() {
            return Self::BadResponse;
        }
        let err = err.without_url();
        let mut message = err.to_string();
        let mut source = err.source();
        while let Some(cause) = source {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            source = cause.source();
        }
        Self::Transport(message)
    }
}

#[derive(Debug, Clone)]
pub struct ProviderUser {
    pub id: String,
    pub login: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
}

#[async_trait]
pub trait AuthorizationProvider: Send + Sync {
    /// Lowercase; used in paths, claims and the `provider` of a member.
    fn name(&self) -> &'static str;
    fn authorize_url(&self, state: &str, redirect_uri: &str) -> Url;
    /// Trades the code for the provider's access token.
    async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
    ) -> Result<SecretString, ProviderError>;
    async fn fetch_user(&self, access_token: &SecretString) -> Result<ProviderUser, ProviderError>;
}

#[derive(Default)]
pub struct ProviderRegistry(BTreeMap<&'static str, Arc<dyn AuthorizationProvider>>);

impl ProviderRegistry {
    pub fn register(&mut self, provider: impl AuthorizationProvider + 'static) {
        self.0.insert(provider.name(), Arc::new(provider));
    }

    pub fn get(&self, name: &str) -> Option<&dyn AuthorizationProvider> {
        self.0.get(name).map(AsRef::as_ref)
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.0.keys().copied().collect()
    }
}

/// Redirects are off, so a client secret is never re-sent elsewhere.
fn client() -> Result<Client, ProviderError> {
    Ok(Client::builder()
        .user_agent(USER_AGENT)
        .timeout(TIMEOUT)
        .redirect(redirect::Policy::none())
        .build()?)
}

async fn send_json<T: DeserializeOwned>(req: RequestBuilder) -> Result<T, ProviderError> {
    let res = req.send().await?;
    if !res.status().is_success() {
        return Err(ProviderError::Status(res.status()));
    }
    Ok(res.json().await?)
}

/// GitHub reports a refused code as a 200 without this field.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: SecretString,
}

#[derive(Debug, Clone)]
pub struct GitHubEndpoints {
    pub authorize: Url,
    pub token: Url,
    pub user: Url,
    pub emails: Url,
}

impl Default for GitHubEndpoints {
    fn default() -> Self {
        Self {
            authorize: constant("https://github.com/login/oauth/authorize"),
            token: constant("https://github.com/login/oauth/access_token"),
            user: constant("https://api.github.com/user"),
            emails: constant("https://api.github.com/user/emails"),
        }
    }
}

pub struct GitHubOAuthProvider {
    client: Client,
    credentials: ProviderCredentials,
    endpoints: GitHubEndpoints,
}

impl GitHubOAuthProvider {
    pub fn new(
        credentials: ProviderCredentials,
        endpoints: GitHubEndpoints,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            client: client()?,
            credentials,
            endpoints,
        })
    }

    fn api(&self, url: &Url, access_token: &SecretString) -> RequestBuilder {
        self.client
            .get(url.clone())
            .header("Accept", "application/vnd.github+json")
            .bearer_auth(access_token.expose_secret())
    }
}

#[derive(Deserialize)]
struct GitHubUser {
    id: i64,
    login: String,
    email: Option<String>,
    name: Option<String>,
    avatar_url: Option<String>,
}

#[derive(Deserialize)]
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

    fn authorize_url(&self, state: &str, redirect_uri: &str) -> Url {
        let mut url = self.endpoints.authorize.clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.credentials.client_id)
            .append_pair("state", state)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("allow_signup", "false")
            .append_pair("scope", "read:user user:email");
        url
    }

    async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
    ) -> Result<SecretString, ProviderError> {
        let req = self
            .client
            .post(self.endpoints.token.clone())
            .header("Accept", "application/json")
            .form(&[
                ("client_id", self.credentials.client_id.as_str()),
                (
                    "client_secret",
                    self.credentials.client_secret.expose_secret(),
                ),
                ("code", code),
                ("redirect_uri", redirect_uri),
            ]);
        Ok(send_json::<TokenResponse>(req).await?.access_token)
    }

    async fn fetch_user(&self, access_token: &SecretString) -> Result<ProviderUser, ProviderError> {
        let user: GitHubUser = send_json(self.api(&self.endpoints.user, access_token)).await?;
        let email = match user.email {
            Some(email) => Some(email),
            // Optional: sign-in works without an email address.
            None => send_json::<Vec<GitHubEmail>>(self.api(&self.endpoints.emails, access_token))
                .await
                .unwrap_or_default()
                .into_iter()
                .find(|e| e.primary && e.verified)
                .map(|e| e.email),
        };
        Ok(ProviderUser {
            id: user.id.to_string(),
            login: Some(user.login),
            email,
            name: user.name,
            avatar_url: user.avatar_url,
        })
    }
}

#[derive(Debug, Clone)]
pub struct GoogleEndpoints {
    pub authorize: Url,
    pub token: Url,
    pub userinfo: Url,
}

impl Default for GoogleEndpoints {
    fn default() -> Self {
        Self {
            authorize: constant("https://accounts.google.com/o/oauth2/v2/auth"),
            token: constant("https://oauth2.googleapis.com/token"),
            userinfo: constant("https://openidconnect.googleapis.com/v1/userinfo"),
        }
    }
}

pub struct GoogleOAuthProvider {
    client: Client,
    credentials: ProviderCredentials,
    endpoints: GoogleEndpoints,
}

impl GoogleOAuthProvider {
    pub fn new(
        credentials: ProviderCredentials,
        endpoints: GoogleEndpoints,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            client: client()?,
            credentials,
            endpoints,
        })
    }
}

#[derive(Deserialize)]
struct GoogleUser {
    sub: String,
    email: Option<String>,
    name: Option<String>,
    picture: Option<String>,
}

#[async_trait]
impl AuthorizationProvider for GoogleOAuthProvider {
    fn name(&self) -> &'static str {
        "google"
    }

    /// No `access_type=offline`: Google's refresh token would not be used.
    fn authorize_url(&self, state: &str, redirect_uri: &str) -> Url {
        let mut url = self.endpoints.authorize.clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.credentials.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", "openid email profile")
            .append_pair("state", state);
        url
    }

    async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
    ) -> Result<SecretString, ProviderError> {
        let req = self.client.post(self.endpoints.token.clone()).form(&[
            ("client_id", self.credentials.client_id.as_str()),
            (
                "client_secret",
                self.credentials.client_secret.expose_secret(),
            ),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
        ]);
        Ok(send_json::<TokenResponse>(req).await?.access_token)
    }

    async fn fetch_user(&self, access_token: &SecretString) -> Result<ProviderUser, ProviderError> {
        let req = self
            .client
            .get(self.endpoints.userinfo.clone())
            .bearer_auth(access_token.expose_secret());
        let user: GoogleUser = send_json(req).await?;
        Ok(ProviderUser {
            id: user.sub,
            login: user.email.clone(),
            email: user.email,
            name: user.name,
            avatar_url: user.picture,
        })
    }
}

fn constant(url: &str) -> Url {
    url.parse().expect("a constant URL")
}
