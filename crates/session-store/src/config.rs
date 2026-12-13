//! Process configuration read once at startup from `SESSION_STORE_*` env vars.
//!
//! An empty (or whitespace-only) value counts as unset.

use std::{collections::BTreeMap, net::SocketAddr, ops::RangeInclusive, path::PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use secrecy::{ExposeSecret, SecretSlice, SecretString};
use thiserror::Error;
use url::{Host, Url};

use crate::{auth::jwt::MAX_AGENT_TTL_SECS, mcp::DEFAULT_MAX_LEGACY_SESSIONS};

pub const ENV_PREFIX: &str = "SESSION_STORE_";
pub const EMBEDDER_PREFIX: &str = "SESSION_STORE_EMBEDDER_";

pub const VAR_LISTEN_ADDR: &str = "SESSION_STORE_LISTEN_ADDR";
pub const VAR_CONFIG: &str = "SESSION_STORE_CONFIG";
pub const VAR_DATABASE_URL: &str = "SESSION_STORE_DATABASE_URL";
pub const VAR_DATABASE_URL_FILE: &str = "SESSION_STORE_DATABASE_URL_FILE";
pub const VAR_MAX_BYTES: &str = "SESSION_STORE_MAX_BYTES";
pub const VAR_MAX_SESSIONS: &str = "SESSION_STORE_MAX_SESSIONS";
pub const VAR_MCP_LEGACY_SESSIONS: &str = "SESSION_STORE_MCP_LEGACY_SESSIONS";
pub const VAR_MCP_MAX_LEGACY_SESSIONS: &str = "SESSION_STORE_MCP_MAX_LEGACY_SESSIONS";

pub const VAR_PUBLIC_URL: &str = "SESSION_STORE_PUBLIC_URL";
pub const VAR_JWT_SECRET: &str = "SESSION_STORE_JWT_SECRET";
pub const VAR_JWT_SECRET_FILE: &str = "SESSION_STORE_JWT_SECRET_FILE";
pub const VAR_ACCESS_TTL: &str = "SESSION_STORE_ACCESS_TOKEN_TTL_SECS";
pub const VAR_REFRESH_TTL: &str = "SESSION_STORE_REFRESH_TOKEN_TTL_DAYS";
pub const VAR_REFRESH_OVERLAP: &str = "SESSION_STORE_REFRESH_TOKEN_OVERLAP_SECS";
pub const VAR_AGENT_TTL: &str = "SESSION_STORE_AGENT_TOKEN_TTL_SECS";
pub const VAR_GITHUB_CLIENT_ID: &str = "SESSION_STORE_GITHUB_CLIENT_ID";
pub const VAR_GITHUB_CLIENT_SECRET: &str = "SESSION_STORE_GITHUB_CLIENT_SECRET";
pub const VAR_GITHUB_CLIENT_SECRET_FILE: &str = "SESSION_STORE_GITHUB_CLIENT_SECRET_FILE";
pub const VAR_GOOGLE_CLIENT_ID: &str = "SESSION_STORE_GOOGLE_CLIENT_ID";
pub const VAR_GOOGLE_CLIENT_SECRET: &str = "SESSION_STORE_GOOGLE_CLIENT_SECRET";
pub const VAR_GOOGLE_CLIENT_SECRET_FILE: &str = "SESSION_STORE_GOOGLE_CLIENT_SECRET_FILE";
pub const VAR_WEB_UI_ORIGIN: &str = "SESSION_STORE_WEB_UI_ORIGIN";

pub const MIN_JWT_SECRET_BYTES: usize = 32;

pub const DEFAULT_LISTEN_ADDR: &str = "0.0.0.0:8090";
/// 512 MiB.
pub const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("{0} is required but not set")]
    MissingVar(&'static str),
    #[error("{var} is invalid: {reason}")]
    InvalidVar { var: &'static str, reason: String },
    #[error("embedder_unsupported: {var} is set, but this build has no embedder")]
    EmbedderUnsupported { var: String },
}

impl ConfigError {
    /// Stable snake_case code used in the startup log line.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmbedderUnsupported { .. } => "embedder_unsupported",
            Self::MissingVar(_) | Self::InvalidVar { .. } => "invalid_config",
        }
    }
}

