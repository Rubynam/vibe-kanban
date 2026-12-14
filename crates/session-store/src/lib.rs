//! session-store: keeps agent sessions in Postgres (spec 05), or in memory
//! when no database is set.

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
pub mod session_api;
pub mod state;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::{Level, Metadata, Subscriber};
use tracing_subscriber::{
    EnvFilter, Layer, filter::filter_fn, fmt::MakeWriter, layer::SubscriberExt,
    util::SubscriberInitExt,
};

use crate::{
    adapters::{
        in_memory::{
            auth::{MemIdentityStore, StaticTokenStore},
            records::{InMemoryRecordStore, Limits},
        },
        openai_compat::OpenAiCompatEmbedder,
        postgres::PostgresRecordStore,
        qdrant::QdrantIndex,
    },
    auth::{
        AuthService, Clock, OAuthHandoffService,
        jwt::JwtService,
        ports::SessionLocator,
        provider::{GitHubOAuthProvider, GoogleOAuthProvider, ProviderError, ProviderRegistry},
    },
    config::{AuthConfig, ConfigError, IndexConfig, SessionStoreConfig},
    config_file::{ConfigFileError, TenancyConfig},
    domain::KeepAll,
    mcp::McpConfig,
    ports::{
        EmbedMode, Embedder, EmbedderError, IndexFeed, RecordStore, RecordStoreError,
        VectorIndexError,
    },
    services::{
        index_health::IndexHealth,
        index_status::IndexState,
        indexer::{Indexer, Timing},
        ingest::Ingest,
        metrics::LatencyHistogram,
        search::Search,
        semantic::SemanticSearch,
    },
    state::{AppState, Auth},
};

