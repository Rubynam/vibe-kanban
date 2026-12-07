//! session-store, spec 02 (RAM-only) variant.

pub mod adapters;
pub mod auth;
pub mod config;
pub mod config_file;
pub mod domain;
pub mod error;
pub mod http;
pub mod mcp;
pub mod ports;
pub mod services;
pub mod state;

use std::net::SocketAddr;

use thiserror::Error;
use tracing::{Level, Metadata, Subscriber};
use tracing_subscriber::{
    EnvFilter, Layer, filter::filter_fn, fmt::MakeWriter, layer::SubscriberExt,
    util::SubscriberInitExt,
};

use crate::{
    config::{ConfigError, SessionStoreConfig},
    config_file::{ConfigFileError, TenancyConfig},
    state::AppState,
};

#[derive(Debug, Error)]
pub enum StartupError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    ConfigFile(#[from] ConfigFileError),
    #[error("cannot bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("server error: {0}")]
    Serve(#[source] std::io::Error),
}

impl StartupError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Config(e) => e.code(),
            Self::ConfigFile(_) => "invalid_config",
            Self::Bind { .. } | Self::Serve(_) => "internal",
        }
    }
}

/// `false` for events that can carry session content: below `warn`, rmcp logs
/// whole MCP messages, with query text and snippets, and cancellation reasons.
fn is_loggable(meta: &Metadata<'_>) -> bool {
    !meta.target().starts_with("rmcp") || *meta.level() <= Level::WARN
}

/// JSON logs to `writer`, filtered by `filter` and [`is_loggable`].
pub fn log_subscriber<W>(writer: W, filter: EnvFilter) -> impl Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::registry().with(filter).with(
        tracing_subscriber::fmt::layer()
            .json()
            .with_writer(writer)
            .with_filter(filter_fn(is_loggable)),
    )
}

/// JSON logs on stdout, filtered by `RUST_LOG` (default `info`).
pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = log_subscriber(std::io::stdout, filter).try_init();
}

/// Loads and validates config, then serves until SIGINT/SIGTERM.
pub async fn run() -> Result<(), StartupError> {
    let cfg = SessionStoreConfig::from_env()?;
    let tenancy = TenancyConfig::load(&cfg.config_path)?;
    // Counts only: never log token hashes or other config secrets.
    tracing::info!(
        orgs = tenancy.orgs.len(),
        members = tenancy.members.len(),
        tokens = tenancy.tokens.len(),
        max_bytes = cfg.max_bytes,
        max_sessions = ?cfg.max_sessions,
        "config loaded"
    );

    let state = AppState::new(tenancy, cfg.max_bytes);
    let store_instance_id = state.store_instance_id;
    let app = http::router(state);

    let listener = tokio::net::TcpListener::bind(cfg.listen_addr)
        .await
        .map_err(|source| StartupError::Bind {
            addr: cfg.listen_addr,
            source,
        })?;
    tracing::info!(addr = %cfg.listen_addr, %store_instance_id, "session-store listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(StartupError::Serve)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
