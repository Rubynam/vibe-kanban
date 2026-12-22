//! Process configuration read once at startup from `SESSION_STORE_*` env vars.
//!
//! An empty (or whitespace-only) value counts as unset.

use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    ops::RangeInclusive,
    path::PathBuf,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use secrecy::{ExposeSecret, SecretSlice, SecretString};
use thiserror::Error;
use url::{Host, Url};

use crate::{
    auth::jwt::MAX_AGENT_TTL_SECS,
    domain::EmbedderType,
    mcp::DEFAULT_MAX_LEGACY_SESSIONS,
    services::{
        search::{DEFAULT_RRF_K, GraphSettings},
        semantic::SemanticSettings,
    },
};

pub const ENV_PREFIX: &str = "SESSION_STORE_";
pub const EMBEDDER_PREFIX: &str = "SESSION_STORE_EMBEDDER_";

pub const VAR_LISTEN_ADDR: &str = "SESSION_STORE_LISTEN_ADDR";
pub const VAR_CONFIG: &str = "SESSION_STORE_CONFIG";
pub const VAR_DATABASE_URL: &str = "SESSION_STORE_DATABASE_URL";
pub const VAR_DATABASE_URL_FILE: &str = "SESSION_STORE_DATABASE_URL_FILE";
pub const VAR_QDRANT_URL: &str = "SESSION_STORE_QDRANT_URL";
pub const VAR_QDRANT_HEALTH_INTERVAL: &str = "SESSION_STORE_QDRANT_HEALTH_INTERVAL_MS";
pub const VAR_EMBEDDER_BASE_URL: &str = "SESSION_STORE_EMBEDDER_BASE_URL";
pub const VAR_EMBEDDER_DEPLOYMENT: &str = "SESSION_STORE_EMBEDDER_DEPLOYMENT";
pub const VAR_EMBEDDER_MODEL: &str = "SESSION_STORE_EMBEDDER_MODEL";
pub const VAR_EMBEDDER_ALLOW_CLOUD: &str = "SESSION_STORE_EMBEDDER_ALLOW_CLOUD";
/// Sent as a bearer token, only over https (AD-14, AD-19).
pub const VAR_EMBEDDER_API_KEY: &str = "SESSION_STORE_EMBEDDER_API_KEY";
pub const VAR_RRF_K: &str = "SESSION_STORE_SEARCH_RRF_K";
pub const VAR_SEMANTIC_WEIGHT: &str = "SESSION_STORE_SEMANTIC_WEIGHT";
pub const VAR_SEMANTIC_MIN_SCORE: &str = "SESSION_STORE_SEMANTIC_MIN_SCORE";
pub const VAR_SEMANTIC_MAX_SESSIONS: &str = "SESSION_STORE_SEMANTIC_MAX_SESSIONS";
pub const VAR_SEMANTIC_DEADLINE: &str = "SESSION_STORE_SEMANTIC_DEADLINE_MS";
pub const VAR_GRAPH_SEMANTIC_SEEDS: &str = "SESSION_STORE_GRAPH_SEMANTIC_SEEDS";
pub const VAR_GRAPH_MAX_SHARE: &str = "SESSION_STORE_GRAPH_MAX_SHARE";
pub const VAR_GRAPH_MAX_CHUNKS_CEIL: &str = "SESSION_STORE_GRAPH_MAX_CHUNKS_CEIL";
pub const VAR_GRAPH_CACHE_TTL: &str = "SESSION_STORE_GRAPH_CACHE_TTL_SECS";
pub const VAR_GRAPH_CACHE_ENTRIES: &str = "SESSION_STORE_GRAPH_CACHE_ENTRIES";
pub const VAR_CLARIFY_FLOOR: &str = "SESSION_STORE_CLARIFY_FLOOR";
pub const VAR_CLARIFY_MAX_CANDIDATES: &str = "SESSION_STORE_CLARIFY_MAX_CANDIDATES";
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
    #[error("embedder_unsupported: {var}: {reason}")]
    EmbedderUnsupported { var: String, reason: String },
    /// AD-14: a vendor would receive the session text of every org.
    #[error(
        "cloud_not_allowed: {model} is a cloud model, whose vendor receives the session text \
         of every org; set {VAR_EMBEDDER_ALLOW_CLOUD}=true to use it"
    )]
    CloudNotAllowed { model: &'static str },
}

impl ConfigError {
    /// Stable snake_case code used in the startup log line.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmbedderUnsupported { .. } => "embedder_unsupported",
            Self::CloudNotAllowed { .. } => "cloud_not_allowed",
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
    /// An extra origin a login may return to.
    pub web_ui_origin: Option<Url>,
}

impl AuthConfig {
    /// The public URL without a trailing slash.
    pub fn public_base(&self) -> String {
        self.public_url.as_str().trim_end_matches('/').to_owned()
    }
}

