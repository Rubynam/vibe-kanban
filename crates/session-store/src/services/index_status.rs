//! What the indexer is doing, for `/readyz` and `/metrics`.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use serde::Serialize;

use super::{index_health::IndexHealth, metrics::LatencyHistogram};
use crate::ports::{Backlog, IndexFeed, RecordStoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    /// Not configured.
    Off,
    /// Another process indexes, or this one has not started to.
    Standby,
    Building,
    Ready,
    QdrantUnavailable,
    EmbedderUnavailable,
    /// The embedder answers, but is not the configured one.
    EmbedderUnsupported,
}

impl IndexState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standby => "standby",
            Self::Building => "building",
            Self::Ready => "ready",
            Self::QdrantUnavailable => "qdrant_unavailable",
            Self::EmbedderUnavailable => "embedder_unavailable",
            Self::EmbedderUnsupported => "embedder_unsupported",
        }
    }
}

pub struct IndexStatus {
    feed: Arc<dyn IndexFeed>,
    health: Arc<IndexHealth>,
    /// `Standby`, `Building` or `Ready`.
    phase: Mutex<IndexState>,
    /// What is wrong with the embedder, if anything.
    embedder: Mutex<Option<IndexState>>,
    embedded: AtomicU64,
    refused: AtomicU64,
    pub embed_time: LatencyHistogram,
    pub flush_time: LatencyHistogram,
}

impl IndexStatus {
    pub fn new(feed: Arc<dyn IndexFeed>, health: Arc<IndexHealth>) -> Self {
        Self {
            feed,
            health,
            phase: Mutex::new(IndexState::Standby),
            embedder: Mutex::default(),
            embedded: AtomicU64::default(),
            refused: AtomicU64::default(),
            embed_time: LatencyHistogram::default(),
            flush_time: LatencyHistogram::default(),
        }
    }

    pub fn state(&self) -> IndexState {
        let phase = *self.phase.lock().unwrap();
        if !self.health.is_up() {
            IndexState::QdrantUnavailable
        } else if phase == IndexState::Standby {
            phase
        } else {
            self.embedder.lock().unwrap().unwrap_or(phase)
        }
    }

    pub async fn backlog(&self) -> Result<Backlog, RecordStoreError> {
        self.feed.backlog().await
    }

    /// Chunks embedded and refused since boot.
    pub fn chunks(&self) -> (u64, u64) {
        let load = |n: &AtomicU64| n.load(Ordering::Relaxed);
        (load(&self.embedded), load(&self.refused))
    }

    pub(super) fn set_phase(&self, phase: IndexState) {
        *self.phase.lock().unwrap() = phase;
    }

    pub(super) fn set_embedder(&self, problem: Option<IndexState>) {
        *self.embedder.lock().unwrap() = problem;
    }

    pub(super) fn count_chunks(&self, embedded: usize, refused: usize) {
        self.embedded.fetch_add(embedded as u64, Ordering::Relaxed);
        self.refused.fetch_add(refused as u64, Ordering::Relaxed);
    }
}
