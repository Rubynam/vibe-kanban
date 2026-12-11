//! Env-only configuration of the session-store client.

use std::fmt;

use thiserror::Error;
use url::Url;
use uuid::Uuid;

pub const URL_VAR: &str = "SESSION_STORE_URL";
pub const TOKEN_VAR: &str = "SESSION_STORE_API_TOKEN";
pub const ORG_VAR: &str = "SESSION_STORE_ORG_ID";

const TOKEN_PREFIX: &str = "sst_";

#[derive(Clone)]
pub struct SessionStoreConfig {
    pub url: Url,
    /// The local server's `sst_…` token. Never logged.
    pub token: String,
    pub org_id: Uuid,
}

impl fmt::Debug for SessionStoreConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionStoreConfig")
            .field("url", &self.url.as_str())
            .field("token", &"<redacted>")
            .field("org_id", &self.org_id)
            .finish()
    }
}

/// Names the variable, never its value.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("{0} is not set, while other SESSION_STORE_* variables are")]
    Missing(&'static str),
    #[error("{0} is not valid")]
    Invalid(&'static str),
}

impl SessionStoreConfig {
    /// `Ok(None)` when none of the three variables is set.
    pub fn from_env() -> Result<Option<Self>, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// An empty value counts as unset.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, ConfigError> {
        let get = |name| {
            lookup(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let (url, token, org) = (get(URL_VAR), get(TOKEN_VAR), get(ORG_VAR));
        if url.is_none() && token.is_none() && org.is_none() {
            return Ok(None);
        }
        let url = url.ok_or(ConfigError::Missing(URL_VAR))?;
        let token = token.ok_or(ConfigError::Missing(TOKEN_VAR))?;
        let org = org.ok_or(ConfigError::Missing(ORG_VAR))?;

        let url = Url::parse(&url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
            .ok_or(ConfigError::Invalid(URL_VAR))?;
        if !token.starts_with(TOKEN_PREFIX) || token.len() == TOKEN_PREFIX.len() {
            return Err(ConfigError::Invalid(TOKEN_VAR));
        }
        let org_id = Uuid::parse_str(&org).map_err(|_| ConfigError::Invalid(ORG_VAR))?;
        Ok(Some(Self { url, token, org_id }))
    }

    /// `POST` target of the event batches.
    pub fn events_url(&self) -> String {
        format!(
            "{}/v1/orgs/{}/events",
            self.url.as_str().trim_end_matches('/'),
            self.org_id
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn parse(vars: &[(&str, &str)]) -> Result<Option<SessionStoreConfig>, ConfigError> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        SessionStoreConfig::from_lookup(|k| vars.get(k).cloned())
    }

    const ORG: &str = "0193a7a4-0000-7000-8000-000000000001";

    #[test]
    fn unset_or_empty_is_not_configured() {
        assert_eq!(parse(&[]).unwrap().map(|c| c.org_id), None);
        let empty = parse(&[(URL_VAR, ""), (TOKEN_VAR, " "), (ORG_VAR, "")]);
        assert!(empty.unwrap().is_none());
    }

    #[test]
    fn all_three_valid_is_configured() {
        let config = parse(&[
            (URL_VAR, "http://127.0.0.1:8091/"),
            (TOKEN_VAR, "sst_abc"),
            (ORG_VAR, ORG),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            config.events_url(),
            format!("http://127.0.0.1:8091/v1/orgs/{ORG}/events")
        );
        assert!(!format!("{config:?}").contains("sst_abc"));
    }

    #[test]
    fn partial_or_invalid_is_an_error_naming_the_variable() {
        assert_eq!(
            parse(&[(URL_VAR, "http://x")]).unwrap_err(),
            ConfigError::Missing(TOKEN_VAR)
        );
        let bad = |url: &str, token: &str, org: &str| {
            parse(&[(URL_VAR, url), (TOKEN_VAR, token), (ORG_VAR, org)]).unwrap_err()
        };
        assert_eq!(bad("ftp://x", "sst_a", ORG), ConfigError::Invalid(URL_VAR));
        assert_eq!(
            bad("not a url", "sst_a", ORG),
            ConfigError::Invalid(URL_VAR)
        );
        assert_eq!(bad("http://x", "abc", ORG), ConfigError::Invalid(TOKEN_VAR));
        assert_eq!(
            bad("http://x", "sst_", ORG),
            ConfigError::Invalid(TOKEN_VAR)
        );
        assert_eq!(
            bad("http://x", "sst_a", "nope"),
            ConfigError::Invalid(ORG_VAR)
        );
        let err = bad("http://x", "secret", ORG).to_string();
        assert!(!err.contains("secret"));
    }
}
