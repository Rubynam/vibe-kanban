//! [`Search`]: the one [`SessionQuery`], over the record store.
//!
//! Search fuses three ranked lists (AD-11): sessions with the query's words,
//! sessions that share words with the best of those, and sessions about the same
//! thing. The last one needs the vector index and has a deadline; without it,
//! the other two are the answer. The store filters by scope and retention, so
//! hidden sessions never reach the code here.
//!
//! The index answers which sessions match; their texts are loaded after that,
//! for the few that are needed. A session that was deleted, hidden or given
//! another status in between is left out.

use std::{
    cmp::{Ordering, Reverse, min_by_key},
    collections::{BTreeMap, HashMap, HashSet},
    hash::Hash,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use lru::LruCache;
use uuid::Uuid;

use crate::{
    auth::ProjectScope,
    domain::{Retention, SessionStatus, key_ranges, mentions, query_keys},
    ports::{
        ChunkLocation, ChunkMention, KeywordLookup, RecordStore, RecordStoreError, SessionFilter,
        SessionView, TurnRecord,
    },
    services::{
        metrics::LatencyHistogram,
        query::{
            Clarification, ClarifyReason, ContentSource, GetRequest, HitContent, ListPage,
            ListRequest, NearMiss, Position, QueryError, QueryScope, RelatedPage, RelatedRequest,
            SEARCH_DEPTH_CAP, SearchHit, SearchPage, SearchRequest, SessionDetail, SessionQuery,
            SessionSummary, TurnView,
        },
        semantic::{self, Fallback, SemanticSearch},
    },
};

type Result<T> = std::result::Result<T, QueryError>;

pub const DEFAULT_RRF_K: u16 = 60;
const LEXICAL_WEIGHT: f64 = 1.0;
/// How many chunks the graph branch takes its words from.
const SEED_CHUNKS: usize = 5;
/// A word in more visible chunks than the cap is too common to follow. The
/// cap grows with the org, from this (AD-H16).
const GRAPH_MIN_CAP: usize = 200;
/// One shared word is often chance.
const GRAPH_MIN_KEYS: usize = 2;
const GRAPH_MAX_HITS: usize = 20;
/// Graph sessions kept before direct ones and other statuses are dropped.
const GRAPH_KEPT: usize = 500;
/// How fast repeating a word stops adding to the score (BM25's k1).
const SATURATION: f64 = 1.2;
const MAX_TRANSITIONS: usize = 10;
/// Longest prompt or answer a hit carries whole, in chars (AD-H6). A longer
/// one is cut to the chunk, which must fit too.
const CONTENT_MAX_CHARS: usize = 2000;
const _: () = assert!(crate::domain::CHUNK_CHAR_BUDGET <= CONTENT_MAX_CHARS);
/// `degraded_reason` of a search by words only, for a query without any.
pub const NO_KEYWORDS: &str = "no_keywords";
/// At most two clarifying questions per need (AD-H9).
pub const CLARIFY_ROUND_MAX: u8 = 2;

/// How the graph branch of MCP search and `related` works (AD-H14–AD-H17).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GraphSettings {
    /// Best semantic sessions whose words the graph follows too.
    pub semantic_seeds: usize,
    /// A word is followed while at most this share of the visible chunks has it.
    pub max_share: f64,
    /// ... but never when more than this many have it.
    pub max_chunks_ceil: usize,
    /// How long a graph list is kept. Zero keeps none.
    pub cache_ttl: Duration,
    /// Graph lists kept, at most. Zero keeps none.
    pub cache_entries: usize,
}

impl Default for GraphSettings {
    fn default() -> Self {
        Self {
            semantic_seeds: 3,
            max_share: 0.01,
            max_chunks_ceil: 2000,
            cache_ttl: Duration::from_secs(300),
            cache_entries: 10_000,
        }
    }
}

/// The projects of a scope, for a cache key.
type ProjectsKey = Option<Vec<Uuid>>;

fn projects_key(projects: &ProjectScope) -> ProjectsKey {
    match projects {
        ProjectScope::All => None,
        ProjectScope::Only(ids) => {
            let mut ids: Vec<Uuid> = ids.iter().copied().collect();
            ids.sort_unstable();
            Some(ids)
        }
    }
}

/// What a graph list follows from: the same key, the same list (AD-H17).
/// Status is applied after the cache, so it is not part of it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GraphKey {
    org_id: Uuid,
    projects: ProjectsKey,
    keys: Vec<String>,
    /// The semantic seeds and their best chunks, which come from the query's
    /// vector.
    semantic: Vec<(Uuid, ChunkRef)>,
    revision: u64,
}

/// An LRU whose entries also expire. Each replica has its own: a miss only
/// recomputes the same value.
struct Expiring<K: Hash + Eq, V> {
    ttl: Duration,
    entries: Option<Mutex<LruCache<K, (Instant, V)>>>,
}

impl<K: Hash + Eq, V: Clone> Expiring<K, V> {
    fn new(ttl: Duration, entries: usize) -> Self {
        let entries = NonZeroUsize::new(entries)
            .filter(|_| !ttl.is_zero())
            .map(|n| Mutex::new(LruCache::new(n)));
        Self { ttl, entries }
    }

    fn get(&self, key: &K) -> Option<V> {
        let mut entries = self.entries.as_ref()?.lock().unwrap();
        match entries.get(key) {
            Some((at, value)) if at.elapsed() < self.ttl => Some(value.clone()),
            Some(_) => {
                entries.pop(key);
                None
            }
            None => None,
        }
    }

    fn put(&self, key: K, value: V) {
        if let Some(entries) = &self.entries {
            entries.lock().unwrap().put(key, (Instant::now(), value));
        }
    }

    fn is_on(&self) -> bool {
        self.entries.is_some()
    }
}

pub struct Search {
    store: Arc<dyn RecordStore>,
    retention: Arc<dyn Retention>,
    latency: Arc<LatencyHistogram>,
    rrf_k: f64,
    /// `None` to search by keyword only.
    semantic: Option<SemanticSearch>,
    graph: GraphSettings,
    graph_lists: Expiring<GraphKey, Arc<Ranking>>,
    /// Visible chunks per org and projects, for a minute (AD-H16).
    chunk_counts: Expiring<(Uuid, ProjectsKey), u64>,
}