/// Where the vector index and the embedder that fills it are, and how search
/// uses them. `Debug` redacts the API key.
#[derive(Debug, Clone)]
pub struct IndexConfig {
    /// Qdrant's gRPC address (port 6334).
    pub qdrant_url: Url,
    pub qdrant_health_interval: Duration,
    pub embedder: EmbedderType,
    /// `/embeddings` is below it. https whenever there is an API key.
    pub embedder_base_url: Url,
    /// For a vendor API. Lives only in env, never in a store (AD-19).
    pub embedder_api_key: Option<SecretString>,
    pub semantic: SemanticSettings,
}

#[derive(Debug, Clone)]
pub struct SessionStoreConfig {
    pub listen_addr: SocketAddr,
    /// Path of the static TOML file holding orgs, members and token hashes.
    pub config_path: PathBuf,
    /// The Postgres database to keep sessions in. Without one they are in
    /// memory, and a restart loses them.
    pub database_url: Option<SecretString>,
    /// Only with a database. Without it, search is by keyword only.
    pub index: Option<IndexConfig>,
    /// The `k` that search fuses its ranked lists with.
    pub rrf_k: u16,
    /// With or without an index.
    pub graph: GraphSettings,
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
        let index = IndexConfig::from_vars(&vars, database_url.is_some())?;

        let rrf_k = vars.integer(VAR_RRF_K, DEFAULT_RRF_K.into(), 1..=1000)? as u16;
        let graph = graph_settings(&vars)?;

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
            index,
            rrf_k,
            graph,
            max_bytes,
            max_sessions,
            mcp_legacy_sessions,
            mcp_max_legacy_sessions,
            auth: AuthConfig::from_vars(&vars)?,
        })
    }
}

impl IndexConfig {
    fn from_vars(vars: &Vars, has_database: bool) -> Result<Option<Self>, ConfigError> {
        let embedder = embedder_type(vars)?;
        let interval = vars.integer(VAR_QDRANT_HEALTH_INTERVAL, 500, 50..=60_000)?;
        let semantic = semantic_settings(vars)?;
        let qdrant_url = vars
            .get(VAR_QDRANT_URL)
            .map(|raw| http_url(VAR_QDRANT_URL, raw))
            .transpose()?;
        if qdrant_url.as_ref().is_some_and(|url| url.path() != "/") {
            return Err(ConfigError::InvalidVar {
                var: VAR_QDRANT_URL,
                reason: "must not have a path".into(),
            });
        }
        let embedder_base_url = vars
            .get(VAR_EMBEDDER_BASE_URL)
            .map(|raw| embedder_url(VAR_EMBEDDER_BASE_URL, raw))
            .transpose()?;
        let (qdrant_url, embedder_base_url) = match (qdrant_url, embedder_base_url) {
            (Some(qdrant), Some(embedder)) => (qdrant, embedder),
            (Some(_), None) => return Err(ConfigError::MissingVar(VAR_EMBEDDER_BASE_URL)),
            (None, Some(_)) => return Err(ConfigError::MissingVar(VAR_QDRANT_URL)),
            (None, None) => {
                return match [
                    VAR_EMBEDDER_DEPLOYMENT,
                    VAR_EMBEDDER_MODEL,
                    VAR_EMBEDDER_ALLOW_CLOUD,
                    VAR_EMBEDDER_API_KEY,
                ]
                .iter()
                .any(|var| vars.get(var).is_some())
                {
                    true => Err(ConfigError::MissingVar(VAR_EMBEDDER_BASE_URL)),
                    false => Ok(None),
                };
            }
        };
        let embedder_api_key = embedder_api_key(vars, &embedder_base_url)?;
        if !has_database {
            return Err(ConfigError::MissingVar(VAR_DATABASE_URL));
        }
        Ok(Some(Self {
            qdrant_url,
            qdrant_health_interval: Duration::from_millis(interval as u64),
            embedder,
            embedder_base_url,
            embedder_api_key,
            semantic,
        }))
    }
}

fn graph_settings(vars: &Vars) -> Result<GraphSettings, ConfigError> {
    let default = GraphSettings::default();
    Ok(GraphSettings {
        semantic_seeds: vars.integer(
            VAR_GRAPH_SEMANTIC_SEEDS,
            default.semantic_seeds as i64,
            0..=10,
        )? as usize,
        max_share: vars.decimal(VAR_GRAPH_MAX_SHARE, default.max_share, 0.0..=0.1)?,
        max_chunks_ceil: vars.integer(
            VAR_GRAPH_MAX_CHUNKS_CEIL,
            default.max_chunks_ceil as i64,
            200..=20_000,
        )? as usize,
        cache_ttl: Duration::from_secs(vars.integer(
            VAR_GRAPH_CACHE_TTL,
            default.cache_ttl.as_secs() as i64,
            0..=3600,
        )? as u64),
        cache_entries: vars.integer(
            VAR_GRAPH_CACHE_ENTRIES,
            default.cache_entries as i64,
            0..=1_000_000,
        )? as usize,
    })
}

