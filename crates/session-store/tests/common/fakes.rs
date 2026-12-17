//! Search by meaning with an index that names the chunks a test wants, so that
//! it needs no servers.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use session_store::{
    domain::{EmbedderType, ModelSpec, Payload},
    ports::{
        Backlog, EmbedMode, Embedder, EmbedderError, IndexFeed, IndexLease, Point,
        RecordStoreError, Target, VectorHit, VectorIndex, VectorIndexError, VectorQuery,
    },
    services::{
        index_health::IndexHealth,
        index_status::IndexStatus,
        semantic::{SemanticSearch, SemanticSettings},
    },
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type Result<T> = std::result::Result<T, VectorIndexError>;

/// Answers every query with `hits`, whatever the query allows, or fails.
#[derive(Default)]
pub struct Suggests {
    hits: Vec<VectorHit>,
    /// Every search fails as if Qdrant were down.
    down: bool,
    /// The limit and the minimum score of each query.
    pub asked: Mutex<Vec<(u64, Option<f32>)>>,
    /// The ids whose vectors were asked for.
    pub asked_vectors: Mutex<Vec<Uuid>>,
}

/// Names `chunks`, best first. Its indexer is in standby, so no search is
/// complete.
pub async fn suggest(
    chunks: impl IntoIterator<Item = Uuid>,
    settings: SemanticSettings,
) -> (SemanticSearch, Arc<Suggests>) {
    let chunks = chunks.into_iter().enumerate();
    let hits = chunks.map(|(i, chunk_id)| (chunk_id, 0.9 - i as f32 / 1000.0));
    suggest_scored(hits, settings).await
}

/// Names `chunks` with their scores, in the order given.
pub async fn suggest_scored(
    chunks: impl IntoIterator<Item = (Uuid, f32)>,
    settings: SemanticSettings,
) -> (SemanticSearch, Arc<Suggests>) {
    let hits = chunks.into_iter();
    let hits = hits.map(|(chunk_id, score)| VectorHit { chunk_id, score });
    with_index(
        Suggests {
            hits: hits.collect(),
            ..Suggests::default()
        },
        settings,
    )
    .await
}

/// Answers every search with `vector_index_unavailable`.
pub async fn index_down(settings: SemanticSettings) -> SemanticSearch {
    let down = Suggests {
        down: true,
        ..Suggests::default()
    };
    with_index(down, settings).await.0
}

async fn with_index(
    index: Suggests,
    settings: SemanticSettings,
) -> (SemanticSearch, Arc<Suggests>) {
    let index = Arc::new(index);
    let shutdown = CancellationToken::new();
    let health = IndexHealth::watch(index.clone(), None, Duration::from_secs(60), shutdown).await;
    let status = Arc::new(IndexStatus::new(Arc::new(NoChanges), health));
    let search = SemanticSearch::new(Arc::new(OneVector), index.clone(), status, settings);
    (search, index)
}

struct NoChanges;

#[async_trait]
impl IndexFeed for NoChanges {
    async fn lease(&self) -> std::result::Result<Option<Box<dyn IndexLease>>, RecordStoreError> {
        Ok(None)
    }

    async fn backlog(&self) -> std::result::Result<Backlog, RecordStoreError> {
        unimplemented!()
    }

    async fn has_changes(&self, _: Uuid) -> std::result::Result<bool, RecordStoreError> {
        Ok(false)
    }
}

struct OneVector;

#[async_trait]
impl Embedder for OneVector {
    fn spec(&self) -> ModelSpec {
        EmbedderType::default().spec()
    }

    async fn embed(
        &self,
        texts: &[String],
        mode: &EmbedMode,
    ) -> std::result::Result<Vec<Vec<f32>>, EmbedderError> {
        assert!(matches!(mode, EmbedMode::Query { instruction } if !instruction.is_empty()));
        Ok(vec![vec![1.0; 1024]; texts.len()])
    }
}

#[async_trait]
impl VectorIndex for Suggests {
    async fn check(&self) -> Result<()> {
        Ok(())
    }

    async fn search(&self, _: Uuid, query: VectorQuery<'_>) -> Result<Vec<VectorHit>> {
        let asked = (query.limit, query.min_score);
        self.asked.lock().unwrap().push(asked);
        if self.down {
            return Err(VectorIndexError::Unavailable("down".into()));
        }
        Ok(self.hits.clone())
    }

    async fn vectors(&self, _: Uuid, ids: &[Uuid]) -> Result<Vec<(Uuid, Vec<f32>)>> {
        self.asked_vectors.lock().unwrap().extend(ids);
        if self.down {
            return Err(VectorIndexError::Unavailable("down".into()));
        }
        Ok(ids.iter().map(|id| (*id, vec![1.0; 1024])).collect())
    }

    fn collection_name(&self, _: u32) -> String {
        unimplemented!()
    }
    async fn active(&self) -> Result<Option<String>> {
        unimplemented!()
    }
    async fn collections(&self) -> Result<Vec<String>> {
        unimplemented!()
    }
    async fn create(&self, _: &str) -> Result<()> {
        unimplemented!()
    }
    async fn activate(&self, _: &str) -> Result<()> {
        unimplemented!()
    }
    async fn drop_collection(&self, _: &str) -> Result<()> {
        unimplemented!()
    }
    async fn count(&self, _: &str) -> Result<u64> {
        unimplemented!()
    }
    async fn existing(&self, _: &str, _: &[Uuid]) -> Result<HashSet<Uuid>> {
        unimplemented!()
    }
    async fn upsert(&self, _: Target<'_>, _: Vec<Point>) -> Result<()> {
        unimplemented!()
    }
    async fn delete_points(&self, _: Uuid, _: &[Uuid]) -> Result<u64> {
        unimplemented!()
    }
    async fn delete_session(&self, _: Uuid, _: Uuid) -> Result<u64> {
        unimplemented!()
    }
    async fn set_session(&self, _: &Payload) -> Result<u64> {
        unimplemented!()
    }
}