impl Search {
    pub fn new(store: Arc<dyn RecordStore>, retention: Arc<dyn Retention>) -> Self {
        Self {
            store,
            retention,
            latency: Arc::default(),
            rrf_k: DEFAULT_RRF_K.into(),
            semantic: None,
            graph: GraphSettings::default(),
            graph_lists: graph_lists(GraphSettings::default()),
            chunk_counts: chunk_counts(),
        }
    }

    pub fn with_graph(mut self, graph: GraphSettings) -> Self {
        self.graph = graph;
        self.graph_lists = graph_lists(graph);
        self
    }

    /// Records in `latency` how long each search takes, over REST and MCP.
    pub fn with_latency(mut self, latency: Arc<LatencyHistogram>) -> Self {
        self.latency = latency;
        self
    }

    /// The `k` of `weight / (k + rank)`, the points a session gets for its rank
    /// in a list.
    pub fn with_rrf_k(mut self, k: u16) -> Self {
        self.rrf_k = k.into();
        self
    }

    pub fn with_semantic(mut self, semantic: Option<SemanticSearch>) -> Self {
        self.semantic = semantic;
        self
    }

    /// `SESSION_STORE_SEMANTIC_MIN_SCORE`, or its default with search by
    /// meaning off.
    fn threshold(&self) -> f64 {
        let settings = self.semantic.as_ref().map(|s| s.settings);
        settings.unwrap_or_default().min_score
    }

    fn filter(&self, projects: &ProjectScope) -> SessionFilter {
        SessionFilter {
            projects: projects.clone(),
            retention: self.retention.clone(),
        }
    }

    /// `AuthContext::narrow` cannot tell whether a project is in the org.
    async fn check_project(&self, scope: &QueryScope) -> Result<()> {
        if let (ProjectScope::All, ProjectScope::Only(ids)) =
            (&scope.token_projects, &scope.projects)
        {
            for id in ids {
                if self.store.project(scope.org_id, *id).await?.is_none() {
                    return Err(QueryError::ForbiddenScope);
                }
            }
        }
        Ok(())
    }

    async fn visible_session(
        &self,
        org_id: Uuid,
        id: Uuid,
        projects: &ProjectScope,
    ) -> Result<Arc<SessionView>> {
        self.store
            .session(org_id, id)
            .await?
            .filter(|s| self.filter(projects).admits(&s.record))
            .ok_or(QueryError::NotFound)
    }

    /// Adds to `views` those of `ids` that it lacks and `filter` admits.
    async fn load(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        ids: impl Iterator<Item = Uuid>,
        views: &mut Views,
    ) -> Result<()> {
        let missing: HashSet<Uuid> = ids.filter(|id| !views.contains_key(id)).collect();
        if !missing.is_empty() {
            let missing: Vec<Uuid> = missing.into_iter().collect();
            views.extend(self.store.sessions(org_id, &missing, filter).await?);
        }
        Ok(())
    }

    /// The graph branch: sessions that share words with `seeds`, apart from
    /// `skip`. The sessions of the seeds are among them. `source` is the session
    /// the seeds are from, if it is one; `filter` need not admit it.
    async fn follow(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        seeds: &[&str],
        skip: &[String],
        source: Option<Uuid>,
    ) -> Result<Ranking> {
        let cap = self.graph_cap(org_id, filter).await?;
        let mut seen: HashSet<String> = skip.iter().cloned().collect();
        let keys: Vec<String> = seeds
            .iter()
            .flat_map(|text| mentions(text))
            .map(|m| m.key)
            // "test test" says no more than "test", but would count as a second key.
            .filter(|key| key.split_once(' ').is_none_or(|(a, b)| a != b))
            .filter(|key| seen.insert(key.clone()))
            .collect();
        let mut lookup = self
            .store
            .lookup_keywords(org_id, &keys, filter, Some(cap))
            .await?;
        // A word of one session links it to nothing.
        lookup.keywords.retain(|k| {
            let one = source.unwrap_or(k.chunks[0].session_id);
            k.chunks.iter().any(|c| c.session_id != one)
        });
        let mut ranking = Ranking::new(lookup);
        ranking.sessions.retain(|s| s.keys >= GRAPH_MIN_KEYS);
        Ok(ranking)
    }

    /// How many visible chunks a key may be in to be followed (AD-H16).
    async fn graph_cap(&self, org_id: Uuid, filter: &SessionFilter) -> Result<usize> {
        // Only roughly right is needed: keyed by revision, a busy org would
        // count on every search.
        let key = (org_id, projects_key(&filter.projects));
        let visible = match self.chunk_counts.get(&key) {
            Some(n) => n,
            None => {
                let n = self.store.visible_chunks(org_id, filter).await?;
                self.chunk_counts.put(key, n);
                n
            }
        };
        let share = (self.graph.max_share * visible as f64).ceil() as usize;
        let ceil = self.graph.max_chunks_ceil.max(GRAPH_MIN_CAP);
        Ok(share.clamp(GRAPH_MIN_CAP, ceil))
    }

    /// The sessions with one of `keys`, whatever their status.
    async fn by_words(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        keys: &[String],
    ) -> Result<Ranking> {
        if keys.is_empty() {
            return Ok(Ranking::default());
        }
        let found = self.store.lookup_keywords(org_id, keys, filter, None);
        Ok(Ranking::new(found.await?))
    }