fn semantic_settings(vars: &Vars) -> Result<SemanticSettings, ConfigError> {
    let default = SemanticSettings::default();
    let max_sessions = default.max_sessions as i64;
    let deadline = default.deadline.as_millis() as i64;
    let candidates = default.clarify_candidates as i64;
    let min_score = vars.decimal(VAR_SEMANTIC_MIN_SCORE, default.min_score, 0.0..=1.0)?;
    // A low threshold leaves no room below it: no near misses then, unless set.
    let floor = default.clarify_floor.min(min_score);
    let clarify_floor = vars.decimal(VAR_CLARIFY_FLOOR, floor, 0.0..=1.0)?;
    if vars.get(VAR_CLARIFY_FLOOR).is_some() && clarify_floor >= min_score {
        return Err(ConfigError::InvalidVar {
            var: VAR_CLARIFY_FLOOR,
            reason: format!(
                "must be below {VAR_SEMANTIC_MIN_SCORE} ({min_score}), got {clarify_floor}"
            ),
        });
    }
    Ok(SemanticSettings {
        weight: vars.decimal(VAR_SEMANTIC_WEIGHT, default.weight, 0.01..=10.0)?,
        min_score,
        clarify_floor,
        clarify_candidates: vars.integer(VAR_CLARIFY_MAX_CANDIDATES, candidates, 0..=5)? as usize,
        max_sessions: vars.integer(VAR_SEMANTIC_MAX_SESSIONS, max_sessions, 1..=100)? as usize,
        deadline: Duration::from_millis(vars.integer(
            VAR_SEMANTIC_DEADLINE,
            deadline,
            10..=30_000,
        )? as u64),
    })
}

/// AD-14: anything this build does not support is fatal, with no fallback.
fn embedder_type(vars: &Vars) -> Result<EmbedderType, ConfigError> {
    const KNOWN: [&str; 5] = [
        VAR_EMBEDDER_BASE_URL,
        VAR_EMBEDDER_DEPLOYMENT,
        VAR_EMBEDDER_MODEL,
        VAR_EMBEDDER_ALLOW_CLOUD,
        VAR_EMBEDDER_API_KEY,
    ];
    let mut names = vars.0.keys();
    if let Some(var) =
        names.find(|name| name.starts_with(EMBEDDER_PREFIX) && !KNOWN.contains(&name.as_str()))
    {
        return Err(ConfigError::EmbedderUnsupported {
            var: var.clone(),
            reason: "this build does not support it".into(),
        });
    }
    let allow_cloud = vars.boolean(VAR_EMBEDDER_ALLOW_CLOUD, false)?;
    let deployment = vars.get(VAR_EMBEDDER_DEPLOYMENT);
    let model = vars.get(VAR_EMBEDDER_MODEL);
    let embedder = EmbedderType::parse(
        deployment.unwrap_or(EmbedderType::DEFAULT_DEPLOYMENT),
        model.unwrap_or(EmbedderType::DEFAULT_MODEL),
    )
    .map_err(|err| ConfigError::EmbedderUnsupported {
        var: match deployment {
            Some(name) if name != EmbedderType::DEFAULT_DEPLOYMENT => VAR_EMBEDDER_DEPLOYMENT,
            _ => VAR_EMBEDDER_MODEL,
        }
        .into(),
        reason: format!("this build does not support {err}"),
    })?;
    if embedder.is_cloud() && !allow_cloud {
        return Err(ConfigError::CloudNotAllowed {
            model: embedder.spec().model_id,
        });
    }
    Ok(embedder)
}

/// The embedder's API key, if set. It travels only over https, whatever the
/// host (AD-14), and must fit in a header. No reason quotes it.
fn embedder_api_key(vars: &Vars, base_url: &Url) -> Result<Option<SecretString>, ConfigError> {
    let Some(key) = vars.get(VAR_EMBEDDER_API_KEY) else {
        return Ok(None);
    };
    let invalid = |reason: &str| ConfigError::InvalidVar {
        var: VAR_EMBEDDER_API_KEY,
        reason: reason.into(),
    };
    if !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid("must be printable ASCII with no spaces"));
    }
    if base_url.scheme() != "https" {
        return Err(invalid(
            "is sent only over https; SESSION_STORE_EMBEDDER_BASE_URL must be an https:// URL",
        ));
    }
    Ok(Some(key.into()))
}

