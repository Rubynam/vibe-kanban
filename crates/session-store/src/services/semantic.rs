//! [`SemanticSearch`]: which chunks are about the same thing as a query, from
//! the embedder and the vector index.
//!
//! It only suggests. The index can be behind the record store, so the caller
//! looks every chunk up there. Whatever goes wrong here is a code and no error:
//! search goes on with keywords.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use uuid::Uuid;

use super::{
    index_status::{IndexState, IndexStatus},
    indexer::is_version_of,
};
use crate::{
    auth::ProjectScope,
    domain::{ModelSpec, SessionStatus},
    ports::{
        EmbedMode, Embedder, EmbedderError, Target, VectorHit, VectorIndex, VectorIndexError,
        VectorQuery,
    },
};

/// One long session can have many similar chunks, and the record store may not
/// admit some.
pub const CHUNKS_PER_SESSION: u64 = 10;

/// Measured with the one supported model; another one needs other values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SemanticSettings {
    /// Of a rank in this list, where one in the keyword list has 1.
    pub weight: f64,
    /// Cosine similarity of query and chunk.
    pub min_score: f64,
    /// Sessions found by meaning, at most.
    pub max_sessions: usize,
    /// For the embedder and the index together.
    pub deadline: Duration,
    /// Lowest similarity of a near miss, below `min_score` (AD-H8).
    pub clarify_floor: f64,
    /// Near-miss candidates a clarification names, at most.
    pub clarify_candidates: usize,
}

impl Default for SemanticSettings {
    fn default() -> Self {
        Self {
            weight: 1.0,
            min_score: 0.5,
            max_sessions: 10,
            deadline: Duration::from_millis(500),
            clarify_floor: 0.35,
            clarify_candidates: 3,
        }
    }
}

/// Why a search used keywords only.
pub type Fallback = &'static str;

pub const OFF: Fallback = "off";
const BUILDING: Fallback = "building";
const INDEX_UNAVAILABLE: Fallback = "vector_index_unavailable";
const INDEX_FAILED: Fallback = "vector_index_failed";
const COLLECTION_MISSING: Fallback = "collection_missing";
const EMBEDDER_UNAVAILABLE: Fallback = "embedder_unavailable";
const EMBEDDER_UNSUPPORTED: Fallback = "embedder_unsupported";
const QUERY_REFUSED: Fallback = "query_refused";
const DEADLINE: Fallback = "deadline";
/// The active collection was built by another model, or for another dim (AD-20).
const EMBEDDER_MISMATCH: Fallback = "embedder_mismatch";
/// The record of the active collection could not be read.
const RECORD_STORE_FAILED: Fallback = "record_store_failed";

fn index_code(err: VectorIndexError) -> Fallback {
    match err {
        VectorIndexError::Unavailable(_) => INDEX_UNAVAILABLE,
        VectorIndexError::NotFound => COLLECTION_MISSING,
        VectorIndexError::Other(_) => INDEX_FAILED,
    }
}

pub struct Similar {
    /// Best first, as far as the index knows their project and status.
    pub chunks: Vec<VectorHit>,
    /// Whether the index had everything that was committed before the search.
    pub current: bool,
}

pub struct SemanticSearch {
    embedder: Arc<dyn Embedder>,
    index: Arc<dyn VectorIndex>,
    status: Arc<IndexStatus>,
    pub settings: SemanticSettings,
    /// Since when searches use keywords only, so that it is logged once.
    down_since: Mutex<Option<Instant>>,
}

impl SemanticSearch {
    pub fn new(
        embedder: Arc<dyn Embedder>,
        index: Arc<dyn VectorIndex>,
        status: Arc<IndexStatus>,
        settings: SemanticSettings,
    ) -> Self {
        Self {
            embedder,
            index,
            status,
            settings,
            down_since: Mutex::default(),
        }
    }

    /// The most similar chunks, enough for `max_sessions` sessions: those at
    /// or above `min_score`, or the best whatever their score without one.
    /// Answers within the deadline.
    pub async fn find(
        &self,
        org_id: Uuid,
        projects: &ProjectScope,
        statuses: Option<&[SessionStatus]>,
        query: &str,
        max_sessions: usize,
        min_score: Option<f64>,
    ) -> Result<Similar, Fallback> {
        let found = match self.known_problem() {
            Some(code) => Err(code),
            None => {
                let started = Instant::now();
                let found = self.ask(org_id, projects, statuses, query, max_sessions, min_score);
                let found = tokio::time::timeout(self.settings.deadline, found).await;
                self.status.search_time.observe(started.elapsed());
                found.unwrap_or(Err(DEADLINE))
            }
        };
        self.note(org_id, found.as_ref().err().copied());
        found
    }