    /// The graph list (AD-H14): sessions that share words with the best of
    /// both direct lists, but are in neither. `lexical` has every status: a
    /// session with another status is still a good seed. Puts the seeds'
    /// sessions in `views`.
    #[allow(clippy::too_many_arguments)]
    async fn graph(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        keys: &[String],
        lexical: &Ranking,
        meaning: &Meaning,
        status: Option<&[SessionStatus]>,
        revision: u64,
        views: &mut Views,
    ) -> Result<(Ranking, &'static str)> {
        let semantic = meaning.sessions.iter().take(self.graph.semantic_seeds);
        let seeds: Vec<&Ranked> = lexical
            .sessions
            .iter()
            .take(SEED_CHUNKS)
            .chain(semantic)
            .collect();
        if seeds.is_empty() {
            return Ok((Ranking::default(), "none"));
        }
        let key = GraphKey {
            org_id,
            projects: projects_key(&filter.projects),
            keys: keys.to_vec(),
            semantic: meaning
                .sessions
                .iter()
                .take(self.graph.semantic_seeds)
                .map(|s| (s.session_id, s.best))
                .collect(),
            revision,
        };
        let (mut graph, cache) = match self.graph_lists.get(&key) {
            Some(graph) => (Ranking::clone(&graph), "hit"),
            None => {
                let ids = seeds.iter().map(|s| s.session_id);
                self.load(org_id, filter, ids, views).await?;
                let mut texts: Vec<&str> = Vec::new();
                for seed in &seeds {
                    let text = views.get(&seed.session_id).and_then(|v| text(v, seed.best));
                    // A session found both ways seeds once.
                    if let Some(text) = text.filter(|t| !texts.contains(t)) {
                        texts.push(text);
                    }
                }
                let mut graph = self.follow(org_id, filter, &texts, keys, None).await?;
                // Bounds what an entry holds; a miss keeps the same, so a hit
                // gives the same list.
                graph.sessions.truncate(GRAPH_KEPT);
                graph.prune();
                let cache = match self.graph_lists.is_on() {
                    true => "miss",
                    false => "off",
                };
                self.graph_lists.put(key, Arc::new(graph.clone()));
                (graph, cache)
            }
        };
        // Direct matches keep their order: graph points would lift those that
        // share words with others above better ones that do not.
        let similar: HashSet<Uuid> = meaning.sessions.iter().map(|s| s.session_id).collect();
        graph.sessions.retain(|s| {
            !lexical.lookup.sessions.contains_key(&s.session_id) && !similar.contains(&s.session_id)
        });
        graph.keep_status(status);
        graph.sessions.truncate(GRAPH_MAX_HITS);
        Ok((graph, cache))
    }

    /// The sessions about the same thing as the query, with `status` in place
    /// of the request's. The vector index names chunks; the store decides
    /// which of them count, and where they are. A request that may need a
    /// clarification also gets the near misses, so it asks the index for the
    /// best chunks whatever their score.
    async fn by_meaning(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        req: &SearchRequest,
        status: Option<&[SessionStatus]>,
    ) -> Result<Meaning> {
        let Some(semantic) = &self.semantic else {
            // Nothing is missing that could come later.
            return Ok(Meaning {
                complete: true,
                ..Meaning::fallback(semantic::OFF)
            });
        };
        let settings = &semantic.settings;
        let depth = req.semantic_depth.unwrap_or(settings.max_sessions);
        // Only page 1 may need a clarification.
        let near_misses = req.clarify_round.is_some() && req.page.cursor.is_none();
        let min_score = (!near_misses).then_some(settings.min_score);
        let found = semantic.find(
            org_id,
            &filter.projects,
            status,
            &req.query,
            depth,
            min_score,
        );
        let found = match found.await {
            Ok(found) => found,
            Err(code) => return Ok(Meaning::fallback(code)),
        };
        let complete = found.current;
        let mut found = found.chunks;
        if found.is_empty() {
            return Ok(Meaning {
                complete,
                ..Meaning::default()
            });
        }
        // Best first, whatever order the index gave them in.
        found.sort_by(|a, b| by_score((a.score.into(), a.chunk_id), (b.score.into(), b.chunk_id)));
        let ids: Vec<Uuid> = found.iter().map(|hit| hit.chunk_id).collect();
        let places = self.store.locate_chunks(org_id, &ids, filter, status);
        let places: HashMap<Uuid, ChunkLocation> =
            places.await?.into_iter().map(|p| (p.chunk_id, p)).collect();
        let mut seen = HashSet::new();
        // The first chunk of a session is its best.
        let mut ranked: Vec<Ranked> = found
            .iter()
            .filter_map(|hit| Some((places.get(&hit.chunk_id)?, hit.score)))
            .filter(|(place, _)| seen.insert(place.session_id))
            .map(|(place, score)| Ranked {
                session_id: place.session_id,
                best: (place.turn_id, place.part),
                score: score.into(),
                keys: 0,
            })
            .collect();
        // Equal similarities by session id, also at the cut.
        ranked.sort_by(|a, b| by_score((a.score, a.session_id), (b.score, b.session_id)));
        let best = ranked.first().map(|s| s.score);
        // In f32, as the index compares: 0.7 as an f32 is below 0.7 as an f64.
        let passes = |s: &Ranked| s.score as f32 >= settings.min_score as f32;
        let (mut sessions, below): (Vec<Ranked>, Vec<Ranked>) =
            ranked.into_iter().partition(passes);
        sessions.truncate(depth);
        let mut near = Vec::new();
        if near_misses {
            let floor = settings.clarify_floor as f32;
            near = below
                .into_iter()
                .filter(|s| s.score as f32 >= floor)
                .collect();
        }
        Ok(Meaning {
            sessions,
            near,
            best,
            candidates: found.len(),
            dropped: found.len() - places.len(),
            fallback: None,
            complete,
        })
    }

    /// The sessions about the same thing as `chunk_ids`, those of `source`,
    /// best first (AD-H15). Without the index, none, and not complete.
    async fn near(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
        chunk_ids: &[Uuid],
        source: Uuid,
        (limit, room): (usize, usize),
    ) -> Result<Meaning> {
        let Some(semantic) = &self.semantic else {
            return Ok(Meaning {
                complete: true,
                ..Meaning::fallback(semantic::OFF)
            });
        };
        if chunk_ids.is_empty() {
            return Ok(Meaning {
                complete: true,
                ..Meaning::default()
            });
        }
        let found = semantic.near_chunks(org_id, &filter.projects, status, chunk_ids, room);
        let found = match found.await {
            Ok(found) => found,
            Err(code) => return Ok(Meaning::fallback(code)),
        };
        let ids: Vec<Uuid> = found.chunks.iter().map(|hit| hit.chunk_id).collect();
        let places = self.store.locate_chunks(org_id, &ids, filter, status);
        let places: HashMap<Uuid, ChunkLocation> =
            places.await?.into_iter().map(|p| (p.chunk_id, p)).collect();
        let mut seen = HashSet::from([source]);
        let mut sessions: Vec<Ranked> = found
            .chunks
            .iter()
            .filter_map(|hit| Some((places.get(&hit.chunk_id)?, hit.score)))
            .filter(|(place, _)| seen.insert(place.session_id))
            .map(|(place, score)| Ranked {
                session_id: place.session_id,
                best: (place.turn_id, place.part),
                score: score.into(),
                keys: 0,
            })
            .collect();
        sessions.sort_by(|a, b| by_score((a.score, a.session_id), (b.score, b.session_id)));
        sessions.truncate(limit);
        Ok(Meaning {
            sessions,
            candidates: found.chunks.len(),
            dropped: found.chunks.len() - places.len(),
            complete: found.current,
            ..Meaning::default()
        })
    }

