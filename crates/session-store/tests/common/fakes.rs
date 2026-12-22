//! Search by meaning with an index that names the chunks a test wants, so that
//! it needs no servers.

use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::DateTime;
use session_store::{
    domain::{EmbedderType, ModelSpec, Payload, SessionStatus},
    ports::{
        Backlog, Change, ChangeKind, ChunkKey, EmbedMode, Embedder, EmbedderError, IndexChunk,
        IndexFeed, IndexLease, Point, RecordStoreError, Target, VectorHit, VectorIndex,
        VectorIndexError, VectorQuery,
    },
    services::{
        index_health::IndexHealth,
        index_status::{IndexState, IndexStatus},
        indexer::{Indexer, Timing},
        semantic::{SemanticSearch, SemanticSettings},
    },
};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

type Result<T> = std::result::Result<T, VectorIndexError>;
type StoreResult<T> = std::result::Result<T, RecordStoreError>;

/// Version `v` of the collection of the model that the fakes embed with, as
/// Qdrant names it without a prefix.
pub fn own_collection(v: u32) -> String {
    let spec = EmbedderType::default().spec();
    format!("chunk__{}__d{}__v{v}", spec.slug(), spec.dim)
}

/// Answers every query with `hits`, whatever the query allows, or fails.
pub struct Suggests {
    hits: Vec<VectorHit>,
    /// Every search fails as if Qdrant were down.
    down: bool,
    /// What the alias points at.
    pub alias: Mutex<Result<Option<String>>>,
    /// How often the alias was read.
    pub alias_reads: AtomicUsize,
    /// The limit and the minimum score of each query.
    pub asked: Mutex<Vec<(u64, Option<f32>)>>,
    /// The ids whose vectors were asked for.
    pub asked_vectors: Mutex<Vec<Uuid>>,
    /// The collection of each query and vector lookup; `"alias"` for the alias.
    pub searched: Mutex<Vec<String>>,
}

impl Default for Suggests {
    fn default() -> Self {
        Self {
            hits: Vec::new(),
            down: false,
            alias: Mutex::new(Ok(Some(own_collection(1)))),
            alias_reads: AtomicUsize::default(),
            asked: Mutex::default(),
            asked_vectors: Mutex::default(),
            searched: Mutex::default(),
        }
    }
}

impl Suggests {
    fn note(&self, target: Target<'_>) {
        let name = match target {
            Target::Active => "alias".into(),
            Target::Collection(name) => name.into(),
        };
        self.searched.lock().unwrap().push(name);
    }
}

/// Where the active collection is recorded and pointed at, for a process in
/// standby.
pub struct Recorded {
    /// `store_meta.index_collection`, or `None` if the store fails.
    pub recorded: Option<Option<String>>,
    /// What the alias points at.
    pub alias: Result<Option<String>>,
    /// The embedder cannot be reached.
    pub embedder_away: bool,
}

impl Default for Recorded {
    fn default() -> Self {
        Self {
            recorded: Some(Some(own_collection(1))),
            alias: Ok(Some(own_collection(1))),
            embedder_away: false,
        }
    }
}

/// A process in standby, or with an indexer.
pub struct Searcher {
    pub search: SemanticSearch,
    pub index: Arc<Suggests>,
    pub feed: Arc<NoChanges>,
    pub status: Arc<IndexStatus>,
    /// Stops the health check and the indexer.
    _stop: DropGuard,
}

/// Names `chunks`, best first, in standby, where the store and the alias are
/// as `records` says.
pub async fn suggest_in_standby(
    chunks: impl IntoIterator<Item = Uuid>,
    records: Recorded,
) -> Searcher {
    let feed = Arc::new(NoChanges {
        recorded: Mutex::new(records.recorded),
        ..NoChanges::default()
    });
    let index = Arc::new(Suggests {
        hits: best_first(chunks),
        alias: Mutex::new(records.alias),
        ..Suggests::default()
    });
    let shutdown = CancellationToken::new();
    let health = IndexHealth::watch(
        index.clone(),
        None,
        Duration::from_secs(60),
        shutdown.clone(),
    )
    .await;
    let status = Arc::new(IndexStatus::new(feed.clone(), health));
    let embedder = Arc::new(OneVector {
        away: records.embedder_away,
    });
    let settings = SemanticSettings::default();
    let search = SemanticSearch::new(embedder, index.clone(), status.clone(), settings);
    Searcher {
        search,
        index,
        feed,
        status,
        _stop: shutdown.drop_guard(),
    }
}

