//! The one writer of the vector index (AD-2). It takes the changes that ingest
//! queued, embeds what is new and writes it to the index, and builds the whole
//! index from the record store when there is none.
//!
//! A change is removed only after the index has it, and every write can be
//! repeated. So it may stop at any point and go on from there.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Display,
    sync::Arc,
    time::{Duration, Instant},
};

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    index_health::IndexHealth,
    index_status::{IndexState, IndexStatus},
};
use crate::ports::{
    Change, ChangeKind, ChunkKey, EmbedMode, Embedder, EmbedderError, IndexChunk, IndexFeed,
    IndexLease, Point, RecordStoreError, Target, VectorIndex, VectorIndexError,
};

/// Changes other than new chunks that are taken at a time.
const CHANGES: u32 = 100;
/// Chunks embedded at a time: about 6 s of work on an M2.
const CHUNKS: u32 = 32;
/// Chunk ids that a build looks up at a time.
const PAGE: u32 = 500;
/// Ids in one log line.
const LOGGED_IDS: usize = 32;
/// A refused chunk is tried again after at most this long.
const MAX_RETRY: Duration = Duration::from_secs(3600);

/// How long the indexer waits for what.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Between two looks at the queue.
    pub tick: Duration,
    /// This many changes are not left waiting for more,
    pub flush_count: u32,
    /// nor is one that has waited this long.
    pub flush_wait: Duration,
    /// Between two checks that the collection is still there.
    pub collection_check: Duration,
    /// Between two tries to become the indexer.
    pub lease_retry: Duration,
    /// Between two tries while the embedder is away.
    pub embedder_retry: Duration,
    /// Before the second try of a refused chunk. Doubles each time.
    pub refused_retry: Duration,
    pub build_progress: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(500),
            flush_count: 5,
            flush_wait: Duration::from_secs(5),
            collection_check: Duration::from_secs(5),
            lease_retry: Duration::from_secs(5),
            embedder_retry: Duration::from_secs(5),
            refused_retry: Duration::from_secs(60),
            build_progress: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Error)]