/// The address of a service on a private network. Its reason never quotes the
/// value.
fn http_url(var: &'static str, raw: &str) -> Result<Url, ConfigError> {
    Url::parse(raw)
        .ok()
        .filter(|url| url.scheme() == "http" && url.has_host())
        .filter(|url| url.query().is_none() && url.fragment().is_none())
        .filter(|url| url.username().is_empty() && url.password().is_none())
        .ok_or_else(|| ConfigError::InvalidVar {
            var,
            reason: "must be an http:// URL without credentials, query or fragment".into(),
        })
}

/// The embedder's base URL (AD-14). It may be on any host, but session text
/// travels over plain http only to this host or a private network; every other
/// host needs https. "Private" is read from an IP literal only, never from DNS,
/// so a name like `gpu.lan` needs https. Its reason never quotes the value.
fn embedder_url(var: &'static str, raw: &str) -> Result<Url, ConfigError> {
    let url = Url::parse(raw)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .filter(|url| url.query().is_none() && url.fragment().is_none())
        .filter(|url| url.username().is_empty() && url.password().is_none())
        .ok_or_else(|| ConfigError::InvalidVar {
            var,
            reason: "must be an http:// or https:// URL without credentials, query or fragment"
                .into(),
        })?;
    if url.scheme() == "http" && !may_use_plain_http(&url) {
        return Err(ConfigError::InvalidVar {
            var,
            reason: "must use https:// unless the host is loopback, localhost, \
                     host.docker.internal or a private IP address"
                .into(),
        });
    }
    Ok(url)
}

/// This host, a container's view of it, or an IP literal on a private network.
fn may_use_plain_http(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost" || name == "host.docker.internal",
        Some(Host::Ipv4(ip)) => is_private_ip(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => is_private_ip(IpAddr::V6(ip)),
        None => false,
    }
}

/// Loopback, RFC 1918 or IPv6 unique-local. Link-local (169.254/16, fe80::/10)
/// is not private here: it holds cloud metadata services and is never where a
/// configured service lives. An IPv4-mapped IPv6 address counts as its IPv4.
fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(v4) => is_private_ip(IpAddr::V4(v4)),
            None => ip.is_loopback() || is_unique_local(ip),
        },
    }
}

