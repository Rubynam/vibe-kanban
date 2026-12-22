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
        provider::{GitHubOAuthProvider, ProviderError, ProviderRegistry},
    },
    config::{AuthConfig, ConfigError, IndexConfig, SessionStoreConfig},
    config_file::{ConfigFileError, TenancyConfig},
    domain::{EmbedderType, KeepAll, ModelSpec},
    mcp::McpConfig,
    ports::{
        EmbedMode, Embedder, EmbedderError, IndexFeed, RecordStore, RecordStoreError, VectorIndex,
        VectorIndexError,
    },
    services::{
        index_health::IndexHealth,
        index_status::IndexState,
        indexer::{Indexer, Timing, recorded_model},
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
            // A refused API key is a config problem, never a passing outage.
            Self::Embedder(EmbedderError::Unauthorized { .. }) => "invalid_config",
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
        .with_graph(cfg.graph)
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
    if cfg.embedder.is_cloud() {
        // Opted into with SESSION_STORE_EMBEDDER_ALLOW_CLOUD (AD-14); logged
        // so that the data flow can be audited.
        tracing::warn!(
            model = spec.model_id,
            "cloud embedder: its vendor receives the session text of every org"
        );
    }
    let api_key = cfg.embedder_api_key.as_ref();
    let embedder = OpenAiCompatEmbedder::new(&cfg.embedder_base_url, spec, api_key);
    let embedder = embedder.map_err(StartupError::Embedder)?;
    check_embedder(&embedder)
        .await
        .map_err(StartupError::Embedder)?;
    let index = QdrantIndex::new(&cfg.qdrant_url, spec).map_err(StartupError::Index)?;
    Ok((Arc::new(embedder), Arc::new(index)))
}

/// How long startup waits for `store_meta` before it goes on without the
/// model check: the pool bounds only the wait for a connection.
const MODEL_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Warns once when `store_meta` records a collection built by another model:
/// the model was changed without the runbook's wipe (README.md). Logs only
/// `model_id`s and the collection name, and never stops startup.
async fn warn_on_model_change(feed: &dyn IndexFeed, index: &QdrantIndex, spec: ModelSpec) {
    let read = tokio::time::timeout(MODEL_CHECK_TIMEOUT, feed.active_collection()).await;
    let error = match read {
        Ok(Ok(recorded)) => Ok(recorded),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("no answer in time".to_owned()),
    };
    let recorded = match error {
        Ok(recorded) => recorded,
        Err(error) => {
            tracing::warn!(
                event = "embedding_model_check_failed",
                error = %error,
                "could not read the recorded collection: starting without the model check"
            );
            return;
        }
    };
    let known = EmbedderType::all().map(EmbedderType::spec).map(|known| {
        (known.model_id, move |v| {
            index.collection_name_for(&known, v)
        })
    });
    let own = |v| index.collection_name(v);
    if let Some(found) = recorded_model(recorded.as_deref(), own, known) {
        tracing::warn!(
            event = "embedding_model_changed",
            model_id = spec.model_id,
            recorded_model_id = found.model_id.unwrap_or("unknown"),
            recorded_collection = %found.collection,
            "the index was built by another model: it is rebuilt for this one, but only \
             the chunks are; follow \"Changing the embedding model\" in \
             crates/session-store/README.md"
        );
    }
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
            let (mut semantic, mut shown) = (None, None);
            if let Some(((embedder, index), settings)) = index {
                let health = IndexHealth::watch(
                    index.clone(),
                    Some(feed.clone()),
                    settings.qdrant_health_interval,
                    shutdown.clone(),
                );
                let health = health.await;
                // Before the indexer can record a collection of its own.
                warn_on_model_change(feed.as_ref(), &index, embedder.spec()).await;
                let timing = Timing::default();
                let indexer = Indexer::new(feed, index.clone(), embedder.clone(), health, timing);
                let indexer_status = indexer.status();
                shown = Some((indexer_status.clone(), settings.embedder));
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
            match shown {
                Some((status, embedder)) => state.with_index(status, embedder),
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use url::Url;
    use uuid::Uuid;

    use super::*;
    use crate::ports::{Backlog, IndexLease};

    /// Records only what `active_collection` answers.
    struct Recorded(Option<Result<Option<String>, ()>>);

    #[async_trait]
    impl IndexFeed for Recorded {
        async fn lease(&self) -> Result<Option<Box<dyn IndexLease>>, RecordStoreError> {
            Ok(None)
        }

        async fn backlog(&self) -> Result<Backlog, RecordStoreError> {
            Ok(Backlog::default())
        }

        async fn has_changes(&self, _: Uuid) -> Result<bool, RecordStoreError> {
            Ok(false)
        }

        async fn active_collection(&self) -> Result<Option<String>, RecordStoreError> {
            match &self.0 {
                Some(Ok(recorded)) => Ok(recorded.clone()),
                Some(Err(())) => Err(RecordStoreError::Unavailable(anyhow::anyhow!("down"))),
                None => std::future::pending().await,
            }
        }
    }

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The log lines of one startup check over `feed`, with the default model.
    async fn check(feed: Recorded) -> Vec<serde_json::Value> {
        let spec = EmbedderType::default().spec();
        // Does not connect: nothing listens there.
        let url = Url::parse("http://127.0.0.1:1").unwrap();
        let index = QdrantIndex::new(&url, spec).unwrap();
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = log_subscriber(move || writer.clone(), EnvFilter::new("info"));
        let _guard = tracing::subscriber::set_default(subscriber);
        warn_on_model_change(&feed, &index, spec).await;
        let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn event(line: &serde_json::Value) -> &str {
        line["fields"]["event"].as_str().unwrap_or_default()
    }

    #[tokio::test]
    async fn another_models_collection_is_warned_about_once() {
        let recorded = "chunk__bge-m3__d1024__v1".to_owned();
        let lines = check(Recorded(Some(Ok(Some(recorded.clone()))))).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        let fields = &lines[0]["fields"];
        assert_eq!(event(&lines[0]), "embedding_model_changed");
        assert_eq!(fields["model_id"], "qwen3-embedding-0.6b");
        assert_eq!(fields["recorded_model_id"], "unknown");
        assert_eq!(fields["recorded_collection"], recorded.as_str());
    }

    #[tokio::test]
    async fn the_own_collection_and_no_record_are_not_warned_about() {
        let spec = EmbedderType::default().spec();
        let url = Url::parse("http://127.0.0.1:1").unwrap();
        let own = QdrantIndex::new(&url, spec).unwrap().collection_name(3);
        for recorded in [Some(own), None] {
            let lines = check(Recorded(Some(Ok(recorded.clone())))).await;
            assert!(lines.is_empty(), "{recorded:?}: {lines:?}");
        }
    }

    #[tokio::test]
    async fn a_failed_read_is_warned_about_and_startup_goes_on() {
        let lines = check(Recorded(Some(Err(())))).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(event(&lines[0]), "embedding_model_check_failed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_without_an_answer_times_out() {
        let lines = check(Recorded(None)).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(event(&lines[0]), "embedding_model_check_failed");
    }
}