    /// Why page 1 found nothing, and what to ask (AD-H7, AD-H8, AD-H9).
    #[allow(clippy::too_many_arguments)]
    async fn clarify(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        req: &SearchRequest,
        keys: &[String],
        lexical: &Ranking,
        meaning: &Meaning,
        views: &mut Views,
    ) -> Result<Clarification> {
        let lists = req.lists;
        let mut found = Clarification {
            reason: ClarifyReason::NoMatch,
            best_similarity: meaning.best,
            candidates: Vec::new(),
            status_counts: None,
        };
        if req.clarify_round.unwrap_or(0) >= CLARIFY_ROUND_MAX {
            found.reason = ClarifyReason::GiveUp;
            return Ok(found);
        }
        if let Some(wanted) = &req.status {
            let removed = self
                .removed_by_status(org_id, filter, req, wanted, lexical, meaning)
                .await?;
            if !removed.is_empty() {
                found.reason = ClarifyReason::FilteredOut;
                found.status_counts = Some(removed);
                return Ok(found);
            }
        }
        let max = self
            .semantic
            .as_ref()
            .map_or(0, |s| s.settings.clarify_candidates);
        if max > 0 && !meaning.near.is_empty() {
            let ids = meaning.near.iter().map(|s| s.session_id);
            self.load(org_id, filter, ids, views).await?;
            found.candidates = meaning
                .near
                .iter()
                .filter_map(|s| {
                    let view = views.get(&s.session_id)?;
                    Some(NearMiss {
                        session_id: s.session_id,
                        name: view.record.name.clone(),
                        similarity: s.score,
                        text: text(view, s.best)?.to_owned(),
                    })
                })
                // Cut here: some may have had no text left.
                .take(max)
                .collect();
        }
        found.reason = if !found.candidates.is_empty() {
            ClarifyReason::NearMiss
        } else if lists.lexical
            && lists.semantic
            // Turned off is no outage.
            && meaning.fallback.is_some_and(|code| code != semantic::OFF)
        {
            ClarifyReason::SemanticDegraded
        } else if !lists.lexical {
            // Paraphrase embeds the whole query: its keys say nothing.
            ClarifyReason::NoMatch
        } else if keys.is_empty() {
            ClarifyReason::NoKeywords
        } else if keys.len() == 1 {
            ClarifyReason::TooShort
        } else {
            ClarifyReason::NoMatch
        };
        Ok(found)
    }

    /// Sessions that match but have another status than `wanted`, per status:
    /// those with a query word, and those passing the threshold.
    async fn removed_by_status(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        req: &SearchRequest,
        wanted: &[SessionStatus],
        lexical: &Ranking,
        meaning: &Meaning,
    ) -> Result<BTreeMap<SessionStatus, u32>> {
        // The lookup holds every status in scope; the filter only applies after it.
        let mut statuses = match req.lists.lexical {
            true => lexical.lookup.sessions.clone(),
            false => HashMap::new(),
        };
        if req.lists.semantic && meaning.fallback.is_none() {
            let any = SearchRequest {
                clarify_round: None,
                ..req.clone()
            };
            let similar = self.by_meaning(org_id, filter, &any, None).await?;
            let ids: Vec<Uuid> = similar.sessions.iter().map(|s| s.session_id).collect();
            if !ids.is_empty() {
                for view in self
                    .store
                    .sessions(org_id, &ids, filter)
                    .await?
                    .into_values()
                {
                    statuses.insert(view.record.id(), view.record.payload.status);
                }
            }
        }
        let mut counts = BTreeMap::new();
        for status in statuses.into_values().filter(|s| !wanted.contains(s)) {
            *counts.entry(status).or_default() += 1;
        }
        Ok(counts)
    }