#[derive(Debug, Error)]
pub enum StartupError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    ConfigFile(#[from] ConfigFileError),
    #[error("cannot set up a sign-in provider: {0}")]
    Provider(#[from] ProviderError),
    /// The source names no values: see `adapters::postgres`.
    #[error("cannot use the database: {0:?}")]
    Database(#[source] RecordStoreError),
    #[error("cannot use the embedder: {0}")]
    Embedder(#[source] EmbedderError),
    #[error("cannot use the vector index: {0}")]
    Index(#[source] VectorIndexError),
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
            Self::Database(_) => "database_unavailable",
            Self::Embedder(
                EmbedderError::WrongModel { .. } | EmbedderError::DimMismatch { .. },
            ) => "embedder_unsupported",
            Self::Embedder(_) | Self::Index(_) => "invalid_config",
            Self::Provider(_) | Self::Bind { .. } | Self::Serve(_) => "internal",
        }
    }
}

/// `false` for events that can carry session content or secrets: below `warn`,
/// rmcp logs whole MCP messages, with query text and snippets, and cancellation
/// reasons; axum logs why it rejected a request, quoting its input; the HTTP
/// and gRPC clients log their connections; and sqlx logs statements and
/// notices. tonic also warns with what a server sent, so it logs nothing.
fn is_loggable(meta: &Metadata<'_>) -> bool {
    const QUIET: [&str; 8] = [
        "rmcp",
        "axum::rejection",
        "h2",
        "hyper",
        "reqwest",
        "rustls",
        "sqlx",
        "tower",
    ];
    if meta.target().starts_with("tonic") {
        return false;
    }
    *meta.level() <= Level::WARN || !QUIET.iter().any(|target| meta.target().starts_with(target))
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

/// The providers with credentials. None at all is fine: API tokens still work.
fn providers(cfg: &AuthConfig) -> Result<ProviderRegistry, ProviderError> {
    let mut registry = ProviderRegistry::default();
    if let Some(credentials) = cfg.github.clone() {
        registry.register(GitHubOAuthProvider::new(credentials, Default::default())?);
    }
    if let Some(credentials) = cfg.google.clone() {
        registry.register(GoogleOAuthProvider::new(credentials, Default::default())?);
    }
    Ok(registry)
}

/// Wires the auth services to the in-memory adapters (spec 02).
pub fn in_memory_auth(
    cfg: &AuthConfig,
    tenancy: &TenancyConfig,
    providers: ProviderRegistry,
    sessions: Arc<dyn SessionLocator>,
    clock: Clock,
) -> Auth {
    let identity = Arc::new(MemIdentityStore::new(tenancy, clock.clone()));
    let tokens = Arc::new(StaticTokenStore::new(tenancy, &clock));
    let jwt = Arc::new(JwtService::new(cfg, clock.clone()));
    Auth {
        service: Arc::new(AuthService::new(
            identity.clone(),
            tokens,
            sessions,
            jwt.clone(),
            cfg,
            clock.clone(),
        )),
        handoff: Arc::new(OAuthHandoffService::new(
            identity, providers, jwt, cfg, clock,
        )),
    }
}

/// The whole application over the in-memory adapters, with an empty store.
pub fn in_memory_state(
    cfg: &SessionStoreConfig,
    tenancy: &TenancyConfig,
    providers: ProviderRegistry,
    clock: Clock,
) -> AppState {
    in_memory_state_until(cfg, tenancy, providers, clock, CancellationToken::new())
}

/// [`in_memory_state`], whose `/mcp` streams end when `shutdown` is cancelled.
pub fn in_memory_state_until(
    cfg: &SessionStoreConfig,
    tenancy: &TenancyConfig,
    providers: ProviderRegistry,
    clock: Clock,
    shutdown: CancellationToken,
) -> AppState {
    // `max_sessions` has no effect yet: the cap is in bytes only.
    let limits = Limits {
        max_bytes: cfg.max_bytes,
    };
    let records = Arc::new(InMemoryRecordStore::new(limits));
    state_over(records, None, cfg, tenancy, providers, clock, shutdown)
}

/// The whole application over `records`, searching by keyword only without
/// `semantic`. Its `/mcp` streams end when `shutdown` is cancelled.
pub fn state_over<R: RecordStore + SessionLocator + 'static>(
    records: Arc<R>,
    semantic: Option<SemanticSearch>,
    cfg: &SessionStoreConfig,
    tenancy: &TenancyConfig,
    providers: ProviderRegistry,
    clock: Clock,
    shutdown: CancellationToken,
) -> AppState {
    let auth = in_memory_auth(&cfg.auth, tenancy, providers, records.clone(), clock);
    let latency = Arc::new(LatencyHistogram::default());
    let search = Search::new(records.clone(), Arc::new(KeepAll))
        .with_latency(latency.clone())
        .with_rrf_k(cfg.rrf_k)
        .with_semantic(semantic);
    AppState::new(
        auth,
        Arc::new(Ingest::new(records)),
        Arc::new(search),
        latency,
        cfg.max_bytes,
    )
    .with_mcp(McpConfig {
        public_url: cfg.auth.public_url.clone(),
        legacy_sessions: cfg.mcp_legacy_sessions,
        max_legacy_sessions: cfg.mcp_max_legacy_sessions,
        shutdown,
    })
}

/// How long startup waits for the first vector. An embedder that was idle for a
/// day needed 10 s.
const EMBEDDER_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Fails if the embedder answers but is not the configured one. An embedder
/// that is off is fine (spec 05): it checks every reply, so nothing wrong gets
/// through once it is on.
async fn check_embedder(embedder: &dyn Embedder) -> Result<(), EmbedderError> {
    let text = ["session-store startup check".to_owned()];
    let probe = embedder.embed(&text, &EmbedMode::Passage);
    let result = tokio::time::timeout(EMBEDDER_PROBE_TIMEOUT, probe)
        .await
        .unwrap_or(Err(EmbedderError::Unavailable("no answer in time")));
    match result {
        Ok(_) => {
            tracing::info!(model = embedder.spec().model_id, "embedder is ready");
            Ok(())
        }
        Err(EmbedderError::Unavailable(reason)) => {
            tracing::warn!(reason, "embedder is not available: starting without it");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Sets up the embedder and the index, and checks the embedder.
async fn index_services(
    cfg: &IndexConfig,
) -> Result<(Arc<OpenAiCompatEmbedder>, Arc<QdrantIndex>), StartupError> {
    let spec = cfg.embedder.spec();
    let embedder = OpenAiCompatEmbedder::new(&cfg.embedder_base_url, spec);
    let embedder = embedder.map_err(StartupError::Embedder)?;
    check_embedder(&embedder)
        .await
        .map_err(StartupError::Embedder)?;
    let index = QdrantIndex::new(&cfg.qdrant_url, spec).map_err(StartupError::Index)?;
    Ok((Arc::new(embedder), Arc::new(index)))
}

/// Loads and validates config, then serves until SIGINT/SIGTERM.
pub async fn run() -> Result<(), StartupError> {
    // A panic payload can quote session content: log where, never what.
    std::panic::set_hook(Box::new(|info| {
        let location = info.location().map(ToString::to_string);
        tracing::error!(location = location.as_deref().unwrap_or("unknown"), "panic");
    }));
    let cfg = SessionStoreConfig::from_env()?;
    let tenancy = TenancyConfig::load(&cfg.config_path)?;
    let providers = providers(&cfg.auth)?;
    // Counts only: never log token hashes or other config secrets.
    tracing::info!(
        orgs = tenancy.orgs.len(),
        members = tenancy.members.len(),
        tokens = tenancy.tokens.len(),
        providers = ?providers.names(),
        database = cfg.database_url.is_some(),
        index = cfg.index.is_some(),
        max_bytes = cfg.max_bytes,
        max_sessions = ?cfg.max_sessions,
        mcp_legacy_sessions = cfg.mcp_legacy_sessions,
        mcp_max_legacy_sessions = cfg.mcp_max_legacy_sessions,
        "config loaded"
    );

    let shutdown = CancellationToken::new();
    let index = match &cfg.index {
        Some(index) => Some((index_services(index).await?, index)),
        None => {
            tracing::info!(
                event = "index_off",
                input.configured = false,
                output.state = IndexState::Off.as_str(),
                "no vector index is configured"
            );
            None
        }
    };
    let mut indexing = None;
    let clock = Clock::system();
    let state = match &cfg.database_url {
        Some(url) => {
            let records = PostgresRecordStore::connect(url).await;
            let records = Arc::new(records.map_err(StartupError::Database)?);
            let id = records.instance_id();
            let feed: Arc<dyn IndexFeed> = records.clone();
            let (mut semantic, mut status) = (None, None);
            if let Some(((embedder, index), settings)) = index {
                let health = IndexHealth::watch(
                    index.clone(),
                    Some(feed.clone()),
                    settings.qdrant_health_interval,
                    shutdown.clone(),
                );
                let health = health.await;
                let timing = Timing::default();
                let indexer = Indexer::new(feed, index.clone(), embedder.clone(), health, timing);
                let indexer_status = indexer.status();
                status = Some(indexer_status.clone());
                let settings = settings.semantic;
                tracing::info!(
                    weight = settings.weight,
                    min_score = settings.min_score,
                    max_sessions = settings.max_sessions,
                    deadline_ms = settings.deadline.as_millis() as u64,
                    "search by meaning is on"
                );
                semantic = Some(SemanticSearch::new(
                    embedder,
                    index,
                    indexer_status,
                    settings,
                ));
                indexing = Some(tokio::spawn(indexer.run(shutdown.clone())));
            }
            let state = state_over(
                records,
                semantic,
                &cfg,
                &tenancy,
                providers,
                clock,
                shutdown.clone(),
            )
            .with_store_instance(id);
            match status {
                Some(status) => state.with_index(status),
                None => state,
            }
        }
        None => {
            tracing::warn!(
                "{} is not set: sessions are in memory only, and a restart loses them",
                config::VAR_DATABASE_URL
            );
            in_memory_state_until(&cfg, &tenancy, providers, clock, shutdown.clone())
        }
    };
    let store_instance_id = state.store_instance_id;
    let app = http::router(state);

    let listener = tokio::net::TcpListener::bind(cfg.listen_addr)
        .await
        .map_err(|source| StartupError::Bind {
            addr: cfg.listen_addr,
            source,
        })?;
    tracing::info!(addr = %cfg.listen_addr, %store_instance_id, "session-store listening");

    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // Ends open `/mcp` streams, which would hold the shutdown up.
            shutdown.cancel();
        })
        .await
        .map_err(StartupError::Serve)?;
    // Lets go of the database, and so of its right to index.
    if let Some(indexing) = indexing {
        let _ = indexing.await;
    }
    Ok(())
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
