//! [`Search`]: the one [`SessionQuery`], over the record store.
//!
//! Search fuses two ranked lists (AD-11): sessions with the query's words, and
//! sessions that share words with the best of those. The store filters by scope
//! and retention, so hidden sessions never reach the code here.
//!
//! The index answers which sessions match; their texts are loaded after that,
//! for the few that are needed. A session that was deleted, hidden or given
//! another status in between is left out.

use std::{
    cmp::{Ordering, Reverse, min_by_key},
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::{
    auth::ProjectScope,
    domain::{Retention, SessionStatus, key_ranges, mentions, query_keys},
    ports::{
        ChunkMention, KeywordLookup, RecordStore, RecordStoreError, SessionFilter, SessionView,
        TurnRecord,
    },
    services::{
        metrics::LatencyHistogram,
        query::{
            GetRequest, ListPage, ListRequest, Position, QueryError, QueryScope, RelatedPage,
            RelatedRequest, SEARCH_DEPTH_CAP, SearchHit, SearchPage, SearchRequest, SessionDetail,
            SessionQuery, SessionSummary, TurnView,
        },
    },
};

type Result<T> = std::result::Result<T, QueryError>;

const RRF_K: f64 = 60.0;
const LEXICAL_WEIGHT: f64 = 1.0;
const GRAPH_WEIGHT: f64 = 1.0 / 3.0;
/// Within the cap, a session with a query word is above every one without.
const _: () =
    assert!(GRAPH_WEIGHT / (RRF_K + 1.0) < LEXICAL_WEIGHT / (RRF_K + SEARCH_DEPTH_CAP as f64));
/// How many chunks the graph branch takes its words from.
const SEED_CHUNKS: usize = 5;
/// A word in more visible chunks than this is too common to follow.
const GRAPH_MAX_CHUNKS: usize = 200;
/// One shared word is often chance.
const GRAPH_MIN_KEYS: usize = 2;
const GRAPH_MAX_HITS: usize = 20;
/// How fast repeating a word stops adding to the score (BM25's k1).
const SATURATION: f64 = 1.2;
const MAX_TRANSITIONS: usize = 10;

pub struct Search {
    store: Arc<dyn RecordStore>,
    retention: Arc<dyn Retention>,
    latency: Arc<LatencyHistogram>,
}

impl Search {
    pub fn new(store: Arc<dyn RecordStore>, retention: Arc<dyn Retention>) -> Self {
        Self {
            store,
            retention,
            latency: Arc::default(),
        }
    }

    /// Records in `latency` how long each search takes, over REST and MCP.
    pub fn with_latency(mut self, latency: Arc<LatencyHistogram>) -> Self {
        self.latency = latency;
        self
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
            .lookup_keywords(org_id, &keys, filter, Some(GRAPH_MAX_CHUNKS))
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

    async fn search_now(&self, scope: &QueryScope, req: SearchRequest) -> Result<SearchPage> {
        self.check_project(scope).await?;
        let offset = match req.page.cursor {
            None => 0,
            Some(Position::Offset(n)) => usize::from(n),
            Some(Position::Keyset { .. }) => return Err(wrong_cursor()),
        };
        let keys = query_keys(&req.query);
        if keys.is_empty() {
            return Ok(SearchPage {
                hits: Vec::new(),
                next: None,
            });
        }

        let filter = self.filter(&scope.projects);
        let found = self
            .store
            .lookup_keywords(scope.org_id, &keys, &filter, None)
            .await?;
        let mut lexical = Ranking::new(found);
        let mut views = Views::new();
        let best = &lexical.sessions[..lexical.sessions.len().min(SEED_CHUNKS)];
        let ids = best.iter().map(|s| s.session_id);
        self.load(scope.org_id, &filter, ids, &mut views).await?;
        let seeds: Vec<&str> = best
            .iter()
            .filter_map(|s| text(views.get(&s.session_id)?, s.best))
            .collect();
        let mut graph = self
            .follow(scope.org_id, &filter, &seeds, &keys, None)
            .await?;

        // Direct matches keep their order: graph points would lift those that
        // share words with others above better ones that do not.
        let direct = &lexical.lookup.sessions;
        graph
            .sessions
            .retain(|s| !direct.contains_key(&s.session_id));
        // Not earlier: a session with another status is still a good seed.
        lexical.keep_status(req.status.as_deref());
        graph.keep_status(req.status.as_deref());
        graph.sessions.truncate(GRAPH_MAX_HITS);

        let mut fused = fuse(&lexical, &graph);
        fused.truncate(usize::from(SEARCH_DEPTH_CAP));
        let end = offset + usize::from(req.page.limit);
        let page = fused.get(offset..end.min(fused.len())).unwrap_or_default();
        let ids = page.iter().map(|(id, _)| *id);
        self.load(scope.org_id, &filter, ids, &mut views).await?;
        keep_status(&mut views, req.status.as_deref());
        Ok(SearchPage {
            hits: hits(page, &[&lexical, &graph], &views),
            next: (end < fused.len()).then_some(Position::Offset(end as u16)),
        })
    }
}

#[async_trait]
impl SessionQuery for Search {
    async fn search(&self, scope: &QueryScope, req: SearchRequest) -> Result<SearchPage> {
        let start = Instant::now();
        let found = self.search_now(scope, req).await;
        self.latency.observe(start.elapsed());
        found
    }

    async fn related(&self, scope: &QueryScope, req: RelatedRequest) -> Result<RelatedPage> {
        self.check_project(scope).await?;
        let source = self
            .visible_session(scope.org_id, req.session_id, &scope.token_projects)
            .await?;
        let turns = newest_first(&source);
        let chunks = turns.iter().flat_map(|t| t.chunks());
        let seeds: Vec<&str> = chunks.take(SEED_CHUNKS).map(|c| c.text.as_str()).collect();

        let filter = self.filter(&scope.projects);
        let mut graph = self
            .follow(scope.org_id, &filter, &seeds, &[], Some(req.session_id))
            .await?;
        graph.sessions.retain(|s| s.session_id != req.session_id);
        graph.keep_status(req.status.as_deref());
        graph.sessions.truncate(usize::from(req.limit));
        let fused = fuse(&Ranking::default(), &graph);
        let mut views = Views::new();
        let ids = fused.iter().map(|(id, _)| *id);
        self.load(scope.org_id, &filter, ids, &mut views).await?;
        keep_status(&mut views, req.status.as_deref());
        Ok(RelatedPage {
            source_session_id: req.session_id,
            hits: hits(&fused, &[&graph], &views),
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

struct Ranked {
    session_id: Uuid,
    /// The chunk that decides the rank.
    best: ChunkRef,
    score: f64,
    /// How many of the looked-up keys the session has.
    keys: usize,
}

/// The sessions of a lookup, best first.
#[derive(Default)]
struct Ranking {
    lookup: KeywordLookup,
    sessions: Vec<Ranked>,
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
        Self { lookup, sessions }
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
        keywords.sort_unstable_by_key(|k| (k.chunks.len(), &k.key));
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

/// Reciprocal rank fusion: session ids and scores, best first. No session is in
/// both rankings.
fn fuse(lexical: &Ranking, graph: &Ranking) -> Vec<(Uuid, f64)> {
    let mut fused = Vec::new();
    for (ranking, weight) in [(lexical, LEXICAL_WEIGHT), (graph, GRAPH_WEIGHT)] {
        for (i, session) in ranking.sessions.iter().enumerate() {
            fused.push((session.session_id, weight / (RRF_K + 1.0 + i as f64)));
        }
    }
    fused.sort_unstable_by(|a, b| by_score((a.1, a.0), (b.1, b.0)));
    fused
}

/// Builds the hits of `page` from the rankings they are in, without those that
/// are not in `views` or no longer have a matching word.
fn hits(page: &[(Uuid, f64)], rankings: &[&Ranking], views: &Views) -> Vec<SearchHit> {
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

    let hit = |&(id, score): &(Uuid, f64)| {
        let session = views.get(&id)?;
        let (keys, best) = found
            .iter()
            .find_map(|(keys, best)| Some((keys.get(&id)?, *best.get(&id)?)))?;
        let best_chunk_text = text(session, best)?.to_owned();
        let matched_keywords = written_forms(session, keys);
        if matched_keywords.is_empty() {
            return None;
        }
        let keys = keys.iter().map(|(key, _)| *key).collect();
        Some(SearchHit {
            session: summary(session),
            score: score as f32,
            matched_keywords,
            match_offsets: key_ranges(&best_chunk_text, &keys),
            best_chunk_text,
        })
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
}