    async fn search_now(
        &self,
        scope: &QueryScope,
        req: &SearchRequest,
        keys: &[String],
    ) -> Result<Found> {
        self.check_project(scope).await?;
        let offset = match req.page.cursor {
            None => 0,
            Some(Position::Offset(n)) => usize::from(n),
            Some(Position::Keyset { .. }) => return Err(wrong_cursor()),
        };
        let filter = self.filter(&scope.projects);
        let status = req.status.as_deref();
        let lists = req.lists;
        let mut views = Views::new();
        let words = async {
            if !lists.lexical {
                return Ok(Ranking::default());
            }
            self.by_words(scope.org_id, &filter, keys).await
        };
        let meaning = async {
            if !lists.semantic {
                // Not asked for, so nothing is missing.
                return Ok(Meaning {
                    complete: true,
                    ..Meaning::default()
                });
            }
            self.by_meaning(scope.org_id, &filter, req, status).await
        };
        // Before the lists: a later write must not label older seeds (AD-H17).
        let revision = match lists.graph {
            true => Some(self.store.revision(scope.org_id).await?),
            false => None,
        };
        let (mut lexical, meaning) = tokio::try_join!(words, meaning)?;
        if !lists.lexical
            && let Some(code) = meaning.fallback
        {
            // Words would answer something else than was asked for (AD-H4).
            return Err(QueryError::SemanticUnavailable(code));
        }
        // After both direct lists, so that meaning seeds it too (AD-H14).
        let (graph, graph_cache) = match revision {
            Some(revision) => {
                let (lexical, meaning) = (&lexical, &meaning);
                self.graph(
                    scope.org_id,
                    &filter,
                    keys,
                    lexical,
                    meaning,
                    status,
                    revision,
                    &mut views,
                )
                .await?
            }
            None => (Ranking::default(), "none"),
        };
        lexical.keep_status(status);

        let weight = match &self.semantic {
            // Alone, the list keeps its order whatever its weight.
            Some(_) if !lists.lexical => LEXICAL_WEIGHT,
            Some(semantic) => semantic.settings.weight,
            None => 0.0,
        };
        let mut fused = fuse(
            self.rrf_k,
            &[
                (&lexical.sessions, LEXICAL_WEIGHT),
                (&graph.sessions, graph_weight(self.rrf_k)),
                (&meaning.sessions, weight),
            ],
        );
        fused.truncate(usize::from(SEARCH_DEPTH_CAP));
        let end = offset + usize::from(req.page.limit);
        let page = fused.get(offset..end.min(fused.len())).unwrap_or_default();
        let ids = page.iter().map(|(id, _)| *id);
        self.load(scope.org_id, &filter, ids, &mut views).await?;
        let clarification = match req.clarify_round {
            // Graph links are no answer either, but REST runs no graph.
            Some(_) if offset == 0 && fused.is_empty() => Some(
                self.clarify(
                    scope.org_id,
                    &filter,
                    req,
                    keys,
                    &lexical,
                    &meaning,
                    &mut views,
                )
                .await?,
            ),
            _ => None,
        };
        keep_status(&mut views, status);
        Ok(Found {
            page: SearchPage {
                hits: hits(page, &[&lexical, &graph], &meaning.sessions, &views),
                next: (end < fused.len()).then_some(Position::Offset(end as u16)),
                complete: meaning.complete,
                degraded_reason: if lists.semantic {
                    meaning.fallback
                } else {
                    keys.is_empty().then_some(NO_KEYWORDS)
                },
                threshold: self.threshold(),
                clarification,
            },
            lexical: lexical.sessions.len(),
            graph: graph.sessions.len(),
            graph_cache,
            meaning,
        })
    }
}

/// What the semantic branch found.
#[derive(Default)]
struct Meaning {
    /// Best first, each at or above the threshold.
    sessions: Vec<Ranked>,
    /// Best first, below the threshold but not the floor. Only when a
    /// clarification may be needed.
    near: Vec<Ranked>,
    /// The best similarity of an admitted chunk, whatever its score.
    best: Option<f64>,
    /// Chunks the index named.
    candidates: usize,
    /// How many of them the store did not admit.
    dropped: usize,
    fallback: Option<Fallback>,
    /// See [`SearchPage::complete`].
    complete: bool,
}

impl Meaning {
    fn fallback(code: Fallback) -> Self {
        Self {
            fallback: Some(code),
            ..Self::default()
        }
    }
}

/// A page, and how it came about.
struct Found {
    page: SearchPage,
    lexical: usize,
    graph: usize,
    /// hit, miss, off (no cache), or none (no graph run).
    graph_cache: &'static str,
    meaning: Meaning,
}

/// Logs the search and its outcome, but neither the query nor any text.
fn log(
    scope: &QueryScope,
    req: &SearchRequest,
    keys: usize,
    found: &Result<Found>,
    took: Duration,
) {
    let projects = match &scope.projects {
        ProjectScope::All => "all".to_owned(),
        ProjectScope::Only(ids) => ids.len().to_string(),
    };
    let statuses = match &req.status {
        None => "any".to_owned(),
        Some(all) => {
            let names: Vec<&str> = all.iter().map(|s| s.as_str()).collect();
            names.join(",")
        }
    };
    let offset = match req.page.cursor {
        Some(Position::Offset(n)) => n,
        _ => 0,
    };
    let took_ms = took.as_millis() as u64;
    match found {
        Ok(found) => {
            let fallback = found.meaning.fallback;
            tracing::info!(
                event = "search_finished",
                input.org_id = %scope.org_id,
                input.projects = projects,
                input.statuses = statuses,
                input.query_chars = req.query.chars().count(),
                input.query_keys = keys,
                input.limit = req.page.limit,
                input.offset = offset,
                input.lists = req.lists.name(),
                output.lexical = found.lexical,
                output.graph = found.graph,
                output.graph_cache = found.graph_cache,
                output.semantic = found.meaning.sessions.len(),
                output.candidates = found.meaning.candidates,
                output.dropped = found.meaning.dropped,
                output.hits = found.page.hits.len(),
                output.more = found.page.next.is_some(),
                output.complete = found.page.complete,
                output.mode = if fallback.is_none() { "hybrid" } else { "keywords" },
                output.clarify = found.page.clarification.as_ref().map(|c| c.reason.as_str()),
                code = fallback,
                took_ms,
                "search answered"
            );
        }
        Err(err) => {
            let code = match err {
                QueryError::InvalidArgument { .. } => "invalid_argument",
                QueryError::ForbiddenScope => "forbidden_scope",
                QueryError::NotFound => "not_found",
                QueryError::Unavailable(_) => "unavailable",
                QueryError::SemanticUnavailable(_) => "semantic_unavailable",
                QueryError::Internal(_) => "internal",
            };
            tracing::warn!(
                event = "search_failed",
                input.org_id = %scope.org_id,
                input.projects = projects,
                input.statuses = statuses,
                input.query_chars = req.query.chars().count(),
                input.query_keys = keys,
                input.limit = req.page.limit,
                input.offset = offset,
                input.lists = req.lists.name(),
                code,
                took_ms,
                "search gave no answer"
            );
        }
    }
}

#[async_trait]
impl SessionQuery for Search {
    async fn search(&self, scope: &QueryScope, req: SearchRequest) -> Result<SearchPage> {
        let start = Instant::now();
        let keys = query_keys(&req.query);
        let found = self.search_now(scope, &req, &keys).await;
        let took = start.elapsed();
        self.latency.observe(took);
        log(scope, &req, keys.len(), &found, took);
        Ok(found?.page)
    }