/// One OAuth app. `Debug` redacts the secret.
#[derive(Debug, Clone)]
pub struct ProviderCredentials {
    pub client_id: String,
    pub client_secret: SecretString,
}

/// `Debug` redacts the secrets.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// The canonical external URL: `iss`, every `aud` and the OAuth redirects.
    pub public_url: Url,
    /// The decoded HS256 key.
    pub jwt_secret: SecretSlice<u8>,
    pub access_token_ttl_secs: i64,
    pub refresh_token_ttl_days: i64,
    pub refresh_token_overlap_secs: i64,
    pub agent_token_ttl_secs: i64,
    pub github: Option<ProviderCredentials>,
    pub google: Option<ProviderCredentials>,
    /// An extra origin a login may return to.
    pub web_ui_origin: Option<Url>,
}

impl AuthConfig {
    /// The public URL without a trailing slash.
    pub fn public_base(&self) -> String {
        self.public_url.as_str().trim_end_matches('/').to_owned()
    }
}

#[derive(Debug, Clone)]
pub struct SessionStoreConfig {
    pub listen_addr: SocketAddr,
    /// Path of the static TOML file holding orgs, members and token hashes.
    pub config_path: PathBuf,
    /// The Postgres database to keep sessions in. Without one they are in
    /// memory, and a restart loses them.
    pub database_url: Option<SecretString>,
    /// The cap on the sessions kept in memory.
    pub max_bytes: u64,
    pub max_sessions: Option<u64>,
    /// Serve MCP clients older than 2026-07-28 (`initialize` and sessions).
    pub mcp_legacy_sessions: bool,
    /// Open legacy MCP sessions at most.
    pub mcp_max_legacy_sessions: usize,
    pub auth: AuthConfig,
}

impl SessionStoreConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        // `vars()` panics on non-UTF-8 entries; skip those instead.
        Self::from_vars(
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        )
    }

    /// Builds the config from an explicit set of variables, so tests never
    /// have to mutate the process environment.
    pub fn from_vars<I>(vars: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let vars = Vars(
            vars.into_iter()
                .filter(|(k, v)| k.starts_with(ENV_PREFIX) && !v.trim().is_empty())
                .collect(),
        );

        // AD-14 (simplified): any non-empty embedder var is fatal, no fallback.
        if let Some(var) = vars.0.keys().find(|k| k.starts_with(EMBEDDER_PREFIX)) {
            return Err(ConfigError::EmbedderUnsupported { var: var.clone() });
        }

        let listen_addr = vars
            .get(VAR_LISTEN_ADDR)
            .unwrap_or(DEFAULT_LISTEN_ADDR)
            .parse::<SocketAddr>()
            .map_err(|e| ConfigError::InvalidVar {
                var: VAR_LISTEN_ADDR,
                reason: e.to_string(),
            })?;

        let config_path = vars
            .get(VAR_CONFIG)
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingVar(VAR_CONFIG))?;

        let database_url = vars.secret(VAR_DATABASE_URL, VAR_DATABASE_URL_FILE)?;
        if let Some(url) = &database_url {
            check_database_url(url)?;
        }

        let max_bytes = match vars.get(VAR_MAX_BYTES) {
            None => DEFAULT_MAX_BYTES,
            Some(raw) => parse_positive(VAR_MAX_BYTES, raw)?,
        };

        let max_sessions = vars
            .get(VAR_MAX_SESSIONS)
            .map(|raw| parse_positive(VAR_MAX_SESSIONS, raw))
            .transpose()?;

        let mcp_legacy_sessions = vars.boolean(VAR_MCP_LEGACY_SESSIONS, true)?;
        let mcp_max_legacy_sessions = match vars.get(VAR_MCP_MAX_LEGACY_SESSIONS) {
            None => DEFAULT_MAX_LEGACY_SESSIONS,
            Some(raw) => parse_positive(VAR_MCP_MAX_LEGACY_SESSIONS, raw)?
                .try_into()
                .map_err(|_| ConfigError::InvalidVar {
                    var: VAR_MCP_MAX_LEGACY_SESSIONS,
                    reason: format!("is too large, got {raw:?}"),
                })?,
        };

        Ok(Self {
            listen_addr,
            config_path,
            database_url,
            max_bytes,
            max_sessions,
            mcp_legacy_sessions,
            mcp_max_legacy_sessions,
            auth: AuthConfig::from_vars(&vars)?,
        })
    }
}

