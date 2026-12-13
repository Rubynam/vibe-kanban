//! Shared application state handed to every handler.

use std::sync::Arc;

use uuid::Uuid;

use crate::{
    auth::{AuthService, OAuthHandoffService},
    http::rate_limit::RateLimits,
    mcp::McpConfig,
    services::{
        index_status::IndexStatus,
        ingest::Ingest,
        metrics::{LatencyHistogram, Metrics},
        query::SessionQuery,
    },
};

/// The auth services, wired to one set of adapters.
#[derive(Clone)]
pub struct Auth {
    pub service: Arc<AuthService>,
    pub handoff: Arc<OAuthHandoffService>,
}

#[derive(Clone)]
pub struct AppState {
    /// Names the stored data, and is stamped on every response as
    /// `X-Store-Instance` (AD-5). A new one tells local servers to send
    /// everything again.
    pub store_instance_id: Uuid,
    pub max_bytes: u64,
    pub auth: Auth,
    pub ingest: Arc<Ingest>,
    pub query: Arc<dyn SessionQuery>,
    pub metrics: Arc<Metrics>,
    /// `None` without a vector index.
    pub index: Option<Arc<IndexStatus>>,
    pub rate_limits: RateLimits,
    /// How `/mcp` is served.
    pub mcp: McpConfig,
}

impl AppState {
    /// Mints a fresh `store_instance_id`, as a store in memory needs. Call
    /// exactly once per process.
    /// `search_latency` is the histogram `query` records searches in, which
    /// `/metrics` shows. `/mcp` accepts only `Host: localhost` until
    /// [`with_mcp`](Self::with_mcp) says otherwise.
    pub fn new(
        auth: Auth,
        ingest: Arc<Ingest>,
        query: Arc<dyn SessionQuery>,
        search_latency: Arc<LatencyHistogram>,
        max_bytes: u64,
    ) -> Self {
        Self {
            store_instance_id: Uuid::now_v7(),
            max_bytes,
            metrics: Arc::new(Metrics::new(ingest.clone(), max_bytes, search_latency)),
            index: None,
            auth,
            ingest,
            query,
            rate_limits: RateLimits::default(),
            mcp: McpConfig::new("http://localhost".parse().expect("a valid URL")),
        }
    }

    /// For a store that outlives the process, and so keeps its own id.
    pub fn with_store_instance(mut self, id: Uuid) -> Self {
        self.store_instance_id = id;
        self
    }

    /// Shows the vector index in `/readyz` and `/metrics`.
    pub fn with_index(mut self, index: Arc<IndexStatus>) -> Self {
        self.metrics = Arc::new(Metrics::clone(&self.metrics).with_index(index.clone()));
        self.index = Some(index);
        self
    }

    pub fn with_mcp(mut self, mcp: McpConfig) -> Self {
        self.mcp = mcp;
        self
    }
}