    async fn related(&self, scope: &QueryScope, req: RelatedRequest) -> Result<RelatedPage> {
        self.check_project(scope).await?;
        let source = self
            .visible_session(scope.org_id, req.session_id, &scope.token_projects)
            .await?;
        let turns = newest_first(&source);
        let chunks: Vec<_> = turns
            .iter()
            .flat_map(|t| t.chunks())
            .take(SEED_CHUNKS)
            .collect();
        let seeds: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
        let chunk_ids: Vec<Uuid> = chunks.iter().map(|c| c.id).collect();
        let source_chunks: usize = turns.iter().map(|t| t.chunks().len()).sum();

        let filter = self.filter(&scope.projects);
        let status = req.status.as_deref();
        let limit = usize::from(req.limit);
        let words = async {
            let mut graph = self
                .follow(scope.org_id, &filter, &seeds, &[], Some(req.session_id))
                .await?;
            graph.sessions.retain(|s| s.session_id != req.session_id);
            graph.keep_status(status);
            graph.sessions.truncate(limit);
            Ok(graph)
        };
        // Its own chunks are the nearest: room for them, as the source is dropped.
        let room = limit + source_chunks.div_ceil(semantic::CHUNKS_PER_SESSION as usize);
        let meaning = self.near(
            scope.org_id,
            &filter,
            status,
            &chunk_ids,
            req.session_id,
            (limit, room),
        );
        let (graph, meaning) = tokio::try_join!(words, meaning)?;
        let weight = self.semantic.as_ref().map_or(0.0, |s| s.settings.weight);
        let mut fused = fuse(
            self.rrf_k,
            &[
                (&graph.sessions, graph_weight(self.rrf_k)),
                (&meaning.sessions, graph_weight(self.rrf_k) * weight),
            ],
        );
        fused.truncate(limit);
        let mut views = Views::new();
        let ids = fused.iter().map(|(id, _)| *id);
        self.load(scope.org_id, &filter, ids, &mut views).await?;
        keep_status(&mut views, status);
        Ok(RelatedPage {
            source_session_id: req.session_id,
            hits: hits(&fused, &[&graph], &meaning.sessions, &views),
            complete: meaning.complete,
        })
    }

    async fn get(&self, scope: &QueryScope, req: GetRequest) -> Result<SessionDetail> {
        self.check_project(scope).await?;
        let after = keyset(req.turns.cursor)?;
        let session = self
            .visible_session(scope.org_id, req.session_id, &scope.projects)
            .await?;
        // Missing only if it was deleted just now, and its sessions with it.
        let project = self
            .store
            .project(scope.org_id, session.record.payload.project_id)
            .await?
            .ok_or(QueryError::NotFound)?;

        let limit = usize::from(req.turns.limit);
        let mut turns = newest_first(&session);
        turns.retain(|t| {
            after.is_none_or(|(at, id)| (Reverse(t.created_at), t.id) > (Reverse(at), id))
        });
        let more = turns.len() > limit;
        turns.truncate(limit);
        let last = turns.last().filter(|_| more);
        Ok(SessionDetail {
            session: summary(&session),
            project_name: project.name,
            created_at: session.record.created_at,
            updated_at: session.record.updated_at,
            transitions: session
                .transitions
                .iter()
                .rev()
                .take(MAX_TRANSITIONS)
                .cloned()
                .collect(),
            turns_next: last.map(|t| Position::Keyset {
                at: t.created_at,
                id: t.id,
            }),
            turns: turns
                .into_iter()
                .map(|t| TurnView {
                    turn_id: t.id,
                    created_at: t.created_at,
                    prompt: t.prompt(),
                    summary: t.summary(),
                })
                .collect(),
        })
    }

    async fn list(&self, scope: &QueryScope, req: ListRequest) -> Result<ListPage> {
        self.check_project(scope).await?;
        let limit = usize::from(req.page.limit);
        let mut found = self
            .store
            .list_sessions(
                scope.org_id,
                &self.filter(&scope.projects),
                req.status.as_deref(),
                keyset(req.page.cursor)?,
                limit + 1,
            )
            .await?;
        let more = found.len() > limit;
        found.truncate(limit);
        let last = found.last().filter(|_| more);
        Ok(ListPage {
            next: last.map(|s| Position::Keyset {
                at: s.record.payload.status_since,
                id: s.record.id(),
            }),
            sessions: found.iter().map(|s| summary(s)).collect(),
        })
    }
}

/// Sessions loaded for their texts, by id.
type Views = HashMap<Uuid, Arc<SessionView>>;

fn keep_status(views: &mut Views, wanted: Option<&[SessionStatus]>) {
    if let Some(wanted) = wanted {
        views.retain(|_, s| wanted.contains(&s.record.payload.status));
    }
}

/// `None` if the turn was replaced by a shorter one since the lookup.
fn text(session: &SessionView, (turn, part): ChunkRef) -> Option<&str> {
    let chunk = session.turns.get(&turn)?.chunks().get(part as usize)?;
    Some(&chunk.text)
}

/// The turn and part of a chunk.
type ChunkRef = (Uuid, u32);

fn chunk_ref(mention: &ChunkMention) -> ChunkRef {
    (mention.turn_id, mention.part)
}

#[derive(Clone)]
struct Ranked {
    session_id: Uuid,
    /// The chunk that decides the rank.
    best: ChunkRef,
    score: f64,
    /// How many of the looked-up keys the session has.
    keys: usize,
}

/// The sessions of a lookup, best first.
#[derive(Clone, Default)]
struct Ranking {
    lookup: KeywordLookup,
    sessions: Vec<Ranked>,
    /// Chunks per key before [`prune`](Self::prune), which rarity is from.
    counts: HashMap<String, usize>,
}

