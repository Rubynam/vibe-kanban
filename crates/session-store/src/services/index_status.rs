//! What the indexer is doing, for `/readyz` and `/metrics`.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::Serialize;
use uuid::Uuid;

use super::{index_health::IndexHealth, metrics::LatencyHistogram};
use crate::ports::{Backlog, IndexFeed, RecordStoreError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
    /// `Standby`, `Building` or `Ready`, and with `Ready` the active
    /// collection that the indexer found to be the record's and its model's.
    phase: Mutex<(IndexState, Option<String>)>,
    /// What is wrong with the embedder, if anything.
    embedder: Mutex<Option<IndexState>>,
    embedded: AtomicU64,
    refused: AtomicU64,
    pub embed_time: LatencyHistogram,
    pub flush_time: LatencyHistogram,
    /// How long searches by meaning take, those that failed included.
    pub search_time: LatencyHistogram,
    /// Searches by why they used keywords only; `None` for those that did not.
    searches: Mutex<BTreeMap<Option<&'static str>, u64>>,
}

impl IndexStatus {
    pub fn new(feed: Arc<dyn IndexFeed>, health: Arc<IndexHealth>) -> Self {
        Self {
            feed,
            health,
            phase: Mutex::new((IndexState::Standby, None)),
            embedder: Mutex::default(),
            embedded: AtomicU64::default(),
            refused: AtomicU64::default(),
            embed_time: LatencyHistogram::default(),
            flush_time: LatencyHistogram::default(),
            search_time: LatencyHistogram::default(),
            searches: Mutex::default(),
        }
    }

    pub fn state(&self) -> IndexState {
        let phase = self.phase.lock().unwrap().0;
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

    /// Whether the index has everything of the org that was committed before the
    /// call. Ask before the search in the index: a change stops waiting only
    /// when the index has it.
    pub(super) async fn has_all(&self, org_id: Uuid) -> bool {
        // In standby, this process cannot tell whether the other one rebuilds.
        self.state() == IndexState::Ready
            && matches!(self.feed.has_changes(org_id).await, Ok(false))
    }

    /// The active collection, if this process is the indexer and found it to
    /// be complete and of its model. `None` in every other phase.
    pub(super) fn ready_collection(&self) -> Option<String> {
        self.phase.lock().unwrap().1.clone()
    }

    /// The collection that the record store names, read now. For a process in
    /// standby, whose indexer cannot know it.
    pub(super) async fn recorded_collection(&self) -> Result<Option<String>, RecordStoreError> {
        self.feed.active_collection().await
    }

    /// Chunks embedded and refused since boot.
    pub fn chunks(&self) -> (u64, u64) {
        let load = |n: &AtomicU64| n.load(Ordering::Relaxed);
        (load(&self.embedded), load(&self.refused))
    }

    /// How many searches had each outcome since boot.
    pub fn searches(&self) -> BTreeMap<Option<&'static str>, u64> {
        self.searches.lock().unwrap().clone()
    }

    pub(super) fn count_search(&self, fallback: Option<&'static str>) {
        *self.searches.lock().unwrap().entry(fallback).or_default() += 1;
    }

    /// `Standby` or `Building`; forgets the active collection.
    pub(super) fn set_phase(&self, phase: IndexState) {
        debug_assert_ne!(phase, IndexState::Ready, "use set_ready");
        *self.phase.lock().unwrap() = (phase, None);
    }

    /// `Ready`, with `collection` active: the record's and of this model.
    pub(super) fn set_ready(&self, collection: &str) {
        *self.phase.lock().unwrap() = (IndexState::Ready, Some(collection.into()));
    }

    pub(super) fn set_embedder(&self, problem: Option<IndexState>) {
        *self.embedder.lock().unwrap() = problem;
    }

    pub(super) fn count_chunks(&self, embedded: usize, refused: usize) {
        self.embedded.fetch_add(embedded as u64, Ordering::Relaxed);
        self.refused.fetch_add(refused as u64, Ordering::Relaxed);
    }
}
