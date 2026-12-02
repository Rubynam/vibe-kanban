//! Process configuration read once at startup from `SESSION_STORE_*` env vars.
//!
//! An empty (or whitespace-only) value counts as unset.

use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf};

use thiserror::Error;

pub const ENV_PREFIX: &str = "SESSION_STORE_";
pub const EMBEDDER_PREFIX: &str = "SESSION_STORE_EMBEDDER_";

pub const VAR_LISTEN_ADDR: &str = "SESSION_STORE_LISTEN_ADDR";
pub const VAR_CONFIG: &str = "SESSION_STORE_CONFIG";
pub const VAR_MAX_BYTES: &str = "SESSION_STORE_MAX_BYTES";
pub const VAR_MAX_SESSIONS: &str = "SESSION_STORE_MAX_SESSIONS";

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStoreConfig {
    pub listen_addr: SocketAddr,
    /// Path of the static TOML file holding orgs, members and token hashes.
    pub config_path: PathBuf,
    pub max_bytes: u64,
    pub max_sessions: Option<u64>,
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
        let vars: BTreeMap<String, String> = vars
            .into_iter()
            .filter(|(k, v)| k.starts_with(ENV_PREFIX) && !v.trim().is_empty())
            .collect();

        // AD-14 (simplified): any non-empty embedder var is fatal, no fallback.
        if let Some(var) = vars.keys().find(|k| k.starts_with(EMBEDDER_PREFIX)) {
            return Err(ConfigError::EmbedderUnsupported { var: var.clone() });
        }

        let get = |name: &str| vars.get(name).map(|v| v.trim());

        let listen_addr = get(VAR_LISTEN_ADDR)
            .unwrap_or(DEFAULT_LISTEN_ADDR)
            .parse::<SocketAddr>()
            .map_err(|e| ConfigError::InvalidVar {
                var: VAR_LISTEN_ADDR,
                reason: e.to_string(),
            })?;

        let config_path = get(VAR_CONFIG)
            .map(PathBuf::from)
            .ok_or(ConfigError::MissingVar(VAR_CONFIG))?;

        let max_bytes = match get(VAR_MAX_BYTES) {
            None => DEFAULT_MAX_BYTES,
            Some(raw) => parse_positive(VAR_MAX_BYTES, raw)?,
        };

        let max_sessions = get(VAR_MAX_SESSIONS)
            .map(|raw| parse_positive(VAR_MAX_SESSIONS, raw))
            .transpose()?;

        Ok(Self {
            listen_addr,
            config_path,
            max_bytes,
            max_sessions,
        })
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
        vars(&[(VAR_CONFIG, "/etc/session-store.toml")])
    }

    fn with(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut v = base();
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
}