impl Ranking {
    fn new(lookup: KeywordLookup) -> Self {
        let mut scores: HashMap<ChunkRef, f64> = HashMap::new();
        for mention in lookup.keywords.iter().flat_map(|k| &k.chunks) {
            scores.insert(chunk_ref(mention), 0.0);
        }
        let total = scores.len() as f64;
        // Per session: the last key counted, and how many were.
        let mut keys: HashMap<Uuid, (usize, usize)> = HashMap::new();
        for (i, keyword) in lookup.keywords.iter().enumerate() {
            let rarity = (1.0 + total / keyword.chunks.len() as f64).ln();
            for mention in &keyword.chunks {
                let n = f64::from(mention.count);
                *scores.entry(chunk_ref(mention)).or_default() +=
                    rarity * n * (SATURATION + 1.0) / (n + SATURATION);
                let (last, count) = keys.entry(mention.session_id).or_insert((i, 1));
                if *last != i {
                    (*last, *count) = (i, *count + 1);
                }
            }
        }

        let mut best: HashMap<Uuid, (ChunkRef, f64)> = HashMap::new();
        for mention in lookup.keywords.iter().flat_map(|k| &k.chunks) {
            let chunk = chunk_ref(mention);
            let new = (chunk, scores[&chunk]);
            let old = best.entry(mention.session_id).or_insert(new);
            if by_score((new.1, new.0), (old.1, old.0)).is_lt() {
                *old = new;
            }
        }
        let mut sessions: Vec<Ranked> = best
            .into_iter()
            .map(|(session_id, (best, score))| Ranked {
                session_id,
                best,
                score,
                keys: keys[&session_id].1,
            })
            .collect();
        sessions
            .sort_unstable_by(|a, b| by_score((a.score, a.session_id), (b.score, b.session_id)));
        Self {
            lookup,
            sessions,
            counts: HashMap::new(),
        }
    }

    /// Keeps only what its sessions need, for the cache.
    fn prune(&mut self) {
        let keep: HashSet<Uuid> = self.sessions.iter().map(|s| s.session_id).collect();
        for keyword in &mut self.lookup.keywords {
            self.counts
                .insert(keyword.key.clone(), keyword.chunks.len());
            keyword.chunks.retain(|c| keep.contains(&c.session_id));
        }
        self.lookup.keywords.retain(|k| !k.chunks.is_empty());
        self.lookup.sessions.retain(|id, _| keep.contains(id));
    }

    fn keep_status(&mut self, wanted: Option<&[SessionStatus]>) {
        if let Some(wanted) = wanted {
            let sessions = &self.lookup.sessions;
            self.sessions
                .retain(|s| wanted.contains(&sessions[&s.session_id]));
        }
    }

    /// The keys of some sessions, rarest first, each with a chunk that has it:
    /// the session's best chunk if possible.
    fn keys_of(&self, wanted: &HashMap<Uuid, ChunkRef>) -> HashMap<Uuid, Vec<(&str, ChunkRef)>> {
        let mut keywords: Vec<_> = self.lookup.keywords.iter().collect();
        keywords.sort_unstable_by_key(|k| {
            (
                self.counts.get(&k.key).copied().unwrap_or(k.chunks.len()),
                &k.key,
            )
        });
        let mut found: HashMap<Uuid, Vec<(&str, ChunkRef)>> = HashMap::new();
        for keyword in keywords {
            let mut places: HashMap<Uuid, ChunkRef> = HashMap::new();
            for mention in &keyword.chunks {
                let Some(best) = wanted.get(&mention.session_id) else {
                    continue;
                };
                let chunk = chunk_ref(mention);
                let place = places.entry(mention.session_id).or_insert(chunk);
                *place = min_by_key(*place, chunk, |c| (c != best, *c));
            }
            for (session, place) in places {
                found
                    .entry(session)
                    .or_default()
                    .push((&keyword.key, place));
            }
        }
        found
    }
}

/// Higher score first, then lower id.
fn by_score<T: Ord>(a: (f64, T), b: (f64, T)) -> Ordering {
    b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1))
}

/// Within the cap, a session with a query word is above every one that only
/// shares words with such a session, whatever `k` is. A small `k` sets the ranks
/// of a list far apart, so that takes a small weight.
fn graph_weight(k: f64) -> f64 {
    let below_last = LEXICAL_WEIGHT * (k + 1.0) / (k + f64::from(SEARCH_DEPTH_CAP));
    (1.0f64 / 3.0).min(0.99 * below_last)
}

/// Reciprocal rank fusion of weighted lists: session ids and scores, best first.
/// A session in several lists gets the points of each.
fn fuse(k: f64, lists: &[(&[Ranked], f64)]) -> Vec<(Uuid, f64)> {
    let mut scores: HashMap<Uuid, f64> = HashMap::new();
    for (sessions, weight) in lists {
        for (i, session) in sessions.iter().enumerate() {
            *scores.entry(session.session_id).or_default() += weight / (k + 1.0 + i as f64);
        }
    }
    let mut fused = Vec::from_iter(scores);
    fused.sort_unstable_by(|a, b| by_score((a.1, a.0), (b.1, b.0)));
    fused
}

/// Builds the hits of `page`, each from the first ranking it is in that still
/// has a word for it, or else from `similar`. Leaves out those that are not in
/// `views` or whose chunk is gone.
fn hits(
    page: &[(Uuid, f64)],
    rankings: &[&Ranking],
    similar: &[Ranked],
    views: &Views,
) -> Vec<SearchHit> {
    let wanted: HashSet<Uuid> = page.iter().map(|(id, _)| *id).collect();
    let found: Vec<_> = rankings
        .iter()
        .map(|ranking| {
            let sessions = ranking.sessions.iter();
            let best: HashMap<Uuid, ChunkRef> = sessions
                .filter(|s| wanted.contains(&s.session_id))
                .map(|s| (s.session_id, s.best))
                .collect();
            (ranking.keys_of(&best), best)
        })
        .collect();
    let similar: HashMap<Uuid, (ChunkRef, f64)> = similar
        .iter()
        .map(|s| (s.session_id, (s.best, s.score)))
        .collect();
    let similarity = |id: &Uuid| similar.get(id).map(|(_, score)| *score);

    let by_words = |id: Uuid, score: f64, session: &SessionView| {
        let (keys, best) = found
            .iter()
            .find_map(|(keys, best)| Some((keys.get(&id)?, *best.get(&id)?)))?;
        let best_chunk_text = text(session, best)?.to_owned();
        let matched_keywords = written_forms(session, keys);
        if matched_keywords.is_empty() {
            return None;
        }
        let keys = keys.iter().map(|(key, _)| *key).collect();
        let match_offsets = key_ranges(&best_chunk_text, &keys);
        let first = match_offsets.iter().map(|r| r.start).min();
        Some(SearchHit {
            session: summary(session),
            score: score as f32,
            matched_keywords,
            match_offsets,
            best_chunk_text,
            by_keyword: true,
            similarity: similarity(&id),
            content: content(session, best, first),
        })
    };
    let by_meaning = |id: Uuid, score: f64, session: &SessionView| {
        let (best, similarity) = *similar.get(&id)?;
        Some(SearchHit {
            session: summary(session),
            score: score as f32,
            matched_keywords: Vec::new(),
            match_offsets: Vec::new(),
            best_chunk_text: text(session, best)?.to_owned(),
            by_keyword: false,
            similarity: Some(similarity),
            content: content(session, best, None),
        })
    };
    let hit = |&(id, score): &(Uuid, f64)| {
        let session = views.get(&id)?;
        by_words(id, score, session).or_else(|| by_meaning(id, score, session))
    };
    page.iter().filter_map(hit).collect()
}