/// The non-empty `SESSION_STORE_*` variables.
struct Vars(BTreeMap<String, String>);

impl Vars {
    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(|v| v.trim())
    }

    /// A secret from `var`, or from the file that `file_var` names.
    fn secret(
        &self,
        var: &'static str,
        file_var: &'static str,
    ) -> Result<Option<SecretString>, ConfigError> {
        let invalid = |reason: String| ConfigError::InvalidVar {
            var: file_var,
            reason,
        };
        match (self.get(var), self.get(file_var)) {
            (Some(_), Some(_)) => Err(invalid(format!("{var} is set too; set only one"))),
            (value, None) => Ok(value.map(Into::into)),
            (None, Some(path)) => {
                let value = std::fs::read_to_string(path)
                    .map_err(|err| invalid(format!("cannot read {path}: {err}")))?;
                match value.trim() {
                    "" => Err(invalid(format!("{path} is empty"))),
                    value => Ok(Some(value.into())),
                }
            }
        }
    }

    /// `true` or `false`, in any case.
    fn boolean(&self, var: &'static str, default: bool) -> Result<bool, ConfigError> {
        let Some(raw) = self.get(var) else {
            return Ok(default);
        };
        match raw.to_ascii_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(ConfigError::InvalidVar {
                var,
                reason: format!("must be true or false, got {raw:?}"),
            }),
        }
    }

    fn integer(
        &self,
        var: &'static str,
        default: i64,
        range: RangeInclusive<i64>,
    ) -> Result<i64, ConfigError> {
        let Some(raw) = self.get(var) else {
            return Ok(default);
        };
        raw.parse()
            .ok()
            .filter(|n| range.contains(n))
            .ok_or_else(|| ConfigError::InvalidVar {
                var,
                reason: format!(
                    "must be an integer from {} to {}, got {raw:?}",
                    range.start(),
                    range.end()
                ),
            })
    }

    /// An `https` URL, or `http` on a loopback host, without anything after
    /// the path.
    fn url(&self, var: &'static str) -> Result<Option<Url>, ConfigError> {
        let Some(raw) = self.get(var) else {
            return Ok(None);
        };
        Url::parse(raw)
            .ok()
            .filter(|url| match url.scheme() {
                "https" => true,
                "http" => is_loopback(url),
                _ => false,
            })
            .filter(|url| {
                url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
            .map(Some)
            .ok_or_else(|| ConfigError::InvalidVar {
                var,
                reason: "must be an https:// URL, or http:// on a loopback host, \
                         without credentials, query or fragment"
                    .into(),
            })
    }

    fn provider(
        &self,
        id_var: &'static str,
        secret_var: &'static str,
        secret_file_var: &'static str,
    ) -> Result<Option<ProviderCredentials>, ConfigError> {
        let lonely = |var, other| ConfigError::InvalidVar {
            var,
            reason: format!("{other} must be set too"),
        };
        match (self.get(id_var), self.secret(secret_var, secret_file_var)?) {
            (None, None) => Ok(None),
            (Some(id), Some(client_secret)) => Ok(Some(ProviderCredentials {
                client_id: id.into(),
                client_secret,
            })),
            (Some(_), None) => Err(lonely(id_var, secret_var)),
            (None, Some(_)) => Err(lonely(secret_var, id_var)),
        }
    }
}

impl AuthConfig {
    fn from_vars(vars: &Vars) -> Result<Self, ConfigError> {
        let public_url = vars
            .url(VAR_PUBLIC_URL)?
            .ok_or(ConfigError::MissingVar(VAR_PUBLIC_URL))?;
        let jwt_secret = vars
            .secret(VAR_JWT_SECRET, VAR_JWT_SECRET_FILE)?
            .ok_or(ConfigError::MissingVar(VAR_JWT_SECRET))?;
        let web_ui_origin = vars.url(VAR_WEB_UI_ORIGIN)?;
        if web_ui_origin.as_ref().is_some_and(|url| url.path() != "/") {
            return Err(ConfigError::InvalidVar {
                var: VAR_WEB_UI_ORIGIN,
                reason: "must be an origin without a path".into(),
            });
        }
        Ok(Self {
            public_url,
            jwt_secret: decode_jwt_secret(&jwt_secret)?,
            access_token_ttl_secs: vars.integer(VAR_ACCESS_TTL, 120, 30..=3600)?,
            refresh_token_ttl_days: vars.integer(VAR_REFRESH_TTL, 365, 1..=365)?,
            refresh_token_overlap_secs: vars.integer(VAR_REFRESH_OVERLAP, 60, 0..=300)?,
            agent_token_ttl_secs: vars.integer(
                VAR_AGENT_TTL,
                MAX_AGENT_TTL_SECS,
                60..=MAX_AGENT_TTL_SECS,
            )?,
            github: vars.provider(
                VAR_GITHUB_CLIENT_ID,
                VAR_GITHUB_CLIENT_SECRET,
                VAR_GITHUB_CLIENT_SECRET_FILE,
            )?,
            google: vars.provider(
                VAR_GOOGLE_CLIENT_ID,
                VAR_GOOGLE_CLIENT_SECRET,
                VAR_GOOGLE_CLIENT_SECRET_FILE,
            )?,
            web_ui_origin,
        })
    }
}

/// The reason never quotes the value.
fn decode_jwt_secret(raw: &SecretString) -> Result<SecretSlice<u8>, ConfigError> {
    STANDARD
        .decode(raw.expose_secret())
        .ok()
        .filter(|key| key.len() >= MIN_JWT_SECRET_BYTES)
        .map(Into::into)
        .ok_or_else(|| ConfigError::InvalidVar {
            var: VAR_JWT_SECRET,
            reason: format!("must be standard base64 of at least {MIN_JWT_SECRET_BYTES} bytes"),
        })
}

/// What sqlx takes after the `?` of a database URL.
const DATABASE_URL_PARAMS: [&str; 18] = [
    "sslmode",
    "ssl-mode",
    "sslrootcert",
    "ssl-root-cert",
    "ssl-ca",
    "sslcert",
    "ssl-cert",
    "sslkey",
    "ssl-key",
    "statement-cache-capacity",
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "password",
    "application_name",
    "options",
];

/// The reason never quotes the value, which holds a password.
fn check_database_url(raw: &SecretString) -> Result<(), ConfigError> {
    let invalid = |reason: &str| ConfigError::InvalidVar {
        var: VAR_DATABASE_URL,
        reason: reason.into(),
    };
    let url = Url::parse(raw.expose_secret()).ok();
    let url = url
        .filter(|url| matches!(url.scheme(), "postgres" | "postgresql"))
        .ok_or_else(|| {
            invalid(
                "must be a postgres:// URL, with special characters in the password \
                 percent-encoded",
            )
        })?;
    // sqlx would log the value of a parameter that it does not know.
    let known = |key: &str| DATABASE_URL_PARAMS.contains(&key) || key.starts_with("options[");
    if url.query_pairs().all(|(key, _)| known(&key)) {
        Ok(())
    } else {
        Err(invalid("has a parameter that is not supported"))
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn parse_positive(var: &'static str, raw: &str) -> Result<u64, ConfigError> {
    match raw.parse::<u64>() {
        Ok(0) => Err(ConfigError::InvalidVar {
            var,
            reason: "must be a positive integer, got 0".into(),
        }),
        Ok(n) => Ok(n),
        Err(_) => Err(ConfigError::InvalidVar {
            var,
            reason: format!("must be a positive integer, got {raw:?}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn base() -> Vec<(String, String)> {
        vars(&[
            (VAR_CONFIG, "/etc/session-store.toml"),
            (VAR_PUBLIC_URL, "https://store.example.com/"),
            (VAR_JWT_SECRET, &secret(32)),
        ])
    }

    fn secret(bytes: usize) -> String {
        STANDARD.encode(vec![7u8; bytes])
    }

    /// The variable named by the error for `extra`.
    fn invalid(extra: &[(&str, &str)]) -> &'static str {
        match SessionStoreConfig::from_vars(with(extra)).unwrap_err() {
            ConfigError::InvalidVar { var, .. } | ConfigError::MissingVar(var) => var,
            err => panic!("{err}"),
        }
    }

    fn with(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut v = base();
        v.retain(|(name, _)| extra.iter().all(|(other, _)| other != name));
        v.extend(vars(extra));
        v
    }

    #[test]
    fn defaults_apply() {
        let cfg = SessionStoreConfig::from_vars(base()).unwrap();
        assert_eq!(cfg.listen_addr, "0.0.0.0:8090".parse().unwrap());
        assert_eq!(cfg.config_path, PathBuf::from("/etc/session-store.toml"));
        assert_eq!(cfg.max_bytes, 536_870_912);
        assert_eq!(cfg.max_sessions, None);
        assert!(cfg.mcp_legacy_sessions);
        assert_eq!(cfg.mcp_max_legacy_sessions, 20);
    }

    #[test]
    fn mcp_legacy_sessions_is_a_boolean() {
        for (raw, want) in [
            ("false", false),
            ("FALSE", false),
            ("true", true),
            ("", true),
        ] {
            let cfg = SessionStoreConfig::from_vars(with(&[(VAR_MCP_LEGACY_SESSIONS, raw)]));
            assert_eq!(cfg.unwrap().mcp_legacy_sessions, want, "{raw:?}");
        }
        for bad in ["1", "yes", "off"] {
            assert_eq!(
                invalid(&[(VAR_MCP_LEGACY_SESSIONS, bad)]),
                VAR_MCP_LEGACY_SESSIONS
            );
        }
    }

    #[test]
    fn mcp_max_legacy_sessions_is_at_least_one() {
        let cfg = SessionStoreConfig::from_vars(with(&[(VAR_MCP_MAX_LEGACY_SESSIONS, "1")]));
        assert_eq!(cfg.unwrap().mcp_max_legacy_sessions, 1);
        for bad in ["0", "-1", "many", "99999999999999999999999"] {
            assert_eq!(
                invalid(&[(VAR_MCP_MAX_LEGACY_SESSIONS, bad)]),
                VAR_MCP_MAX_LEGACY_SESSIONS,
                "{bad}"
            );
        }
    }

    #[test]
    fn explicit_values_are_used() {
        let cfg = SessionStoreConfig::from_vars(with(&[
            (VAR_LISTEN_ADDR, "127.0.0.1:9000"),
            (VAR_MAX_BYTES, "1024"),
            (VAR_MAX_SESSIONS, "50"),
        ]))
        .unwrap();
        assert_eq!(cfg.listen_addr, "127.0.0.1:9000".parse().unwrap());
        assert_eq!(cfg.max_bytes, 1024);
        assert_eq!(cfg.max_sessions, Some(50));
    }

    #[test]
    fn embedder_var_set_is_fatal() {
        let err = SessionStoreConfig::from_vars(with(&[("SESSION_STORE_EMBEDDER_MODEL", "x")]))
            .unwrap_err();
        assert_eq!(
            err,
            ConfigError::EmbedderUnsupported {
                var: "SESSION_STORE_EMBEDDER_MODEL".into()
            }
        );
        assert_eq!(err.code(), "embedder_unsupported");
    }

    #[test]
    fn embedder_var_empty_boots() {
        let cfg = SessionStoreConfig::from_vars(with(&[
            ("SESSION_STORE_EMBEDDER_MODEL", ""),
            ("SESSION_STORE_EMBEDDER_URL", "   "),
        ]));
        assert!(cfg.is_ok());
    }

    #[test]
    fn config_var_missing_or_empty_is_fatal() {
        let err = SessionStoreConfig::from_vars(Vec::new()).unwrap_err();
        assert_eq!(err, ConfigError::MissingVar(VAR_CONFIG));
        assert!(err.to_string().contains(VAR_CONFIG));

        let err = SessionStoreConfig::from_vars(vars(&[(VAR_CONFIG, "")])).unwrap_err();
        assert_eq!(err, ConfigError::MissingVar(VAR_CONFIG));
    }

    #[test]
    fn max_bytes_empty_uses_default() {
        let cfg = SessionStoreConfig::from_vars(with(&[(VAR_MAX_BYTES, "")])).unwrap();
        assert_eq!(cfg.max_bytes, DEFAULT_MAX_BYTES);
    }

    #[test]
    fn max_bytes_non_numeric_is_fatal() {
        let err = SessionStoreConfig::from_vars(with(&[(VAR_MAX_BYTES, "abc")])).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidVar {
                var: VAR_MAX_BYTES,
                ..
            }
        ));
    }

    #[test]
    fn max_bytes_zero_or_negative_is_fatal() {
        for raw in ["0", "-5"] {
            let err = SessionStoreConfig::from_vars(with(&[(VAR_MAX_BYTES, raw)])).unwrap_err();
            assert!(matches!(
                err,
                ConfigError::InvalidVar {
                    var: VAR_MAX_BYTES,
                    ..
                }
            ));
        }
    }

    #[test]
    fn database_url_is_optional_and_never_shown() {
        assert!(
            SessionStoreConfig::from_vars(base())
                .unwrap()
                .database_url
                .is_none()
        );
        let good = "postgres://u:hunter2@db:5432/store";
        let cfg = SessionStoreConfig::from_vars(with(&[(VAR_DATABASE_URL, good)])).unwrap();
        assert!(!format!("{cfg:?}").contains("hunter2"));
        assert_eq!(cfg.database_url.unwrap().expose_secret(), good);
        let params = format!("{good}?sslmode=require&options[search_path]=s");
        SessionStoreConfig::from_vars(with(&[(VAR_DATABASE_URL, &params)])).unwrap();

        let file = tempfile::NamedTempFile::new().unwrap();
        let from_file = [(VAR_DATABASE_URL_FILE, file.path().to_str().unwrap())];
        std::fs::write(&file, format!("{good}\n")).unwrap();
        let cfg = SessionStoreConfig::from_vars(with(&from_file)).unwrap();
        assert_eq!(cfg.database_url.unwrap().expose_secret(), good);
        std::fs::write(&file, "hunter2").unwrap();
        assert_eq!(invalid(&from_file), VAR_DATABASE_URL);
        for bad in [
            "mysql://u:hunter2@db/store",
            "hunter2",
            "postgres://u:hunter2/@db:x",
            "postgres://db/store?user=u&pasword=hunter2",
        ] {
            let vars = with(&[(VAR_DATABASE_URL, bad)]);
            let err = SessionStoreConfig::from_vars(vars).unwrap_err();
            assert!(!err.to_string().contains("hunter2"), "{err}");
            assert_eq!(invalid(&[(VAR_DATABASE_URL, bad)]), VAR_DATABASE_URL);
        }
    }

    #[test]
    fn max_sessions_invalid_is_fatal() {
        for raw in ["0", "many"] {
            let err = SessionStoreConfig::from_vars(with(&[(VAR_MAX_SESSIONS, raw)])).unwrap_err();
            assert!(matches!(
                err,
                ConfigError::InvalidVar {
                    var: VAR_MAX_SESSIONS,
                    ..
                }
            ));
        }
    }

    #[test]
    fn invalid_listen_addr_is_fatal() {
        let err = SessionStoreConfig::from_vars(with(&[(VAR_LISTEN_ADDR, "nope")])).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidVar {
                var: VAR_LISTEN_ADDR,
                ..
            }
        ));
    }

    #[test]
    fn unrelated_vars_are_ignored() {
        let cfg = SessionStoreConfig::from_vars(with(&[("EMBEDDER_MODEL", "x"), ("PATH", "/bin")]));
        assert!(cfg.is_ok());
    }

    #[test]
    fn auth_defaults_apply() {
        let auth = SessionStoreConfig::from_vars(base()).unwrap().auth;
        assert_eq!(auth.public_base(), "https://store.example.com");
        assert_eq!(auth.jwt_secret.expose_secret(), [7; 32]);
        assert_eq!(auth.access_token_ttl_secs, 120);
        assert_eq!(auth.refresh_token_ttl_days, 365);
        assert_eq!(auth.refresh_token_overlap_secs, 60);
        assert_eq!(auth.agent_token_ttl_secs, 900);
        assert!(auth.github.is_none() && auth.google.is_none() && auth.web_ui_origin.is_none());
    }

    #[test]
    fn public_url_and_jwt_secret_are_required() {
        for var in [VAR_PUBLIC_URL, VAR_JWT_SECRET] {
            assert_eq!(invalid(&[(var, "")]), var);
        }
    }

    #[test]
    fn public_url_is_https_or_loopback() {
        for good in [
            "https://x.example",
            "http://localhost:8090",
            "http://127.0.0.1:1",
            "http://[::1]:1",
        ] {
            let cfg = SessionStoreConfig::from_vars(with(&[(VAR_PUBLIC_URL, good)])).unwrap();
            assert_eq!(cfg.auth.public_base(), good);
        }
        for bad in [
            "store.example.com",
            "http://store.example.com",
            "ftp://localhost",
            "https://u:p@x.example",
            "https://x.example?a=1",
            "https://x.example#a",
        ] {
            assert_eq!(invalid(&[(VAR_PUBLIC_URL, bad)]), VAR_PUBLIC_URL, "{bad}");
        }
    }

    #[test]
    fn jwt_secret_needs_32_bytes_and_is_never_shown() {
        for bad in [secret(31), "not base64 at all!".into()] {
            let err = SessionStoreConfig::from_vars(with(&[(VAR_JWT_SECRET, &bad)])).unwrap_err();
            assert!(!err.to_string().contains(&bad));
            assert_eq!(invalid(&[(VAR_JWT_SECRET, &bad)]), VAR_JWT_SECRET);
        }
        let cfg = SessionStoreConfig::from_vars(with(&[
            (VAR_GITHUB_CLIENT_ID, "id"),
            (VAR_GITHUB_CLIENT_SECRET, "hunter2"),
        ]))
        .unwrap();
        let debug = format!("{cfg:?}");
        assert!(
            !debug.contains("hunter2") && !debug.contains("7, 7"),
            "{debug}"
        );
    }

    #[test]
    fn secrets_can_come_from_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let file = path.to_str().unwrap();
        std::fs::write(&path, format!("{}\n", secret(40))).unwrap();

        let from_file = [(VAR_JWT_SECRET, ""), (VAR_JWT_SECRET_FILE, file)];
        let cfg = SessionStoreConfig::from_vars(with(&from_file)).unwrap();
        assert_eq!(cfg.auth.jwt_secret.expose_secret().len(), 40);

        // Both at once, an empty file, and no file.
        let both = [
            (VAR_JWT_SECRET, secret(40)),
            (VAR_JWT_SECRET_FILE, file.into()),
        ];
        assert_eq!(
            invalid(&both.each_ref().map(|(k, v)| (*k, v.as_str()))),
            VAR_JWT_SECRET_FILE
        );
        std::fs::write(&path, " \n").unwrap();
        assert_eq!(invalid(&from_file), VAR_JWT_SECRET_FILE);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(invalid(&from_file), VAR_JWT_SECRET_FILE);
    }

    #[test]
    fn ttls_are_bounded() {
        for (var, low, high) in [
            (VAR_ACCESS_TTL, 30, 3600),
            (VAR_REFRESH_TTL, 1, 365),
            (VAR_REFRESH_OVERLAP, 0, 300),
            (VAR_AGENT_TTL, 60, 900),
        ] {
            for good in [low, high] {
                assert!(
                    SessionStoreConfig::from_vars(with(&[(var, &good.to_string())])).is_ok(),
                    "{var}={good}"
                );
            }
            for bad in [(low - 1).to_string(), (high + 1).to_string(), "x".into()] {
                assert_eq!(invalid(&[(var, &bad)]), var, "{bad}");
            }
        }
    }

    #[test]
    fn provider_id_and_secret_come_together() {
        for (id, secret) in [
            (VAR_GITHUB_CLIENT_ID, VAR_GITHUB_CLIENT_SECRET),
            (VAR_GOOGLE_CLIENT_ID, VAR_GOOGLE_CLIENT_SECRET),
        ] {
            assert_eq!(invalid(&[(id, "x")]), id);
            assert_eq!(invalid(&[(secret, "x")]), secret);
            assert!(SessionStoreConfig::from_vars(with(&[(id, "x"), (secret, "y")])).is_ok());
        }
    }

    #[test]
    fn web_ui_origin_has_no_path() {
        assert_eq!(
            invalid(&[(VAR_WEB_UI_ORIGIN, "https://ui.example/app")]),
            VAR_WEB_UI_ORIGIN
        );
        assert!(
            SessionStoreConfig::from_vars(with(&[(VAR_WEB_UI_ORIGIN, "https://ui.example")]))
                .is_ok()
        );
    }
}