    /// The chunks most like those of `chunk_ids`, at or above `min_score`,
    /// best first and each once, at most enough for `max_sessions` sessions.
    /// Answers within the deadline, like [`find`](Self::find).
    pub async fn near_chunks(
        &self,
        org_id: Uuid,
        projects: &ProjectScope,
        statuses: Option<&[SessionStatus]>,
        chunk_ids: &[Uuid],
        max_sessions: usize,
    ) -> Result<Similar, Fallback> {
        let found = match self.known_problem() {
            Some(code) => Err(code),
            None => {
                let started = Instant::now();
                let found = self.ask_near(org_id, projects, statuses, chunk_ids, max_sessions);
                let found = tokio::time::timeout(self.settings.deadline, found).await;
                self.status.search_time.observe(started.elapsed());
                found.unwrap_or(Err(DEADLINE))
            }
        };
        self.note(org_id, found.as_ref().err().copied());
        found
    }

    async fn ask_near(
        &self,
        org_id: Uuid,
        projects: &ProjectScope,
        statuses: Option<&[SessionStatus]>,
        chunk_ids: &[Uuid],
        max_sessions: usize,
    ) -> Result<Similar, Fallback> {
        let current = tokio::time::timeout(self.settings.deadline / 2, self.status.has_all(org_id));
        let looked_up = async {
            let collection = self.collection().await?;
            let target = Target::Collection(&collection);
            let vectors = self.index.vectors(target, org_id, chunk_ids).await;
            Ok::<_, Fallback>((vectors.map_err(index_code)?, collection))
        };
        let (looked_up, current) = tokio::join!(looked_up, current);
        let (vectors, collection) = looked_up?;
        let target = Target::Collection(&collection);
        // A chunk without a vector yet would have added to the list.
        let current = current.unwrap_or(false) && vectors.len() == chunk_ids.len();
        let searches = vectors.into_iter().map(|(_, vector)| {
            self.index.search(
                org_id,
                VectorQuery {
                    collection: target,
                    projects,
                    statuses,
                    vector,
                    limit: max_sessions as u64 * CHUNKS_PER_SESSION,
                    min_score: Some(self.settings.min_score as f32),
                },
            )
        });
        let mut best: HashMap<Uuid, f32> = HashMap::new();
        for found in futures::future::join_all(searches).await {
            for hit in found.map_err(index_code)? {
                let score = best.entry(hit.chunk_id).or_insert(hit.score);
                *score = score.max(hit.score);
            }
        }
        let mut chunks: Vec<VectorHit> = best
            .into_iter()
            .filter(|(id, _)| !chunk_ids.contains(id))
            .map(|(chunk_id, score)| VectorHit { chunk_id, score })
            .collect();
        chunks.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then(a.chunk_id.cmp(&b.chunk_id))
        });
        Ok(Similar { chunks, current })
    }

    /// What the health check and the indexer found out, so that a search need
    /// not wait for it.
    fn known_problem(&self) -> Option<Fallback> {
        match self.status.state() {
            // In standby, another server fills the same index; `collection`
            // checks that it is one of this model's.
            IndexState::Ready | IndexState::Standby => None,
            IndexState::Off => Some(OFF),
            IndexState::Building => Some(BUILDING),
            IndexState::QdrantUnavailable => Some(INDEX_UNAVAILABLE),
            IndexState::EmbedderUnavailable => Some(EMBEDDER_UNAVAILABLE),
            IndexState::EmbedderUnsupported => Some(EMBEDDER_UNSUPPORTED),
        }
    }

    /// The active collection, if it is a version of this model's own: the
    /// same prefix, slug and dim. A search queries that name, never the
    /// alias, so what was checked is what is searched.
    ///
    /// The indexer has checked it while `Ready`. In standby the record and the
    /// alias are another process's, so both are read now.
    async fn collection(&self) -> Result<String, Fallback> {
        if let Some(name) = self.status.ready_collection() {
            return Ok(name);
        }
        // A slow record store must leave time for the rest, like `has_all`.
        let recorded = tokio::time::timeout(
            self.settings.deadline / 2,
            self.status.recorded_collection(),
        );
        let (recorded, active) = tokio::join!(recorded, self.index.active());
        let recorded = recorded.map_err(|_| ()).and_then(|r| r.map_err(|_| ()));
        let ours = |name: &Option<String>| {
            name.as_deref()
                .is_none_or(|name| is_version_of(name, |v| self.index.collection_name(v)))
        };
        // Another model's collection wins over whatever else went wrong.
        if recorded.as_ref().is_ok_and(|name| !ours(name))
            || active.as_ref().is_ok_and(|name| !ours(name))
        {
            return Err(EMBEDDER_MISMATCH);
        }
        let recorded = recorded.map_err(|_| RECORD_STORE_FAILED)?;
        let active = active.map_err(index_code)?;
        // The alias, which may be behind a rebuild of the record: it is
        // complete, and ours too.
        match (recorded, active) {
            (Some(_), Some(active)) => Ok(active),
            _ => Err(COLLECTION_MISSING),
        }
    }

    async fn ask(
        &self,
        org_id: Uuid,
        projects: &ProjectScope,
        statuses: Option<&[SessionStatus]>,
        query: &str,
        max_sessions: usize,
        min_score: Option<f64>,
    ) -> Result<Similar, Fallback> {
        let mode = query_mode(&self.embedder.spec());
        let texts = [query.to_owned()];
        // A slow record store must not cost the hits, so there is time left for
        // the index after this.
        let current = tokio::time::timeout(self.settings.deadline / 2, self.status.has_all(org_id));
        // The collection is checked while the query is embedded. Its code wins
        // over the embedder's, and a failed check need not wait for a slow
        // embedder: a query vector is never compared with another model's.
        let embedded = async {
            let check = self.collection();
            let embed = self.embedder.embed(&texts, &mode);
            tokio::pin!(check, embed);
            let (collection, vectors) = tokio::select! {
                collection = &mut check => (collection?, embed.await),
                vectors = &mut embed => (check.await?, vectors),
            };
            let vectors = vectors.map_err(|err| match err {
                EmbedderError::Unavailable(_) => EMBEDDER_UNAVAILABLE,
                EmbedderError::Rejected { .. } => QUERY_REFUSED,
                EmbedderError::Unauthorized { .. }
                | EmbedderError::WrongModel { .. }
                | EmbedderError::DimMismatch { .. }
                | EmbedderError::BadResponse(_) => EMBEDDER_UNSUPPORTED,
            })?;
            Ok::<_, Fallback>((vectors, collection))
        };
        let (embedded, current) = tokio::join!(embedded, current);
        let current = current.unwrap_or(false);
        let (vectors, collection) = embedded?;
        let query = VectorQuery {
            collection: Target::Collection(&collection),
            projects,
            statuses,
            vector: vectors.into_iter().next().ok_or(EMBEDDER_UNSUPPORTED)?,
            limit: max_sessions as u64 * CHUNKS_PER_SESSION,
            min_score: min_score.map(|s| s as f32),
        };
        let found = self.index.search(org_id, query).await;
        let chunks = found.map_err(index_code)?;
        Ok(Similar { chunks, current })
    }

    /// Counts the search, and logs where an outage starts and ends.
    fn note(&self, org_id: Uuid, fallback: Option<Fallback>) {
        self.status.count_search(fallback);
        let mut down = self.down_since.lock().unwrap();
        match fallback {
            None => {
                if let Some(since) = down.take() {
                    tracing::info!(
                        event = "semantic_search_available",
                        input.org_id = %org_id,
                        output.mode = "hybrid",
                        output.down_ms = since.elapsed().as_millis() as u64,
                        "search finds sessions by meaning again"
                    );
                }
            }
            // About that one query.
            Some(QUERY_REFUSED) => {}
            Some(code) => {
                if down.is_none() {
                    *down = Some(Instant::now());
                    tracing::warn!(
                        event = "semantic_search_unavailable",
                        input.org_id = %org_id,
                        output.mode = "keywords",
                        code,
                        "search uses keywords only until this is over"
                    );
                }
            }
        }
    }
}

/// A search is embedded with the model's own instruction, or as it is for a
/// model that takes none: never with an empty one.
fn query_mode(spec: &ModelSpec) -> EmbedMode {
    EmbedMode::Query {
        instruction: spec.query_instruction.map(Into::into),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{CloudModel, EmbedderType};

    #[test]
    fn a_query_gets_only_the_models_own_instruction() {
        let qwen = EmbedderType::default().spec();
        let want = qwen.query_instruction.map(String::from);
        assert!(want.as_deref().is_some_and(|i| !i.is_empty()));
        assert_eq!(query_mode(&qwen), EmbedMode::Query { instruction: want });
        let openai = EmbedderType::Cloud(CloudModel::OpenAiSmall).spec();
        let none = EmbedMode::Query { instruction: None };
        assert_eq!(query_mode(&openai), none);
    }
}