/// How the session itself first writes each key. The index knows the forms too,
/// but those of the whole org, hidden sessions included.
fn written_forms(session: &SessionView, keys: &[(&str, ChunkRef)]) -> Vec<String> {
    let mut forms: HashMap<ChunkRef, HashMap<String, String>> = HashMap::new();
    keys.iter()
        .filter_map(|(key, chunk)| {
            let forms = forms.entry(*chunk).or_insert_with(|| {
                let mentions = mentions(text(session, *chunk).unwrap_or_default()).into_iter();
                mentions
                    .filter_map(|m| Some((m.key, m.aliases.into_iter().next()?)))
                    .collect()
            });
            forms.get(*key).cloned()
        })
        .collect()
}

/// The prompt or the answer of a chunk's turn (AD-H6): the one holding byte
/// `at` of the chunk if given, else the one with more of the chunk. The whole
/// part if it is short enough, else the chunk's slice of it; the other part if
/// that is blank.
fn content(session: &SessionView, (turn, part): ChunkRef, at: Option<usize>) -> Option<HitContent> {
    let turn = session.turns.get(&turn)?;
    let chunks = turn.chunks();
    let chunk = chunks.get(part as usize)?;
    // Byte ranges in the joined chunks: of this chunk, the prompt, the answer.
    let start: usize = chunks[..part as usize].iter().map(|c| c.text.len()).sum();
    let end = start + chunk.text.len();
    let total: usize = chunks.iter().map(|c| c.text.len()).sum();
    let prompt = (0, turn.prompt_len().unwrap_or(0));
    let answer = (turn.summary_start().min(total), total);
    let overlap = |(from, to): (usize, usize)| to.min(end).saturating_sub(from.max(start));
    let in_prompt = match at {
        Some(at) => start + at < prompt.1,
        None => overlap(prompt) >= overlap(answer),
    };
    let pick = |source: ContentSource| {
        let (whole, (from, to)) = match source {
            ContentSource::Prompt => (turn.prompt()?, prompt),
            ContentSource::Answer => (turn.summary()?, answer),
        };
        let text = if whole.chars().count() <= CONTENT_MAX_CHARS {
            whole
        } else if overlap((from, to)) > 0 {
            // `None` only if a stored turn disagrees with its prompt length.
            let slice = from.max(start) - start..to.min(end) - start;
            chunk.text.get(slice)?.to_owned()
        } else {
            return None;
        };
        (!text.trim().is_empty()).then_some(HitContent { source, text })
    };
    let (first, second) = if in_prompt {
        (ContentSource::Prompt, ContentSource::Answer)
    } else {
        (ContentSource::Answer, ContentSource::Prompt)
    };
    pick(first).or_else(|| pick(second))
}

fn newest_first(session: &SessionView) -> Vec<&TurnRecord> {
    let mut turns: Vec<&TurnRecord> = session.turns.values().map(AsRef::as_ref).collect();
    turns.sort_unstable_by_key(|t| (Reverse(t.created_at), t.id));
    turns
}

fn summary(session: &SessionView) -> SessionSummary {
    let record = &session.record;
    let payload = &record.payload;
    SessionSummary {
        session_id: payload.session_id,
        project_id: payload.project_id,
        name: record.name.clone(),
        status: payload.status,
        executor: payload.executor.clone(),
        active_subagent: payload.active_subagent.clone(),
        status_since: payload.status_since,
        last_summary: newest_first(session).iter().find_map(|t| t.summary()),
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn wrong_cursor() -> QueryError {
    QueryError::invalid("cursor", "is not valid for this call")
}

fn keyset(cursor: Option<Position>) -> Result<Option<(DateTime<Utc>, Uuid)>> {
    match cursor {
        None => Ok(None),
        Some(Position::Keyset { at, id }) => Ok(Some((at, id))),
        Some(Position::Offset(_)) => Err(wrong_cursor()),
    }
}

impl From<RecordStoreError> for QueryError {
    fn from(err: RecordStoreError) -> Self {
        match err {
            RecordStoreError::Unavailable(source) => Self::Unavailable(source),
            RecordStoreError::Other(source) => Self::Internal(source),
            // Reads never fill the store.
            RecordStoreError::Full => Self::Internal(anyhow::anyhow!("record store full")),
        }
    }
}

fn graph_lists(graph: GraphSettings) -> Expiring<GraphKey, Arc<Ranking>> {
    Expiring::new(graph.cache_ttl, graph.cache_entries)
}

fn chunk_counts() -> Expiring<(Uuid, ProjectsKey), u64> {
    Expiring::new(Duration::from_secs(60), 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_errors_keep_their_meaning() {
        let source = || anyhow::anyhow!("down");
        assert!(matches!(
            RecordStoreError::Unavailable(source()).into(),
            QueryError::Unavailable(_)
        ));
        assert!(matches!(
            RecordStoreError::Other(source()).into(),
            QueryError::Internal(_)
        ));
    }

    #[test]
    fn a_session_with_a_query_word_is_above_those_without_for_every_k() {
        let last_direct = |k| LEXICAL_WEIGHT / (k + f64::from(SEARCH_DEPTH_CAP));
        for k in (1..=1000).map(f64::from) {
            assert!(graph_weight(k) / (k + 1.0) < last_direct(k), "{k}");
        }
        assert_eq!(graph_weight(DEFAULT_RRF_K.into()), 1.0 / 3.0);
    }
}