enum IndexerError {
    #[error(transparent)]
    Store(#[from] RecordStoreError),
    #[error(transparent)]
    Index(#[from] VectorIndexError),
    #[error(transparent)]
    Embedder(#[from] EmbedderError),
}

type Result<T, E = IndexerError> = std::result::Result<T, E>;

/// What became of some chunks.
#[derive(Default)]
struct Embedded {
    points: Vec<Point>,
    /// With the code, by chunk.
    refused: Vec<(Uuid, EmbedderError)>,
}

/// An outage of the embedder.
struct Outage {
    since: Instant,
    last_try: Instant,
    state: IndexState,
}

pub struct Indexer {
    feed: Arc<dyn IndexFeed>,
    index: Arc<dyn VectorIndex>,
    embedder: Arc<dyn Embedder>,
    health: Arc<IndexHealth>,
    status: Arc<IndexStatus>,
    timing: Timing,
    outage: Option<Outage>,
}

impl Indexer {
    pub fn new(
        feed: Arc<dyn IndexFeed>,
        index: Arc<dyn VectorIndex>,
        embedder: Arc<dyn Embedder>,
        health: Arc<IndexHealth>,
        timing: Timing,
    ) -> Self {
        Self {
            status: Arc::new(IndexStatus::new(feed.clone(), health.clone())),
            feed,
            index,
            embedder,
            health,
            timing,
            outage: None,
        }
    }

    pub fn status(&self) -> Arc<IndexStatus> {
        self.status.clone()
    }

    /// Indexes until `shutdown` is cancelled, whenever no other process does.
    pub async fn run(mut self, shutdown: CancellationToken) {
        shutdown.run_until_cancelled(self.run_forever()).await;
    }

    async fn run_forever(&mut self) {
        // So that each is logged once, not at every try.
        let (mut standby, mut store_away) = (false, false);
        loop {
            let error = match self.feed.lease().await {
                Ok(Some(mut lease)) => {
                    (standby, store_away) = (false, false);
                    tracing::info!(
                        event = "indexer_started",
                        input.lock = "acquired",
                        output.state = "started",
                        "this server fills the vector index"
                    );
                    let error = self.lead(lease.as_mut()).await;
                    self.status.set_phase(IndexState::Standby);
                    Some(error)
                }
                Ok(None) => {
                    if !std::mem::replace(&mut standby, true) {
                        tracing::info!(
                            event = "indexer_standby",
                            input.lock = "held_by_another",
                            output.state = IndexState::Standby.as_str(),
                            "another server fills the vector index"
                        );
                    }
                    None
                }
                Err(error) => Some(error),
            };
            if let Some(error) = error
                && !std::mem::replace(&mut store_away, true)
            {
                tracing::warn!(
                    event = "indexer_stopped",
                    output.state = IndexState::Standby.as_str(),
                    code = "record_store_failed",
                    error = %error,
                    "cannot read the changes: indexing stops until it can"
                );
            }
            tokio::time::sleep(self.timing.lease_retry).await;
        }
    }

    /// Works with the lease until the store fails.
    async fn lead(&mut self, lease: &mut dyn IndexLease) -> RecordStoreError {
        let mut checked: Option<Instant> = None;
        let mut failures = 0;
        loop {
            self.health.wait_until_up().await;
            let check = checked.is_none_or(|at| at.elapsed() >= self.timing.collection_check);
            let error = match self.step(lease, check).await {
                Ok(more) => {
                    failures = 0;
                    if check {
                        checked = Some(Instant::now());
                    }
                    if !more {
                        tokio::time::sleep(self.timing.tick).await;
                    }
                    continue;
                }
                Err(error) => error,
            };
            checked = None;
            match error {
                IndexerError::Store(error) => return error,
                // The outage is noted, and the next step waits for its end.
                IndexerError::Embedder(_) => {}
                IndexerError::Index(VectorIndexError::Unavailable(_)) => {
                    self.health.report_down().await;
                }
                IndexerError::Index(VectorIndexError::NotFound) => {}
                IndexerError::Index(error) => tracing::warn!(
                    event = "vector_index_failed",
                    output.retry = true,
                    code = %error,
                    "the vector index refused a request"
                ),
            }
            // An index that is up but fails must not be asked without a pause.
            tokio::time::sleep(self.timing.tick * 2_u32.pow(failures)).await;
            failures = (failures + 1).min(6);
        }
    }

    /// Returns whether there may be more to do at once.
    async fn step(&mut self, lease: &mut dyn IndexLease, check: bool) -> Result<bool> {
        if check {
            self.ensure_collection(lease).await?;
        }
        self.retry_embedder(lease).await?;
        let Timing {
            flush_count,
            flush_wait,
            ..
        } = self.timing;
        if !lease.ready(flush_count, flush_wait).await? {
            return Ok(false);
        }
        let started = Instant::now();
        let changes = self.flush_changes(lease).await?;
        let chunks = match self.outage {
            None => self.flush_chunks(lease).await?,
            Some(_) => false,
        };
        if changes || chunks {
            self.status.flush_time.observe(started.elapsed());
        }
        Ok(changes || chunks)
    }

    /// Everything but new chunks, which needs no embedder.
    async fn flush_changes(&self, lease: &mut dyn IndexLease) -> Result<bool> {
        let changes = lease.due(CHANGES).await?;
        let mut deleted: BTreeMap<Uuid, Vec<Change>> = BTreeMap::new();
        for change in &changes {
            let done = match change.kind {
                ChangeKind::ChunkDelete => {
                    deleted.entry(change.org_id).or_default().push(*change);
                    continue;
                }
                ChangeKind::SessionPurge => self.purge(change).await,
                ChangeKind::SessionState => {
                    let payload = lease.session(change.org_id, change.id).await?;
                    match payload {
                        Some(payload) => self.update(change, &payload).await,
                        // Its purge is queued.
                        None => Ok(()),
                    }
                }
                ChangeKind::ChunkUpsert => continue,
            };
            self.settle(lease, std::slice::from_ref(change), done)
                .await?;
        }
        for (org_id, changes) in deleted {
            let done = self.delete(org_id, &changes).await;
            self.settle(lease, &changes, done).await?;
        }
        Ok(!changes.is_empty())
    }

    async fn purge(&self, change: &Change) -> Result<(), VectorIndexError> {
        let started = Instant::now();
        let purged = self.index.delete_session(change.org_id, change.id).await?;
        tracing::info!(
            event = "session_purged",
            input.org_id = %change.org_id,
            input.session_id = %change.id,
            output.purged = purged,
            took_ms = millis(started),
            "points of a deleted session removed"
        );
        Ok(())
    }

    async fn update(
        &self,
        change: &Change,
        payload: &crate::domain::Payload,
    ) -> Result<(), VectorIndexError> {
        let started = Instant::now();
        let updated = self.index.set_session(payload).await?;
        tracing::info!(
            event = "session_updated",
            input.org_id = %change.org_id,
            input.session_id = %change.id,
            input.project_id = %payload.project_id,
            input.status = payload.status.as_str(),
            output.updated = updated,
            output.embed_calls = 0,
            took_ms = millis(started),
            "payload of a session replaced"
        );
        Ok(())
    }

    async fn delete(&self, org_id: Uuid, changes: &[Change]) -> Result<(), VectorIndexError> {
        let started = Instant::now();
        let ids: Vec<Uuid> = changes.iter().map(|c| c.id).collect();
        let deleted = self.index.delete_points(org_id, &ids).await?;
        tracing::info!(
            event = "points_deleted",
            input.org_id = %org_id,
            input.chunks = ids.len(),
            input.chunk_ids = logged(&ids),
            output.deleted = deleted,
            took_ms = millis(started),
            "points of deleted chunks removed"
        );
        Ok(())
    }

    /// Removes changes that the index has. Postpones those it refuses, so that
    /// they do not hold up the others.
    async fn settle(
        &self,
        lease: &mut dyn IndexLease,
        changes: &[Change],
        result: Result<(), VectorIndexError>,
    ) -> Result<()> {
        match result {
            Ok(()) => lease.done(changes).await?,
            Err(VectorIndexError::Other(code)) => {
                for change in changes {
                    let delay = self.retry_delay(change.attempts);
                    lease.postpone(change, delay).await?;
                    tracing::warn!(
                        event = "change_refused",
                        input.org_id = %change.org_id,
                        input.kind = change.kind.as_str(),
                        input.id = %change.id,
                        input.attempt = change.attempts + 1,
                        output.retry_in_s = delay.as_secs(),
                        code,
                        "the vector index refused a change"
                    );
                }
            }
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }

    fn retry_delay(&self, attempts: u32) -> Duration {
        let factor = 2_u32.pow(attempts.min(16));
        self.timing
            .refused_retry
            .saturating_mul(factor)
            .min(MAX_RETRY)
    }

    async fn flush_chunks(&mut self, lease: &mut dyn IndexLease) -> Result<bool> {
        let changes = lease.due_chunks(CHUNKS).await?;
        if changes.is_empty() {
            return Ok(false);
        }
        let started = Instant::now();
        let keys: Vec<ChunkKey> = changes.iter().map(|c| (c.org_id, c.id)).collect();
        let chunks = lease.chunks(&keys).await?;
        let done = self.embed(&chunks).await;
        let done = self.note_outage(lease, done).await?;
        let (embedded, refused) = (done.points.len(), done.refused.len());
        let upserted = self.index.upsert(Target::Active, done.points).await;
        let stored = upserted.is_ok();

        let refusals: HashMap<Uuid, &EmbedderError> =
            done.refused.iter().map(|(id, err)| (*id, err)).collect();
        let lengths: HashMap<Uuid, usize> = chunks.iter().map(|c| (c.id, chars(c))).collect();
        let (failed, rest): (Vec<Change>, Vec<Change>) =
            changes.iter().partition(|c| refusals.contains_key(&c.id));
        for change in &failed {
            let delay = self.retry_delay(change.attempts);
            lease.postpone(change, delay).await?;
            let chars = lengths.get(&change.id).copied().unwrap_or_default();
            let key = (change.org_id, change.id);
            log_refused(key, chars, change.attempts + 1, refusals[&change.id], delay);
        }
        self.settle(lease, &rest, upserted).await?;
        self.status.count_chunks(embedded, refused);
        let orgs: BTreeSet<Uuid> = changes.iter().map(|c| c.org_id).collect();
        let sessions: BTreeSet<Uuid> = chunks.iter().map(|c| c.payload.session_id).collect();
        tracing::info!(
            event = "chunks_indexed",
            input.org_ids = logged(&orgs),
            input.session_ids = logged(&sessions),
            input.chunks = changes.len(),
            input.chars = lengths.values().sum::<usize>(),
            output.embedded = embedded,
            output.upserted = if stored { embedded } else { 0 },
            output.gone = changes.len() - chunks.len(),
            output.refused = refused,
            took_ms = millis(started),
            "chunks written to the vector index"
        );
        Ok(true)
    }

    /// Makes the points. One text that is refused does not stop the others.
    async fn embed(&self, chunks: &[IndexChunk]) -> Result<Embedded, EmbedderError> {
        let mut out = Embedded::default();
        if chunks.is_empty() {
            return Ok(out);
        }
        let point = |chunk: &IndexChunk, vector| Point {
            id: chunk.id,
            vector,
            payload: chunk.payload.clone(),
        };
        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let started = Instant::now();
        let all = self.embedder.embed(&texts, &EmbedMode::Passage).await;
        match all {
            Ok(vectors) => {
                out.points = chunks
                    .iter()
                    .zip(vectors)
                    .map(|(c, v)| point(c, v))
                    .collect();
            }
            Err(EmbedderError::Rejected { .. }) => {
                for (chunk, text) in chunks.iter().zip(&texts) {
                    let text = std::slice::from_ref(text);
                    match self.embedder.embed(text, &EmbedMode::Passage).await {
                        Ok(vectors) => {
                            let vectors = vectors.into_iter();
                            out.points.extend(vectors.map(|v| point(chunk, v)));
                        }
                        Err(err @ EmbedderError::Rejected { .. }) => {
                            out.refused.push((chunk.id, err));
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            Err(err) => return Err(err),
        }
        self.status.embed_time.observe(started.elapsed());
        Ok(out)
    }

    /// Notes the start of an outage, and logs it once.
    async fn note_outage<T>(
        &mut self,
        lease: &mut dyn IndexLease,
        result: Result<T, EmbedderError>,
    ) -> Result<T> {
        let error = match result {
            Ok(done) => return Ok(done),
            Err(error) => error,
        };
        let state = match &error {
            EmbedderError::Unavailable(_) => IndexState::EmbedderUnavailable,
            _ => IndexState::EmbedderUnsupported,
        };
        let now = Instant::now();
        let before = self.outage.as_ref().map(|o| (o.since, o.state));
        self.outage = Some(Outage {
            since: before.map_or(now, |(since, _)| since),
            last_try: now,
            state,
        });
        self.status.set_embedder(Some(state));
        if before.is_none_or(|(_, old)| old != state) {
            let waiting = lease.waiting_chunks().await?;
            tracing::warn!(
                event = state.as_str(),
                input.model = self.embedder.spec().model_id,
                input.chunks = waiting,
                output.chunks = "waiting",
                code = state.as_str(),
                error = %error,
                "cannot embed: chunks wait until the embedder works"
            );
        }
        Err(error.into())
    }

    /// During an outage, tries the embedder now and then.
    async fn retry_embedder(&mut self, lease: &mut dyn IndexLease) -> Result<()> {
        let Some(outage) = &self.outage else {
            return Ok(());
        };
        if outage.last_try.elapsed() < self.timing.embedder_retry {
            return Ok(());
        }
        let since = outage.since;
        let text = ["session-store check".to_owned()];
        let result = self.embedder.embed(&text, &EmbedMode::Passage).await;
        match self.note_outage(lease, result).await {
            Ok(_) => {}
            // Changes that need no embedder go on.
            Err(IndexerError::Embedder(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
        self.outage = None;
        self.status.set_embedder(None);
        let waiting = lease.waiting_chunks().await?;
        tracing::info!(
            event = "embedder_available",
            input.model = self.embedder.spec().model_id,
            input.chunks = waiting,
            output.down_ms = millis(since),
            output.chunks = "resumed",
            "the embedder works again"
        );
        Ok(())
    }

    /// Whether `collection` is a version of the collection for this model:
    /// the same prefix, slug and dim.
    fn is_ours(&self, collection: &str) -> bool {
        is_version_of(collection, |v| self.index.collection_name(v))
    }

    /// Every version of the collection for this model, in no useful order.
    async fn own_collections(&self) -> Result<Vec<String>> {
        let mut all = self.index.collections().await?;
        all.retain(|name| self.is_ours(name));
        Ok(all)
    }

    /// Builds the index, or goes on with it, unless the active collection is
    /// the one made from this store for the current model.
    async fn ensure_collection(&mut self, lease: &mut dyn IndexLease) -> Result<()> {
        let ours = lease.collection().await?;
        let ours = ours.filter(|name| self.is_ours(name));
        if let Some(name) = &ours
            && self.index.active().await?.as_ref() == Some(name)
        {
            self.status.set_ready(name);
            return Ok(());
        }
        self.status.set_phase(IndexState::Building);
        let existing = self.own_collections().await?;
        match ours.filter(|name| existing.contains(name)) {
            Some(name) => self.build(lease, &name, true).await,
            None => {
                let last = existing.iter().filter_map(|name| version(name)).max();
                let name = self.index.collection_name(last.unwrap_or(0) + 1);
                self.index.create(&name).await?;
                lease.start_build(&name).await?;
                self.build(lease, &name, false).await
            }
        }
    }

    async fn build(
        &mut self,
        lease: &mut dyn IndexLease,
        collection: &str,
        resumed: bool,
    ) -> Result<()> {
        let started = Instant::now();
        let total = lease.chunk_count().await?;
        if resumed {
            let already_indexed = self.index.count(collection).await?;
            tracing::info!(
                event = "index_build_started",
                input.collection = collection,
                input.chunks = total,
                input.resumed = true,
                output.state = IndexState::Building.as_str(),
                output.already_indexed = already_indexed,
                "going on with the vector index"
            );
        } else {
            tracing::warn!(
                event = "index_build_started",
                input.collection = collection,
                input.chunks = total,
                input.resumed = false,
                output.state = IndexState::Building.as_str(),
                output.already_indexed = 0,
                "no vector index of this store: building it from the records"
            );
        }
        let (mut embedded, mut skipped, mut refused) = (0, 0, 0);
        let mut reported = Instant::now();
        let mut last = (Uuid::nil(), Uuid::nil());
        loop {
            let page = lease.page(last, PAGE).await?;
            let Some(end) = page.last() else {
                break;
            };
            last = *end;
            let ids: Vec<Uuid> = page.iter().map(|(_, id)| *id).collect();
            let there = self.index.existing(collection, &ids).await?;
            skipped += there.len();
            let missing = page.into_iter().filter(|(_, id)| !there.contains(id));
            let missing: Vec<ChunkKey> = missing.collect();
            for keys in missing.chunks(CHUNKS as usize) {
                let chunks = lease.chunks(keys).await?;
                let done = loop {
                    let done = self.embed(&chunks).await;
                    match self.note_outage(lease, done).await {
                        Err(IndexerError::Embedder(_)) => {}
                        done => break done?,
                    }
                    while self.outage.is_some() {
                        tokio::time::sleep(self.timing.tick).await;
                        self.retry_embedder(lease).await?;
                    }
                };
                for (id, error) in &done.refused {
                    let Some(chunk) = chunks.iter().find(|c| c.id == *id) else {
                        continue;
                    };
                    let key = (chunk.payload.org_id, *id);
                    let delay = self.retry_delay(0);
                    lease.queue_chunk(key, delay).await?;
                    log_refused(key, chars(chunk), 1, error, delay);
                }
                self.status
                    .count_chunks(done.points.len(), done.refused.len());
                embedded += done.points.len();
                refused += done.refused.len();
                let target = Target::Collection(collection);
                self.index.upsert(target, done.points).await?;
                if reported.elapsed() >= self.timing.build_progress {
                    reported = Instant::now();
                    tracing::info!(
                        event = "index_build_progress",
                        input.collection = collection,
                        input.chunks = total,
                        output.embedded = embedded,
                        output.skipped = skipped,
                        output.refused = refused,
                        took_ms = millis(started),
                        "building the vector index"
                    );
                }
            }
        }
        self.index.activate(collection).await?;
        // Another model's collections are not ours to drop (AD-20).
        let (own, others): (Vec<_>, Vec<_>) = self
            .index
            .collections()
            .await?
            .into_iter()
            .partition(|name| self.is_ours(name));
        for old in own {
            if old != collection {
                self.index.drop_collection(&old).await?;
            }
        }
        if !others.is_empty() {
            tracing::info!(
                event = "index_other_models_kept",
                input.collection = collection,
                output.collections = others.join(","),
                "left the collections of other models alone"
            );
        }
        self.status.set_ready(collection);
        tracing::info!(
            event = "index_build_finished",
            input.collection = collection,
            input.chunks = total,
            output.embedded = embedded,
            output.skipped = skipped,
            output.refused = refused,
            output.state = IndexState::Ready.as_str(),
            took_ms = millis(started),
            "the vector index is complete"
        );
        Ok(())
    }
}

fn log_refused(key: ChunkKey, chars: usize, attempt: u32, error: &EmbedderError, delay: Duration) {
    tracing::warn!(
        event = "chunk_refused",
        input.org_id = %key.0,
        input.chunk_id = %key.1,
        input.chars = chars,
        input.attempt = attempt,
        output.retry_in_s = delay.as_secs(),
        code = %error,
        "the embedder refused a chunk"
    );
}

/// The `n` in a collection name that ends in `__v<n>`.
fn version(collection: &str) -> Option<u32> {
    collection.rsplit_once("__v")?.1.parse().ok()
}

/// Whether `collection` is what `name_of` calls its own version.
pub(super) fn is_version_of(collection: &str, name_of: impl Fn(u32) -> String) -> bool {
    version(collection).is_some_and(|v| name_of(v) == collection)
}

/// What `store_meta` records when it is not a version of this model's own
/// collection: the index there was built by another model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedModel {
    /// The known model whose collection it is, if any.
    pub model_id: Option<&'static str>,
    pub collection: String,
}

/// Which model built the `recorded` collection, when it is not this one.
/// `None` without a record or when the record is a version of `own`. `known`
/// lists every model this build knows with how it names its collections.
pub fn recorded_model<F: Fn(u32) -> String>(
    recorded: Option<&str>,
    own: impl Fn(u32) -> String,
    known: impl IntoIterator<Item = (&'static str, F)>,
) -> Option<RecordedModel> {
    let recorded = recorded?;
    if is_version_of(recorded, own) {
        return None;
    }
    let model_id = known
        .into_iter()
        .find(|(_, name_of)| is_version_of(recorded, name_of))
        .map(|(model_id, _)| model_id);
    Some(RecordedModel {
        model_id,
        collection: recorded.to_owned(),
    })
}

fn chars(chunk: &IndexChunk) -> usize {
    chunk.text.chars().count()
}

fn millis(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

/// The first ids, for a log line that also has their number.
fn logged<'a, T: Display + 'a>(ids: impl IntoIterator<Item = &'a T>) -> String {
    let ids: Vec<String> = ids
        .into_iter()
        .take(LOGGED_IDS)
        .map(ToString::to_string)
        .collect();
    ids.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(slug: &'static str, dim: u16) -> impl Fn(u32) -> String {
        move |v| format!("chunk__{slug}__d{dim}__v{v}")
    }

    /// What startup decides for `recorded`, when this process runs Qwen and
    /// the build knows Qwen and `other-model`.
    fn decide(recorded: Option<&str>) -> Option<RecordedModel> {
        let known = [
            ("qwen3-embedding-0.6b", named("qwen3-embedding-0-6b", 1024)),
            ("other-model", named("other-model", 768)),
        ];
        recorded_model(recorded, named("qwen3-embedding-0-6b", 1024), known)
    }

    #[test]
    fn no_record_is_no_change() {
        assert_eq!(decide(None), None);
    }

    #[test]
    fn a_version_of_the_own_collection_is_no_change() {
        assert_eq!(decide(Some("chunk__qwen3-embedding-0-6b__d1024__v3")), None);
    }

    #[test]
    fn a_known_model_is_named() {
        let found = decide(Some("chunk__other-model__d768__v2"));
        assert_eq!(
            found,
            Some(RecordedModel {
                model_id: Some("other-model"),
                collection: "chunk__other-model__d768__v2".into(),
            })
        );
    }

    #[test]
    fn an_unknown_model_is_a_change_without_a_name() {
        for recorded in [
            "chunk__bge-m3__d1024__v1",
            "chunk__qwen3-embedding-0-6b__d768__v1",
        ] {
            let found = decide(Some(recorded));
            assert_eq!(
                found,
                Some(RecordedModel {
                    model_id: None,
                    collection: recorded.into(),
                }),
                "{recorded}"
            );
        }
    }

    #[test]
    fn versions_come_from_the_end_of_the_name() {
        assert_eq!(version("chunk__qwen3-embedding-0-6b__d1024__v12"), Some(12));
        assert_eq!(version("chunk__m__v2__d8__vx"), None);
        assert_eq!(version("chunks"), None);
    }

    #[test]
    fn only_versions_of_the_own_model_are_ours() {
        let ours = |v: u32| format!("p_chunk__qwen3-embedding-0-6b__d1024__v{v}");
        assert!(is_version_of(
            "p_chunk__qwen3-embedding-0-6b__d1024__v1",
            ours
        ));
        assert!(is_version_of(
            "p_chunk__qwen3-embedding-0-6b__d1024__v12",
            ours
        ));
        for other in [
            "p_chunk__bge-m3__d1024__v1",
            "p_chunk__openai-text-embedding-3-small__d1536__v1",
            "p_chunk__qwen3-embedding-0-6b__d768__v1",
            "q_chunk__qwen3-embedding-0-6b__d1024__v1",
            "p_chunk__qwen3-embedding-0-6b__d1024__v01",
            "p_chunk__qwen3-embedding-0-6b__d1024",
        ] {
            assert!(!is_version_of(other, ours), "{other}");
        }
    }

    #[test]
    fn a_log_line_has_at_most_32_ids() {
        let ids: Vec<Uuid> = (0..40).map(Uuid::from_u128).collect();
        assert_eq!(logged(&ids).split(',').count(), 32);
        assert_eq!(logged::<Uuid>(&[]), "");
    }
}