/// fc00::/7.
fn is_unique_local(ip: Ipv6Addr) -> bool {
    ip.segments()[0] & 0xfe00 == 0xfc00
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

    fn decimal(
        &self,
        var: &'static str,
        default: f64,
        range: RangeInclusive<f64>,
    ) -> Result<f64, ConfigError> {
        let Some(raw) = self.get(var) else {
            return Ok(default);
        };
        raw.parse()
            .ok()
            .filter(|n| range.contains(n))
            .ok_or_else(|| ConfigError::InvalidVar {
                var,
                reason: format!(
                    "must be a number from {} to {}, got {raw:?}",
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
    use crate::domain::CloudModel;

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
        assert!(err.to_string().contains("SESSION_STORE_EMBEDDER_MODEL"));
        assert_eq!(err.code(), "embedder_unsupported");
    }

    const INDEX: [(&str, &str); 3] = [
        (VAR_DATABASE_URL, "postgres://u:p@db/store"),
        (VAR_QDRANT_URL, "http://qdrant:6334"),
        (VAR_EMBEDDER_BASE_URL, "http://host.docker.internal:8088/v1"),
    ];

    /// [`INDEX`] with `extra` on top.
    fn index_with(extra: &[(&str, &str)]) -> Result<SessionStoreConfig, ConfigError> {
        let mut pairs = INDEX.to_vec();
        pairs.retain(|(name, _)| extra.iter().all(|(other, _)| other != name));
        pairs.extend(extra);
        SessionStoreConfig::from_vars(with(&pairs))
    }

    #[test]
    fn index_settings_apply() {
        assert!(
            SessionStoreConfig::from_vars(base())
                .unwrap()
                .index
                .is_none()
        );
        let index = index_with(&[]).unwrap().index.unwrap();
        assert_eq!(index.qdrant_url.as_str(), "http://qdrant:6334/");
        assert_eq!(index.qdrant_health_interval, Duration::from_millis(500));
        assert_eq!(index.embedder, EmbedderType::default());
        let index = index_with(&[
            (VAR_QDRANT_HEALTH_INTERVAL, "2000"),
            (VAR_EMBEDDER_DEPLOYMENT, "on_premise"),
            (VAR_EMBEDDER_MODEL, "qwen3-embedding-0.6b"),
        ]);
        let index = index.unwrap().index.unwrap();
        assert_eq!(index.qdrant_health_interval, Duration::from_secs(2));
        for bad in ["0", "49", "60001", "0.5s"] {
            let err = index_with(&[(VAR_QDRANT_HEALTH_INTERVAL, bad)]).unwrap_err();
            assert!(err.to_string().contains(VAR_QDRANT_HEALTH_INTERVAL));
        }
    }

    #[test]
    fn graph_settings_apply_without_an_index_and_are_bounded() {
        let graph =
            |extra: &[(&str, &str)]| SessionStoreConfig::from_vars(with(extra)).unwrap().graph;
        assert_eq!(graph(&[]), GraphSettings::default());
        let other = graph(&[
            (VAR_GRAPH_SEMANTIC_SEEDS, "0"),
            (VAR_GRAPH_MAX_SHARE, "0.1"),
            (VAR_GRAPH_MAX_CHUNKS_CEIL, "200"),
            (VAR_GRAPH_CACHE_TTL, "0"),
            (VAR_GRAPH_CACHE_ENTRIES, "1000000"),
        ]);
        let want = GraphSettings {
            semantic_seeds: 0,
            max_share: 0.1,
            max_chunks_ceil: 200,
            cache_ttl: Duration::ZERO,
            cache_entries: 1_000_000,
        };
        assert_eq!(other, want);
        for (var, bad) in [
            (VAR_GRAPH_SEMANTIC_SEEDS, ["-1", "11", "1.5", "x"]),
            (VAR_GRAPH_MAX_SHARE, ["-0.1", "0.11", "x", "NaN"]),
            (VAR_GRAPH_MAX_CHUNKS_CEIL, ["199", "20001", "1.5", "x"]),
            (VAR_GRAPH_CACHE_TTL, ["-1", "3601", "1s", "x"]),
            (VAR_GRAPH_CACHE_ENTRIES, ["-1", "1000001", "1.5", "x"]),
        ] {
            for bad in bad {
                assert_eq!(invalid(&[(var, bad)]), var, "{var}={bad}");
            }
        }
    }

    #[test]
    fn rrf_k_applies_without_an_index_and_is_bounded() {
        let k = |extra: &[(&str, &str)]| SessionStoreConfig::from_vars(with(extra)).unwrap().rrf_k;
        assert_eq!(k(&[]), 60);
        assert_eq!(k(&[(VAR_RRF_K, "1")]), 1);
        assert_eq!(k(&[(VAR_RRF_K, "1000")]), 1000);
        for bad in ["0", "-1", "1001", "1.5", "x"] {
            assert_eq!(invalid(&[(VAR_RRF_K, bad)]), VAR_RRF_K, "{bad}");
        }
    }

    #[test]
    fn semantic_settings_apply_and_are_bounded() {
        let settings = |extra: &[(&str, &str)]| index_with(extra).unwrap().index.unwrap().semantic;
        let default = SemanticSettings {
            weight: 1.0,
            min_score: 0.5,
            max_sessions: 10,
            deadline: Duration::from_millis(500),
            clarify_floor: 0.35,
            clarify_candidates: 3,
        };
        assert_eq!(settings(&[]), default);
        // A threshold at or below the default floor lowers the floor with it.
        let low = settings(&[(VAR_SEMANTIC_MIN_SCORE, "0.2")]);
        assert_eq!((low.min_score, low.clarify_floor), (0.2, 0.2));
        let other = settings(&[
            (VAR_SEMANTIC_WEIGHT, "0.99"),
            (VAR_SEMANTIC_MIN_SCORE, "0.4"),
            (VAR_SEMANTIC_MAX_SESSIONS, "20"),
            (VAR_SEMANTIC_DEADLINE, "1000"),
            (VAR_CLARIFY_FLOOR, "0.3"),
            (VAR_CLARIFY_MAX_CANDIDATES, "0"),
        ]);
        let want = SemanticSettings {
            weight: 0.99,
            min_score: 0.4,
            max_sessions: 20,
            deadline: Duration::from_secs(1),
            clarify_floor: 0.3,
            clarify_candidates: 0,
        };
        assert_eq!(other, want);
        for (var, bad) in [
            (VAR_SEMANTIC_WEIGHT, ["0", "-1", "11", "NaN"]),
            (VAR_SEMANTIC_MIN_SCORE, ["-0.1", "1.1", "0,5", "inf"]),
            (VAR_SEMANTIC_MAX_SESSIONS, ["0", "101", "1.5", "x"]),
            (VAR_SEMANTIC_DEADLINE, ["9", "30001", "1s", "-1"]),
            (VAR_CLARIFY_FLOOR, ["-0.1", "0.5", "x", "NaN"]),
            (VAR_CLARIFY_MAX_CANDIDATES, ["-1", "6", "1.5", "x"]),
        ] {
            for bad in bad {
                let err = index_with(&[(var, bad)]).unwrap_err();
                assert_eq!(err.code(), "invalid_config", "{var}={bad}");
                assert!(err.to_string().contains(var), "{err}");
            }
        }
    }

    #[test]
    fn index_settings_go_together() {
        for var in INDEX.map(|(var, _)| var) {
            let err = index_with(&[(var, "")]).unwrap_err();
            assert_eq!(err, ConfigError::MissingVar(var));
        }
        assert_eq!(
            invalid(&[(VAR_EMBEDDER_MODEL, EmbedderType::DEFAULT_MODEL)]),
            VAR_EMBEDDER_BASE_URL
        );
    }

    /// Not a real key: tests never call a vendor.
    const KEY: &str = "sk-test-not-a-real-key-7f3a";

    /// FR4, NFR1, NFR2: the key is known, goes only over https, and is never
    /// shown.
    #[test]
    fn an_api_key_needs_https_and_is_never_shown() {
        let cloud = [
            (VAR_EMBEDDER_BASE_URL, "https://api.openai.com/v1"),
            (VAR_EMBEDDER_DEPLOYMENT, "cloud"),
            (VAR_EMBEDDER_MODEL, "openai/text-embedding-3-small"),
            (VAR_EMBEDDER_ALLOW_CLOUD, "true"),
            (VAR_EMBEDDER_API_KEY, KEY),
        ];
        let cfg = index_with(&cloud).unwrap();
        let index = cfg.index.as_ref().unwrap();
        let key = index.embedder_api_key.as_ref().unwrap();
        assert_eq!(key.expose_secret(), KEY);
        assert!(!format!("{cfg:?}").contains(KEY));
        assert!(!format!("{index:?}").contains(KEY));
        // Without a key, as llama-server runs.
        assert!(
            index_with(&[])
                .unwrap()
                .index
                .unwrap()
                .embedder_api_key
                .is_none()
        );

        // Even to this host or a private network (AD-14). A public host over
        // http fails on the URL alone.
        for (url, var) in [
            ("http://127.0.0.1:8088/v1", VAR_EMBEDDER_API_KEY),
            ("http://localhost:8088/v1", VAR_EMBEDDER_API_KEY),
            ("http://192.168.1.5:8088/v1", VAR_EMBEDDER_API_KEY),
            ("http://api.example.com/v1", VAR_EMBEDDER_BASE_URL),
        ] {
            let err = index_with(&[(VAR_EMBEDDER_BASE_URL, url), (VAR_EMBEDDER_API_KEY, KEY)])
                .unwrap_err();
            assert_eq!(err.code(), "invalid_config", "{url}");
            assert!(err.to_string().starts_with(var), "{err}");
            assert!(!err.to_string().contains(KEY), "{err}");
        }
        for bad in ["sk test", "sk-test\nX-Other: 1", "sk-tést"] {
            let https = (VAR_EMBEDDER_BASE_URL, "https://api.example.com/v1");
            let err = index_with(&[https, (VAR_EMBEDDER_API_KEY, bad)]).unwrap_err();
            assert_eq!(err.code(), "invalid_config", "{bad:?}");
            assert!(err.to_string().contains(VAR_EMBEDDER_API_KEY), "{err}");
            assert!(!err.to_string().contains("sk"), "{err}");
        }
        // A key alone asks for the embedder it is for.
        let err = SessionStoreConfig::from_vars(with(&[(VAR_EMBEDDER_API_KEY, KEY)])).unwrap_err();
        assert_eq!(err, ConfigError::MissingVar(VAR_EMBEDDER_BASE_URL));
    }

    #[test]
    fn other_embedders_are_unsupported() {
        for (var, value) in [
            (VAR_EMBEDDER_MODEL, "bge-m3"),
            // With the default model: a mismatched pair.
            (VAR_EMBEDDER_DEPLOYMENT, "cloud"),
            ("SESSION_STORE_EMBEDDER_DIM", "1024"),
            ("SESSION_STORE_EMBEDDER_URL", "http://localhost:8088"),
        ] {
            let err = index_with(&[(var, value)]).unwrap_err();
            assert_eq!(err.code(), "embedder_unsupported", "{var}");
            assert!(err.to_string().contains(var), "{err}");
            assert!(!err.to_string().contains("hunter2"), "{err}");
        }
        // Once loopback-only; since AD-14 a public host is fine over https,
        // and a private IP over http.
        for (url, ok) in [
            ("http://api.example.com/v1", false),
            ("https://api.example.com/v1", true),
            ("http://192.168.1.5:8088/v1", true),
        ] {
            assert_eq!(
                index_with(&[(VAR_EMBEDDER_BASE_URL, url)]).is_ok(),
                ok,
                "{url}"
            );
        }
    }

    const OPENAI: &str = "openai/text-embedding-3-small";
    const CLOUD: [(&str, &str); 3] = [
        (VAR_EMBEDDER_DEPLOYMENT, "cloud"),
        (VAR_EMBEDDER_MODEL, OPENAI),
        (VAR_EMBEDDER_BASE_URL, "https://api.openai.com/v1"),
    ];

    /// FR1, FR5: a cloud model is the deployment's only with the gate open.
    #[test]
    fn a_cloud_model_needs_allow_cloud() {
        let mut open = CLOUD.to_vec();
        open.push((VAR_EMBEDDER_ALLOW_CLOUD, "true"));
        let index = index_with(&open).unwrap().index.unwrap();
        assert_eq!(index.embedder, EmbedderType::Cloud(CloudModel::OpenAiSmall));
        assert_eq!(index.embedder.spec().dim, 1536);

        for gate in [None, Some("false"), Some("FALSE"), Some("")] {
            let mut closed = CLOUD.to_vec();
            closed.extend(gate.map(|value| (VAR_EMBEDDER_ALLOW_CLOUD, value)));
            let err = index_with(&closed).unwrap_err();
            assert_eq!(
                err,
                ConfigError::CloudNotAllowed { model: OPENAI },
                "{gate:?}"
            );
            assert_eq!(err.code(), "cloud_not_allowed");
            assert!(err.to_string().contains(VAR_EMBEDDER_ALLOW_CLOUD), "{err}");
        }

        // The gate is a boolean, checked whatever the deployment.
        let mut bad = CLOUD.to_vec();
        bad.push((VAR_EMBEDDER_ALLOW_CLOUD, "yes"));
        assert_eq!(invalid(&bad), VAR_EMBEDDER_ALLOW_CLOUD);
        assert_eq!(
            invalid(&[(VAR_EMBEDDER_ALLOW_CLOUD, "1")]),
            VAR_EMBEDDER_ALLOW_CLOUD
        );
        // Set alone, it asks for an embedder that is not there.
        assert_eq!(
            invalid(&[(VAR_EMBEDDER_ALLOW_CLOUD, "true")]),
            VAR_EMBEDDER_BASE_URL
        );
        // Open, it changes nothing for a model on the operator's hardware.
        let index = index_with(&[(VAR_EMBEDDER_ALLOW_CLOUD, "true")]);
        assert_eq!(
            index.unwrap().index.unwrap().embedder,
            EmbedderType::default()
        );
    }

    /// NFR4: no other cloud model, and no pair across deployments, even with
    /// the gate open.
    #[test]
    fn cloud_pairs_outside_the_list_are_unsupported() {
        for (deployment, model) in [
            ("cloud", "openai/text-embedding-3-large"),
            ("cloud", EmbedderType::DEFAULT_MODEL),
            ("on_premise", OPENAI),
        ] {
            let err = index_with(&[
                (VAR_EMBEDDER_DEPLOYMENT, deployment),
                (VAR_EMBEDDER_MODEL, model),
                (VAR_EMBEDDER_ALLOW_CLOUD, "true"),
            ])
            .unwrap_err();
            assert_eq!(err.code(), "embedder_unsupported", "{deployment} {model}");
        }
        // The model unset is the default model, which is not a cloud one.
        let err = index_with(&[
            (VAR_EMBEDDER_DEPLOYMENT, "cloud"),
            (VAR_EMBEDDER_ALLOW_CLOUD, "true"),
        ])
        .unwrap_err();
        assert_eq!(err.code(), "embedder_unsupported");
    }

    /// AD-14: any host, but plain http only on this host or a private network.
    #[test]
    fn embedder_url_rule() {
        const BOTH: &[&str] = &[
            "127.0.0.1:9000/v1",
            "127.8.8.8",
            "[::1]:1",
            "localhost",
            "localhost:8088/v1",
            "host.docker.internal:8088/v1",
            "10.0.0.1",
            "10.255.255.255:8088/v1",
            "172.16.0.1",
            "172.31.255.254:8088",
            "192.168.0.1",
            "192.168.1.5:8088/v1",
            "[fc00::1]",
            "[fd12:3456:789a::1]:8088/v1",
            "[::ffff:10.0.0.1]",
            "[::ffff:127.0.0.1]",
        ];
        const HTTPS_ONLY: &[&str] = &[
            "api.example.com/v1",
            "api.openai.com/v1",
            "gpu.lan:8088/v1",
            "my-gpu.internal",
            "localhost.example.com",
            "docker.internal",
            "8.8.8.8",
            "172.15.255.255",
            "172.32.0.1",
            "192.169.0.1",
            "11.0.0.1",
            "100.64.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "[fe80::1]",
            "[2001:db8::1]",
            "[fe00::1]",
            "[::ffff:8.8.8.8]",
            "[::]",
        ];
        for host in BOTH {
            for scheme in ["http", "https"] {
                let url = format!("{scheme}://{host}");
                assert!(
                    index_with(&[(VAR_EMBEDDER_BASE_URL, &url)]).is_ok(),
                    "{url}"
                );
            }
        }
        for host in HTTPS_ONLY {
            let url = format!("https://{host}");
            assert!(
                index_with(&[(VAR_EMBEDDER_BASE_URL, &url)]).is_ok(),
                "{url}"
            );
            let url = format!("http://{host}");
            let err = index_with(&[(VAR_EMBEDDER_BASE_URL, &url)]).unwrap_err();
            assert_eq!(err.code(), "invalid_config", "{url}");
            let text = err.to_string();
            assert!(text.contains(VAR_EMBEDDER_BASE_URL), "{text}");
            assert!(text.contains("https://"), "{text}");
            assert!(!text.contains(&url), "{text}");
        }
    }

    #[test]
    fn embedder_url_keeps_its_shape_rules() {
        for bad in [
            "localhost:6334",
            "ftp://localhost",
            "https://u:hunter2@api.example.com",
            "https://api.example.com?key=hunter2",
            "https://api.example.com#hunter2",
            "http://u:hunter2@10.0.0.1",
        ] {
            let err = index_with(&[(VAR_EMBEDDER_BASE_URL, bad)]).unwrap_err();
            assert_eq!(err.code(), "invalid_config", "{bad}");
            assert!(err.to_string().contains(VAR_EMBEDDER_BASE_URL), "{err}");
            assert!(!err.to_string().contains("hunter2"), "{err}");
        }
    }

    #[test]
    fn index_urls_are_plain_http_addresses() {
        for var in [VAR_QDRANT_URL, VAR_EMBEDDER_BASE_URL] {
            for bad in [
                "localhost:6334",
                "http://u:hunter2@localhost",
                "http://localhost?key=hunter2",
                "http://localhost#hunter2",
            ] {
                let err = index_with(&[(var, bad)]).unwrap_err();
                assert_eq!(err.code(), "invalid_config", "{bad}");
                assert!(err.to_string().contains(var), "{err}");
                assert!(!err.to_string().contains("hunter2"), "{err}");
            }
        }
        assert!(index_with(&[(VAR_QDRANT_URL, "http://qdrant:6334/x")]).is_err());
        // The Qdrant rule is unchanged: plain http only.
        let err = index_with(&[(VAR_QDRANT_URL, "https://localhost")]).unwrap_err();
        assert_eq!(err.code(), "invalid_config");
    }

    #[test]
    fn embedder_var_empty_boots() {
        let cfg = SessionStoreConfig::from_vars(with(&[
            ("SESSION_STORE_EMBEDDER_MODEL", ""),
            ("SESSION_STORE_EMBEDDER_URL", "   "),
        ]));
        assert!(cfg.is_ok());
    }

    /// Compose passes the cloud variables as `${VAR:-}`, so a dev stack gets
    /// them empty: empty, or only spaces, is the same as unset.
    #[test]
    fn empty_cloud_vars_are_unset() {
        for empty in ["", "   ", "\t"] {
            let index = index_with(&[
                // The pair compose sets by default.
                (VAR_EMBEDDER_DEPLOYMENT, "on_premise"),
                (VAR_EMBEDDER_MODEL, "qwen3-embedding-0.6b"),
                (VAR_EMBEDDER_API_KEY, empty),
                (VAR_EMBEDDER_ALLOW_CLOUD, empty),
            ])
            .unwrap()
            .index
            .unwrap();
            // A key that counts as set is refused with an http URL.
            assert_eq!(index.embedder_base_url.scheme(), "http", "{empty:?}");
            assert!(index.embedder_api_key.is_none(), "{empty:?}");
            assert_eq!(index.embedder, EmbedderType::default(), "{empty:?}");

            // An empty gate stays closed, as when it is unset.
            let err = index_with(&[
                (VAR_EMBEDDER_DEPLOYMENT, "cloud"),
                (VAR_EMBEDDER_MODEL, "openai/text-embedding-3-small"),
                (VAR_EMBEDDER_BASE_URL, "https://api.openai.com/v1"),
                (VAR_EMBEDDER_ALLOW_CLOUD, empty),
            ])
            .unwrap_err();
            assert_eq!(err.code(), "cloud_not_allowed", "{empty:?}");
        }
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
        assert!(auth.github.is_none() && auth.web_ui_origin.is_none());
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
        let (id, secret) = (VAR_GITHUB_CLIENT_ID, VAR_GITHUB_CLIENT_SECRET);
        assert_eq!(invalid(&[(id, "x")]), id);
        assert_eq!(invalid(&[(secret, "x")]), secret);
        assert!(SessionStoreConfig::from_vars(with(&[(id, "x"), (secret, "y")])).is_ok());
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