/// With an indexer that has the lease: it finds the active collection to be
/// the recorded one, its own version 1, and is `Ready`.
pub async fn suggest_when_ready(chunks: impl IntoIterator<Item = Uuid>) -> Searcher {
    with_indexer(chunks, IndexState::Ready).await
}

/// With an indexer that has the lease and builds the index, and never ends.
pub async fn suggest_while_building(chunks: impl IntoIterator<Item = Uuid>) -> Searcher {
    with_indexer(chunks, IndexState::Building).await
}

/// With an indexer that has the lease and a chunk to embed, but no embedder.
pub async fn suggest_while_embedder_away() -> Searcher {
    with_indexer([], IndexState::EmbedderUnavailable).await
}

/// Brings the index to `state`.
async fn with_indexer(chunks: impl IntoIterator<Item = Uuid>, state: IndexState) -> Searcher {
    let embedder_away = state == IndexState::EmbedderUnavailable;
    let feed = Arc::new(NoChanges {
        lease: Some(state == IndexState::Building),
        chunk_waits: embedder_away,
        ..NoChanges::default()
    });
    let index = Arc::new(Suggests {
        hits: best_first(chunks),
        ..Suggests::default()
    });
    let shutdown = CancellationToken::new();
    let health = IndexHealth::watch(
        index.clone(),
        None,
        Duration::from_secs(60),
        shutdown.clone(),
    )
    .await;
    let timing = Timing {
        tick: Duration::from_millis(10),
        // Once, for the whole test.
        collection_check: Duration::from_secs(3600),
        ..Timing::default()
    };
    let embedder = Arc::new(OneVector {
        away: embedder_away,
    });
    let indexer = Indexer::new(
        feed.clone(),
        index.clone(),
        embedder.clone(),
        health,
        timing,
    );
    let status = indexer.status();
    tokio::spawn(indexer.run(shutdown.clone()));
    for _ in 0..500 {
        if status.state() == state {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(status.state(), state);
    let settings = SemanticSettings::default();
    let search = SemanticSearch::new(embedder, index.clone(), status.clone(), settings);
    Searcher {
        search,
        index,
        feed,
        status,
        _stop: shutdown.drop_guard(),
    }
}

fn best_first(chunks: impl IntoIterator<Item = Uuid>) -> Vec<VectorHit> {
    let chunks = chunks.into_iter().enumerate();
    let hits = chunks.map(|(i, chunk_id)| VectorHit {
        chunk_id,
        score: 0.9 - i as f32 / 1000.0,
    });
    hits.collect()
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
    with_feed(index, Arc::default(), settings).await
}

async fn with_feed(
    index: Suggests,
    feed: Arc<NoChanges>,
    settings: SemanticSettings,
) -> (SemanticSearch, Arc<Suggests>) {
    let index = Arc::new(index);
    let shutdown = CancellationToken::new();
    let health = IndexHealth::watch(index.clone(), None, Duration::from_secs(60), shutdown).await;
    let status = Arc::new(IndexStatus::new(feed, health));
    let embedder = Arc::new(OneVector::default());
    let search = SemanticSearch::new(embedder, index.clone(), status, settings);
    (search, index)
}

/// A record store without changes. Its indexer lease, if it gives one, finds
/// the own version 1 recorded and has nothing to do.
pub struct NoChanges {
    /// Whether it gives a lease, and whether that lease builds.
    lease: Option<bool>,
    /// Whether its lease has one chunk to embed.
    chunk_waits: bool,
    /// Once set, the lease fails and no other is given.
    lost: Arc<AtomicBool>,
    /// `store_meta.index_collection`, as read without the lease; `None` if
    /// the store fails.
    pub recorded: Mutex<Option<Option<String>>>,
    /// How often it was read without the lease.
    pub recorded_reads: AtomicUsize,
}

impl Default for NoChanges {
    fn default() -> Self {
        Self {
            lease: None,
            chunk_waits: false,
            lost: Arc::default(),
            recorded: Mutex::new(Some(Some(own_collection(1)))),
            recorded_reads: AtomicUsize::default(),
        }
    }
}

#[async_trait]
impl IndexFeed for NoChanges {
    async fn lease(&self) -> StoreResult<Option<Box<dyn IndexLease>>> {
        if self.lost.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let lease = self.lease.map(|building| {
            let lost = self.lost.clone();
            Box::new(IdleLease {
                building,
                chunk_waits: self.chunk_waits,
                lost,
            }) as Box<dyn IndexLease>
        });
        Ok(lease)
    }

    async fn backlog(&self) -> StoreResult<Backlog> {
        Ok(Backlog::default())
    }

    async fn has_changes(&self, _: Uuid) -> StoreResult<bool> {
        Ok(false)
    }

    async fn active_collection(&self) -> StoreResult<Option<String>> {
        self.recorded_reads.fetch_add(1, Ordering::Relaxed);
        let failed = || RecordStoreError::Unavailable(anyhow::anyhow!("down"));
        self.recorded.lock().unwrap().clone().ok_or_else(failed)
    }
}

impl NoChanges {
    /// The store loses the holder of the lease, and another process gets it.
    pub fn lose_lease(&self) {
        self.lost.store(true, Ordering::Relaxed);
    }
}

/// The lease of a store whose index is complete, or of one that has none and
/// whose build never gets past counting the chunks.
struct IdleLease {
    building: bool,
    /// One chunk is due, and stays so.
    chunk_waits: bool,
    lost: Arc<AtomicBool>,
}

#[async_trait]
impl IndexLease for IdleLease {
    async fn collection(&mut self) -> StoreResult<Option<String>> {
        Ok((!self.building).then(|| own_collection(1)))
    }
    async fn ready(&mut self, _: u32, _: Duration) -> StoreResult<bool> {
        if self.lost.load(Ordering::Relaxed) {
            return Err(RecordStoreError::Unavailable(anyhow::anyhow!("lost")));
        }
        Ok(self.chunk_waits)
    }
    async fn start_build(&mut self, _: &str) -> StoreResult<()> {
        Ok(())
    }
    async fn chunk_count(&mut self) -> StoreResult<u64> {
        std::future::pending().await
    }
    async fn waiting_chunks(&mut self) -> StoreResult<u64> {
        Ok(self.chunk_waits.into())
    }
    async fn page(&mut self, _: ChunkKey, _: u32) -> StoreResult<Vec<ChunkKey>> {
        unimplemented!()
    }
    async fn due(&mut self, _: u32) -> StoreResult<Vec<Change>> {
        Ok(Vec::new())
    }
    async fn due_chunks(&mut self, _: u32) -> StoreResult<Vec<Change>> {
        Ok(vec![Change {
            org_id: Uuid::nil(),
            kind: ChangeKind::ChunkUpsert,
            id: Uuid::nil(),
            seq: 1,
            attempts: 0,
        }])
    }
    async fn session(&mut self, _: Uuid, _: Uuid) -> StoreResult<Option<Payload>> {
        unimplemented!()
    }
    async fn chunks(&mut self, _: &[ChunkKey]) -> StoreResult<Vec<IndexChunk>> {
        let (id, status, at) = (Uuid::nil(), SessionStatus::Done, DateTime::UNIX_EPOCH);
        Ok(vec![IndexChunk {
            id,
            text: "waits".into(),
            payload: Payload::chunk(id, id, id, status, "CLAUDE_CODE", None, at),
        }])
    }
    async fn done(&mut self, _: &[Change]) -> StoreResult<()> {
        unimplemented!()
    }
    async fn postpone(&mut self, _: &Change, _: Duration) -> StoreResult<()> {
        unimplemented!()
    }
    async fn queue_chunk(&mut self, _: ChunkKey, _: Duration) -> StoreResult<()> {
        unimplemented!()
    }
}

#[derive(Default)]
struct OneVector {
    away: bool,
}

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
        if self.away {
            return Err(EmbedderError::Unavailable("cannot connect"));
        }
        assert!(matches!(mode, EmbedMode::Query { instruction: Some(i) } if !i.is_empty()));
        Ok(vec![vec![1.0; 1024]; texts.len()])
    }
}

#[async_trait]
impl VectorIndex for Suggests {
    async fn check(&self) -> Result<()> {
        Ok(())
    }

    async fn search(&self, _: Uuid, query: VectorQuery<'_>) -> Result<Vec<VectorHit>> {
        self.note(query.collection);
        let asked = (query.limit, query.min_score);
        self.asked.lock().unwrap().push(asked);
        if self.down {
            return Err(VectorIndexError::Unavailable("down".into()));
        }
        Ok(self.hits.clone())
    }

    async fn vectors(
        &self,
        target: Target<'_>,
        _: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, Vec<f32>)>> {
        self.note(target);
        self.asked_vectors.lock().unwrap().extend(ids);
        if self.down {
            return Err(VectorIndexError::Unavailable("down".into()));
        }
        Ok(ids.iter().map(|id| (*id, vec![1.0; 1024])).collect())
    }

    fn collection_name(&self, version: u32) -> String {
        own_collection(version)
    }
    async fn active(&self) -> Result<Option<String>> {
        self.alias_reads.fetch_add(1, Ordering::Relaxed);
        self.alias.lock().unwrap().clone()
    }
    async fn collections(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    async fn create(&self, _: &str) -> Result<()> {
        Ok(())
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
