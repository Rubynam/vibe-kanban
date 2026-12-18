//! [`InMemoryRecordStore`]: records and their lexical index in process memory.
//!
//! Two locks. `writer` is held for a whole transaction, so transactions run
//! one after another. `data` is written only by `commit`, in one go, so a
//! reader sees all of a transaction or nothing of it.
//!
//! The store keeps its estimated size at or below [`Limits::max_bytes`]. A
//! commit that would pass it evicts finished sessions, in the order of
//! `domain::eviction_key`, under the same write lock; which ones is decided
//! before the lock is taken, while `writer` keeps the data still.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    hash::{BuildHasherDefault, Hasher},
    mem::size_of,
    sync::{
        Arc, RwLock, RwLockReadGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::{
    auth::ports::{SessionLocator, StoreError},
    domain::{EvictionKey, Mention, SessionStatus, StateTransition, eviction_key},
    ports::{
        ChunkLocation, ChunkMention, EvictionCounts, KeywordHit, KeywordLookup, ProjectRecord,
        RecordStore, RecordStoreError, RecordTx, SessionFilter, SessionRecord, SessionView,
        StoreStats, TurnHead, TurnRecord,
    },
};

type Result<T> = std::result::Result<T, RecordStoreError>;

/// What the store may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The cap on the estimated size of everything stored, evicted ids
    /// included. The process needs more than this: see `docker-compose.yml`.
    pub max_bytes: u64,
}

impl Default for Limits {
    /// No cap.
    fn default() -> Self {
        Self {
            max_bytes: u64::MAX,
        }
    }
}

#[derive(Default)]
struct Data {
    orgs: HashMap<Uuid, OrgData>,
    /// Since the store was created.
    evicted: EvictionCounts,
}

impl Data {
    fn bytes(&self) -> u64 {
        self.orgs.values().map(OrgData::bytes).sum()
    }
}

#[derive(Default)]
struct OrgData {
    revision: u64,
    projects: HashMap<Uuid, ProjectRecord>,
    /// By the local server's id; `None` is the `unassigned` project.
    project_ids: HashMap<Option<Uuid>, Uuid>,
    sessions: HashMap<Uuid, Arc<SessionView>>,
    /// Turn id to session id.
    turns: HashMap<Uuid, Uuid>,
    index: LexicalIndex,
    /// Estimated size of `projects` and `sessions`.
    record_bytes: u64,
    /// Sessions evicted and not deleted or restored since. Never in `sessions`.
    evicted: HashSet<Uuid>,
}

impl OrgData {
    fn session(&self, id: Uuid) -> Option<&Arc<SessionView>> {
        self.sessions.get(&id)
    }

    fn bytes(&self) -> u64 {
        self.record_bytes + self.index.bytes + self.evicted.len() as u64 * EVICTED_ID_BYTES
    }
}

pub struct InMemoryRecordStore {
    data: Arc<RwLock<Data>>,
    writer: Arc<Mutex<()>>,
    limits: Limits,
    /// Commits refused for lack of room.
    storage_full: Arc<AtomicU64>,
}

impl Default for InMemoryRecordStore {
    /// A store without a cap.
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl InMemoryRecordStore {
    pub fn new(limits: Limits) -> Self {
        Self {
            data: Arc::default(),
            writer: Arc::default(),
            limits,
            storage_full: Arc::default(),
        }
    }
}

fn read(data: &RwLock<Data>) -> RwLockReadGuard<'_, Data> {
    data.read().expect("no panic while holding the lock")
}

#[async_trait]
impl RecordStore for InMemoryRecordStore {
    async fn begin(&self, org_id: Uuid) -> Result<Box<dyn RecordTx>> {
        Ok(Box::new(Tx {
            org_id,
            data: self.data.clone(),
            _writer: self.writer.clone().lock_owned().await,
            limits: self.limits,
            storage_full: self.storage_full.clone(),
            projects: HashMap::new(),
            sessions: HashMap::new(),
            turns: HashMap::new(),
            forgotten: HashSet::new(),
        }))
    }

    async fn check(&self) -> Result<()> {
        Ok(())
    }

    async fn session(&self, org_id: Uuid, session_id: Uuid) -> Result<Option<Arc<SessionView>>> {
        let data = read(&self.data);
        let org = data.orgs.get(&org_id);
        Ok(org.and_then(|o| o.session(session_id)).cloned())
    }

    async fn sessions(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
    ) -> Result<HashMap<Uuid, Arc<SessionView>>> {
        let data = read(&self.data);
        let Some(org) = data.orgs.get(&org_id) else {
            return Ok(HashMap::new());
        };
        let found = ids.iter().filter_map(|id| Some((*id, org.session(*id)?)));
        let found = found.filter(|(_, s)| filter.admits(&s.record));
        Ok(found.map(|(id, s)| (id, s.clone())).collect())
    }

    async fn project(&self, org_id: Uuid, project_id: Uuid) -> Result<Option<ProjectRecord>> {
        let data = read(&self.data);
        let org = data.orgs.get(&org_id);
        Ok(org.and_then(|o| o.projects.get(&project_id)).cloned())
    }

    async fn list_sessions(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: usize,
    ) -> Result<Vec<Arc<SessionView>>> {
        let after = after.map(|(since, id)| (Reverse(since), id));
        let data = read(&self.data);
        let Some(org) = data.orgs.get(&org_id) else {
            return Ok(Vec::new());
        };
        let mut found: Vec<_> = org
            .sessions
            .values()
            .map(|s| ((Reverse(s.record.payload.status_since), s.record.id()), s))
            .filter(|(key, s)| {
                after.is_none_or(|after| *key > after)
                    && status.is_none_or(|wanted| wanted.contains(&s.record.payload.status))
                    && filter.admits(&s.record)
            })
            .collect();
        if found.len() > limit {
            found.select_nth_unstable_by_key(limit, |(key, _)| *key);
            found.truncate(limit);
        }
        found.sort_unstable_by_key(|(key, _)| *key);
        Ok(found.into_iter().map(|(_, s)| s.clone()).collect())
    }

    async fn lookup_keywords(
        &self,
        org_id: Uuid,
        keys: &[String],
        filter: &SessionFilter,
        max_chunks: Option<usize>,
    ) -> Result<KeywordLookup> {
        let max_chunks = max_chunks.unwrap_or(usize::MAX);
        let mut found = KeywordLookup {
            revision: 0,
            keywords: Vec::new(),
            sessions: HashMap::new(),
        };
        let data = read(&self.data);
        let Some(org) = data.orgs.get(&org_id) else {
            return Ok(found);
        };
        found.revision = org.revision;
        // The sessions met so far; `None` for those the filter hides.
        let mut visible: HashMap<Uuid, Option<SessionStatus>> = HashMap::new();
        for key in keys {
            let Some(hit) = org.index.hit(key, max_chunks, |id| {
                let status = visible.entry(id).or_insert_with(|| {
                    let session = org.session(id).filter(|s| filter.admits(&s.record))?;
                    Some(session.record.payload.status)
                });
                status.is_some()
            }) else {
                continue;
            };
            for chunk in &hit.chunks {
                if let Some(Some(status)) = visible.get(&chunk.session_id) {
                    found.sessions.insert(chunk.session_id, *status);
                }
            }
            found.keywords.push(hit);
        }
        Ok(found)
    }

    /// Looks at every chunk of the org: no vector index works with this store.
    async fn locate_chunks(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
    ) -> Result<Vec<ChunkLocation>> {
        let ids: HashSet<&Uuid> = ids.iter().collect();
        let data = read(&self.data);
        let sessions = data.orgs.get(&org_id).into_iter();
        let sessions = sessions.flat_map(|o| o.sessions.values()).filter(|s| {
            filter.admits(&s.record)
                && status.is_none_or(|wanted| wanted.contains(&s.record.payload.status))
        });
        let found = sessions.flat_map(|s| {
            let chunks = s.turns.values().flat_map(|t| t.chunks());
            let chunks = chunks.filter(|c| ids.contains(&c.id));
            chunks.map(|c| ChunkLocation {
                chunk_id: c.id,
                session_id: s.record.id(),
                turn_id: c.turn_id,
                part: c.part,
            })
        });
        Ok(found.collect())
    }

    async fn aliases(&self, org_id: Uuid, key: &str) -> Result<Vec<String>> {
        let data = read(&self.data);
        let org = data.orgs.get(&org_id);
        let keyword = org.and_then(|o| o.index.keywords.get(key));
        let aliases = keyword.iter().flat_map(|k| &k.aliases);
        Ok(aliases.map(|(alias, _)| alias.clone()).collect())
    }

    async fn revision(&self, org_id: Uuid) -> Result<u64> {
        let data = read(&self.data);
        Ok(data.orgs.get(&org_id).map_or(0, |o| o.revision))
    }

    async fn visible_chunks(&self, org_id: Uuid, filter: &SessionFilter) -> Result<u64> {
        let data = read(&self.data);
        let sessions = data.orgs.get(&org_id).into_iter();
        let sessions = sessions.flat_map(|o| o.sessions.values());
        let visible = sessions.filter(|s| filter.admits(&s.record));
        let chunks = visible
            .flat_map(|s| s.turns.values())
            .map(|t| t.chunks().len());
        Ok(chunks.sum::<usize>() as u64)
    }

    async fn memory_bytes(&self) -> Result<Option<u64>> {
        Ok(Some(read(&self.data).bytes()))
    }

    async fn stats(&self) -> Result<StoreStats> {
        let data = read(&self.data);
        Ok(StoreStats {
            memory_bytes: Some(data.bytes()),
            sessions: data.orgs.values().map(|o| o.sessions.len() as u64).sum(),
            evicted: data.evicted,
            storage_full: self.storage_full.load(Ordering::Relaxed),
        })
    }
}

#[async_trait]
impl SessionLocator for InMemoryRecordStore {
    async fn current_project(
        &self,
        org_id: Uuid,
        session_id: Uuid,
    ) -> std::result::Result<Option<Uuid>, StoreError> {
        let data = read(&self.data);
        let org = data.orgs.get(&org_id);
        let session = org.and_then(|o| o.session(session_id));
        Ok(session.map(|s| s.record.payload.project_id))
    }

    async fn projects_exist(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
    ) -> std::result::Result<bool, StoreError> {
        let data = read(&self.data);
        let org = data.orgs.get(&org_id);
        Ok(ids
            .iter()
            .all(|id| org.is_some_and(|o| o.projects.contains_key(id))))
    }
}

/// Holds the changed projects and sessions beside the live ones. `None` marks
/// a deleted one.
struct Tx {
    org_id: Uuid,
    data: Arc<RwLock<Data>>,
    _writer: OwnedMutexGuard<()>,
    limits: Limits,
    storage_full: Arc<AtomicU64>,
    projects: HashMap<Uuid, Option<ProjectRecord>>,
    sessions: HashMap<Uuid, Option<SessionView>>,
    /// Turns put by this transaction, to their session.
    turns: HashMap<Uuid, Uuid>,
    /// Ids to drop from the org's evicted ids.
    forgotten: HashSet<Uuid>,
}

impl Tx {
    /// Reads the live org, if it has any data yet.
    fn live<T>(&self, f: impl FnOnce(&OrgData) -> Option<T>) -> Option<T> {
        read(&self.data).orgs.get(&self.org_id).and_then(f)
    }

    fn with_session<T>(&self, id: Uuid, f: impl FnOnce(&SessionView) -> T) -> Option<T> {
        match self.sessions.get(&id) {
            Some(staged) => staged.as_ref().map(f),
            None => self.live(|org| org.session(id).map(|s| f(s))),
        }
    }

    fn edit_session(&mut self, id: Uuid) -> Result<&mut SessionView> {
        if !self.sessions.contains_key(&id) {
            let live = self.live(|org| org.session(id).map(|s| SessionView::clone(s)));
            self.sessions.insert(id, live);
        }
        self.sessions
            .get_mut(&id)
            .and_then(Option::as_mut)
            .ok_or_else(|| RecordStoreError::Other(anyhow::anyhow!("no session {id}")))
    }
}

#[async_trait]
impl RecordTx for Tx {
    async fn revision(&mut self) -> Result<u64> {
        Ok(self.live(|org| Some(org.revision)).unwrap_or_default())
    }

    async fn project(&mut self, id: Uuid) -> Result<Option<ProjectRecord>> {
        Ok(match self.projects.get(&id) {
            Some(staged) => staged.clone(),
            None => self.live(|org| org.projects.get(&id).cloned()),
        })
    }

    async fn project_by_local_id(&mut self, local: Option<Uuid>) -> Result<Option<ProjectRecord>> {
        let mut staged = self.projects.values().flatten();
        if let Some(project) = staged.find(|p| p.local_id == local) {
            return Ok(Some(project.clone()));
        }
        match self.live(|org| org.project_ids.get(&local).copied()) {
            Some(id) => self.project(id).await,
            None => Ok(None),
        }
    }

    async fn put_project(&mut self, project: ProjectRecord) -> Result<()> {
        self.projects.insert(project.id, Some(project));
        Ok(())
    }

    async fn delete_project(&mut self, id: Uuid) -> Result<()> {
        self.projects.insert(id, None);
        let in_project = |s: &SessionView| s.record.payload.project_id == id;
        let live: Vec<Uuid> = self
            .live(|org| {
                let sessions = org.sessions.iter().filter(|(_, s)| in_project(s));
                Some(sessions.map(|(id, _)| *id).collect())
            })
            .unwrap_or_default();
        for session in self.sessions.values_mut() {
            session.take_if(|s| in_project(s));
        }
        for id in live {
            self.sessions.entry(id).or_insert(None);
        }
        Ok(())
    }

    async fn session(&mut self, id: Uuid) -> Result<Option<SessionRecord>> {
        Ok(self.with_session(id, |s| s.record.clone()))
    }

    async fn put_session(&mut self, session: SessionRecord) -> Result<()> {
        let id = session.id();
        if let Ok(old) = self.edit_session(id) {
            old.record = session;
        } else {
            let new = SessionView {
                record: session,
                transitions: Vec::new(),
                turns: BTreeMap::new(),
            };
            self.sessions.insert(id, Some(new));
            self.forgotten.insert(id);
        }
        Ok(())
    }

    async fn delete_session(&mut self, id: Uuid) -> Result<()> {
        self.sessions.insert(id, None);
        self.forgotten.insert(id);
        Ok(())
    }

    async fn evicted(&mut self, id: Uuid) -> Result<bool> {
        if self.forgotten.contains(&id) {
            return Ok(false);
        }
        Ok(self.live(|org| Some(org.evicted.contains(&id))) == Some(true))
    }

    async fn forget_evicted(&mut self, id: Uuid) -> Result<()> {
        self.forgotten.insert(id);
        Ok(())
    }

    async fn append_transition(&mut self, session_id: Uuid, t: StateTransition) -> Result<()> {
        self.edit_session(session_id)?.transitions.push(t);
        Ok(())
    }

    async fn turn(&mut self, id: Uuid) -> Result<Option<TurnHead>> {
        let staged = self.turns.get(&id).copied();
        let session = staged.or_else(|| self.live(|org| org.turns.get(&id).copied()));
        Ok(session.and_then(|session| {
            self.with_session(session, |s| s.turns.get(&id).map(|t| t.head.clone()))?
        }))
    }

    async fn put_turn(&mut self, mut turn: TurnRecord) -> Result<()> {
        let (id, session_id) = (turn.id, turn.head.session_id);
        let session = self.edit_session(session_id)?;
        if let Some(old) = session.turns.get(&id) {
            turn.keep_chunk_ids(old.chunks().iter().map(|c| c.id));
        }
        session.turns.insert(id, Arc::new(turn));
        self.turns.insert(id, session_id);
        Ok(())
    }

    async fn commit(mut self: Box<Self>) -> Result<u64> {
        let org_id = self.org_id;
        let projects = std::mem::take(&mut self.projects);
        let mut forgotten = std::mem::take(&mut self.forgotten);
        // Texts are normalized and evictions chosen before the write lock, so
        // that readers wait only for the maps to change. The live data cannot
        // change meanwhile, since this transaction holds `writer`.
        let (sessions, victims) = {
            let live = read(&self.data);
            let org = live.orgs.get(&org_id);
            let sessions: Vec<SessionChange> = std::mem::take(&mut self.sessions)
                .into_iter()
                .map(|(id, new)| {
                    let old = org.and_then(|o| o.session(id)).cloned();
                    SessionChange::new(id, old, new.map(Arc::new))
                })
                .collect();
            let batch = Batch {
                org_id,
                projects: &projects,
                sessions: &sessions,
            };
            match victims(&live, &batch, &mut forgotten, self.limits.max_bytes) {
                Ok(victims) => (sessions, victims),
                Err(err) => {
                    self.storage_full.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        memory_bytes = live.bytes(),
                        max_bytes = self.limits.max_bytes,
                        "storage full: batch refused"
                    );
                    return Err(err);
                }
            }
        };

        let mut data = self.data.write().expect("no panic while holding the lock");
        let org = data.orgs.entry(org_id).or_default();
        for (id, new) in projects {
            org.record_bytes -= org.projects.get(&id).map_or(0, project_bytes);
            match new {
                Some(project) => {
                    org.record_bytes += project_bytes(&project);
                    org.project_ids.insert(project.local_id, id);
                    org.projects.insert(id, project);
                }
                None => {
                    if let Some(old) = org.projects.remove(&id)
                        && org.project_ids.get(&old.local_id) == Some(&id)
                    {
                        org.project_ids.remove(&old.local_id);
                    }
                }
            }
        }
        // All removals first: a turn deleted with one session may come back in
        // another.
        for turn in sessions.iter().flat_map(|s| &s.removed) {
            org.unindex(turn);
        }
        for turn in sessions.iter().flat_map(|s| &s.added) {
            org.turns.insert(turn.turn.id, turn.turn.head.session_id);
            for chunk in &turn.chunks {
                let place = ChunkPlace {
                    session_id: turn.turn.head.session_id,
                    turn_id: turn.turn.id,
                    part: chunk.part,
                };
                org.index.add(chunk.id, place, &chunk.mentions);
            }
        }
        for change in &sessions {
            org.record_bytes -= change.old_bytes;
            org.record_bytes += change.new_bytes;
            match &change.new {
                Some(session) => org.sessions.insert(change.id, session.clone()),
                None => org.sessions.remove(&change.id),
            };
        }
        for id in &forgotten {
            org.evicted.remove(id);
        }
        org.revision += 1;
        let revision = org.revision;

        // After the batch, which they may be part of.
        let mut losers = HashSet::new();
        for victim in &victims {
            let Some(org) = data.orgs.get_mut(&victim.org_id) else {
                continue;
            };
            let id = victim.view.record.id();
            org.sessions.remove(&id);
            org.record_bytes -= session_bytes(&victim.view);
            for turn in &victim.turns {
                org.unindex(turn);
            }
            org.evicted.insert(id);
            if victim.org_id != org_id && losers.insert(victim.org_id) {
                org.revision += 1;
            }
            data.evicted.add(victim.view.record.payload.status);
        }
        if !victims.is_empty() {
            tracing::info!(
                evicted = victims.len(),
                other_orgs = losers.len(),
                memory_bytes = data.bytes(),
                "sessions evicted"
            );
        }
        Ok(revision)
    }
}

impl OrgData {
    /// Removes a turn from the turn map and the index.
    fn unindex(&mut self, turn: &IndexedTurn) {
        self.turns.remove(&turn.turn.id);
        for chunk in &turn.chunks {
            self.index.remove(chunk.id, &chunk.mentions);
        }
    }
}

/// A turn and the mentions of each of its chunks, derived once.
struct IndexedTurn {
    turn: Arc<TurnRecord>,
    chunks: Vec<IndexedChunk>,
}

struct IndexedChunk {
    id: Uuid,
    part: u32,
    mentions: Vec<Mention>,
}

impl IndexedTurn {
    fn new(turn: &Arc<TurnRecord>) -> Self {
        let chunks = turn.keywords().into_iter();
        let chunks = chunks.map(|(chunk, mentions)| IndexedChunk {
            id: chunk.id,
            part: chunk.part,
            mentions,
        });
        Self {
            chunks: chunks.collect(),
            turn: turn.clone(),
        }
    }
}

/// A session before and after a transaction.
struct SessionChange {
    id: Uuid,
    new: Option<Arc<SessionView>>,
    old_bytes: u64,
    new_bytes: u64,
    removed: Vec<IndexedTurn>,
    added: Vec<IndexedTurn>,
}

impl SessionChange {
    fn new(id: Uuid, old: Option<Arc<SessionView>>, new: Option<Arc<SessionView>>) -> Self {
        // The turns of `a` that are not, as they are, in `b`.
        let only_in = |a: &Option<Arc<SessionView>>, b: &Option<Arc<SessionView>>| {
            let turns = a.iter().flat_map(|s| s.turns.values());
            turns
                .filter(|turn| {
                    let other = b.as_ref().and_then(|s| s.turns.get(&turn.id));
                    !other.is_some_and(|other| Arc::ptr_eq(turn, other))
                })
                .map(IndexedTurn::new)
                .collect()
        };
        Self {
            id,
            old_bytes: old.as_deref().map_or(0, session_bytes),
            new_bytes: new.as_deref().map_or(0, session_bytes),
            removed: only_in(&old, &new),
            added: only_in(&new, &old),
            new,
        }
    }
}

/// The changes of a transaction, before they are applied.
struct Batch<'a> {
    org_id: Uuid,
    projects: &'a HashMap<Uuid, Option<ProjectRecord>>,
    sessions: &'a [SessionChange],
}

/// A session to evict, as it is after the batch.
struct Victim {
    org_id: Uuid,
    view: Arc<SessionView>,
    turns: Vec<IndexedTurn>,
}

/// The sessions to evict so that `live` with `batch` applied fits in
/// `max_bytes`: the first ones in the eviction order, as few as possible.
/// Drops from `forgotten` the ids that are evicted again.
fn victims(
    live: &Data,
    batch: &Batch<'_>,
    forgotten: &mut HashSet<Uuid>,
    max_bytes: u64,
) -> Result<Vec<Victim>> {
    let before = live.bytes();
    if before.saturating_add(batch.growth()) <= max_bytes {
        return Ok(Vec::new());
    }
    let org = live.orgs.get(&batch.org_id);
    let mut usage = Usage::new(live);
    for (id, new) in batch.projects {
        let old = org.and_then(|o| o.projects.get(id));
        usage.bytes -= old.map_or(0, project_bytes) as i64;
        usage.bytes += new.as_ref().map_or(0, project_bytes) as i64;
    }
    for change in batch.sessions {
        usage.bytes += change.new_bytes as i64 - change.old_bytes as i64;
        for turn in &change.removed {
            usage.turn(batch.org_id, turn, -1);
        }
        for turn in &change.added {
            usage.turn(batch.org_id, turn, 1);
        }
    }
    let was_evicted = |id: &Uuid| org.is_some_and(|o| o.evicted.contains(id));
    usage.bytes -=
        (forgotten.iter().filter(|id| was_evicted(id)).count() as u64 * EVICTED_ID_BYTES) as i64;
    let raises = usage.bytes > 0;
    let fits = |usage: &Usage<'_>| before as i64 + usage.bytes <= max_bytes as i64;

    let mut victims = Vec::new();
    let mut candidates = candidates(live, batch);
    while !fits(&usage) {
        let Some(Reverse(Candidate(key, view))) = candidates.pop() else {
            break;
        };
        let turns: Vec<IndexedTurn> = view.turns.values().map(IndexedTurn::new).collect();
        usage.bytes -= session_bytes(&view) as i64;
        for turn in &turns {
            usage.turn(key.org_id, turn, -1);
        }
        // Back in the set if the batch had dropped it.
        usage.bytes += EVICTED_ID_BYTES as i64;
        if key.org_id == batch.org_id {
            forgotten.remove(&key.session_id);
        }
        victims.push(Victim {
            org_id: key.org_id,
            view,
            turns,
        });
    }
    if !fits(&usage) && raises {
        return Err(RecordStoreError::Full);
    }
    Ok(victims)
}

impl Batch<'_> {
    /// At least what the batch adds, removals left out.
    fn growth(&self) -> u64 {
        let projects = self.projects.values().flatten().map(project_bytes);
        let sessions = self.sessions.iter().map(|change| {
            let chunks = change.added.iter().flat_map(|t| &t.chunks);
            let index = chunks.map(|chunk| {
                let mentions = chunk.mentions.iter().map(|m| {
                    let aliases = m.aliases.iter().map(|a| alias_bytes(a)).sum::<u64>();
                    MENTION_BYTES + keyword_bytes(&m.key) + aliases
                });
                CHUNK_PLACE_BYTES + mentions.sum::<u64>()
            });
            change.new_bytes + index.sum::<u64>()
        });
        // Forgetting evicted ids only frees bytes.
        projects.sum::<u64>() + sessions.sum::<u64>()
    }
}

/// A session that may be evicted, ordered by its key alone, which is unique.
struct Candidate(EvictionKey, Arc<SessionView>);

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Candidate {}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

/// Every session that may be evicted, as it is after the batch, the first in
/// the order on top.
fn candidates(live: &Data, batch: &Batch<'_>) -> BinaryHeap<Reverse<Candidate>> {
    let changed: HashSet<Uuid> = batch.sessions.iter().map(|c| c.id).collect();
    let unchanged = live.orgs.iter().flat_map(|(org_id, org)| {
        let sessions = org.sessions.iter();
        let sessions = sessions.filter(|(id, _)| *org_id != batch.org_id || !changed.contains(id));
        sessions.map(|(_, s)| s)
    });
    let changed = batch.sessions.iter().filter_map(|c| c.new.as_ref());
    unchanged
        .chain(changed)
        .filter_map(|s| {
            Some(Reverse(Candidate(
                eviction_key(&s.record.payload)?,
                s.clone(),
            )))
        })
        .collect()
}

/// The change of [`Data::bytes`] that some changes would make, computed
/// without making them.
struct Usage<'a> {
    live: &'a Data,
    bytes: i64,
    /// Change of the number of chunks per org and keyword.
    keywords: HashMap<(Uuid, String), i64>,
    /// Change of the number of chunks per org, keyword and alias.
    aliases: HashMap<(Uuid, String, String), i64>,
}

impl<'a> Usage<'a> {
    fn new(live: &'a Data) -> Self {
        Self {
            live,
            bytes: 0,
            keywords: HashMap::new(),
            aliases: HashMap::new(),
        }
    }

    /// Adds a turn to the index (`sign` 1) or removes it (-1).
    fn turn(&mut self, org_id: Uuid, turn: &IndexedTurn, sign: i64) {
        let index = self.live.orgs.get(&org_id).map(|o| &o.index);
        for chunk in &turn.chunks {
            self.bytes += sign * CHUNK_PLACE_BYTES as i64;
            for m in &chunk.mentions {
                self.bytes += sign * MENTION_BYTES as i64;
                let keyword = index.and_then(|i| i.keywords.get(&m.key));
                let live = keyword.map_or(0, |k| k.chunks.len() as i64);
                let delta = self.keywords.entry((org_id, m.key.clone())).or_default();
                self.bytes += crossing(live + *delta, sign) * keyword_bytes(&m.key) as i64;
                *delta += sign;
                for alias in &m.aliases {
                    let live = keyword.map_or(0, |k| k.alias_count(alias));
                    let key = (org_id, m.key.clone(), alias.clone());
                    let delta = self.aliases.entry(key).or_default();
                    self.bytes += crossing(live + *delta, sign) * alias_bytes(alias) as i64;
                    *delta += sign;
                }
            }
        }
    }
}

/// 1 if a count goes from 0 to above, -1 if it goes back to 0, else 0.
fn crossing(count: i64, step: i64) -> i64 {
    i64::from(count + step > 0) - i64::from(count > 0)
}

/// Canonical keys to the chunks that mention them. Holds no normalized text:
/// a chunk's mentions are derived again from its text to remove them.
#[derive(Default)]
struct LexicalIndex {
    keywords: HashMap<String, Keyword>,
    /// Chunk id to its number. Numbers only grow, so that a new chunk goes to
    /// the end of every keyword's list; readers wait while chunks are added.
    numbers: HashMap<Uuid, u64>,
    places: HashMap<u64, ChunkPlace, BuildHasherDefault<NumberHasher>>,
    last_number: u64,
    bytes: u64,
}

/// For chunk numbers, which no caller chooses. A lookup hashes one per mention,
/// under the read lock.
#[derive(Default)]
struct NumberHasher(u64);

impl Hasher for NumberHasher {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, n: u64) {
        // An odd constant (2^64 / φ) spreads consecutive numbers over the high
        // bits; the map also needs the low ones.
        let mixed = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = mixed ^ (mixed >> 32);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy)]
struct ChunkPlace {
    session_id: Uuid,
    turn_id: Uuid,
    part: u32,
}

/// Most keywords occur in few chunks and forms, hence sorted vectors.
struct Keyword {
    /// Surface form to the number of chunks that have it.
    aliases: Vec<(String, u32)>,
    /// Chunk number to the number of times the keyword is in it.
    chunks: Vec<(u64, u32)>,
}

impl Keyword {
    fn new() -> Self {
        // Most keywords stay in one chunk with one form; `Vec` would start
        // with room for 4.
        Self {
            aliases: Vec::with_capacity(1),
            chunks: Vec::with_capacity(1),
        }
    }

    fn alias_count(&self, alias: &str) -> i64 {
        let found = self
            .aliases
            .binary_search_by(|(a, _)| a.as_str().cmp(alias));
        found.map_or(0, |i| i64::from(self.aliases[i].1))
    }
}

impl LexicalIndex {
    /// The chunks of `key` in visible sessions. `None` if there are none, or
    /// more than `max_chunks`.
    fn hit(
        &self,
        key: &str,
        max_chunks: usize,
        mut is_visible: impl FnMut(Uuid) -> bool,
    ) -> Option<KeywordHit> {
        let keyword = self.keywords.get(key)?;
        let mut chunks = Vec::new();
        for (number, count) in &keyword.chunks {
            let Some(place) = self.places.get(number) else {
                continue;
            };
            if !is_visible(place.session_id) {
                continue;
            }
            if chunks.len() == max_chunks {
                return None;
            }
            chunks.push(ChunkMention {
                session_id: place.session_id,
                turn_id: place.turn_id,
                part: place.part,
                count: *count,
            });
        }
        (!chunks.is_empty()).then(|| KeywordHit {
            key: key.to_owned(),
            chunks,
        })
    }

    /// The chunk must not be in the index.
    fn add(&mut self, id: Uuid, place: ChunkPlace, mentions: &[Mention]) {
        self.last_number += 1;
        let number = self.last_number;
        self.numbers.insert(id, number);
        self.places.insert(number, place);
        self.bytes += CHUNK_PLACE_BYTES;
        for mention in mentions {
            let keyword = match self.keywords.get_mut(&mention.key) {
                Some(keyword) => keyword,
                None => {
                    self.bytes += keyword_bytes(&mention.key);
                    let entry = self.keywords.entry(mention.key.clone());
                    entry.or_insert_with(Keyword::new)
                }
            };
            for alias in &mention.aliases {
                match keyword.aliases.binary_search_by(|(a, _)| a.cmp(alias)) {
                    Ok(i) => keyword.aliases[i].1 += 1,
                    Err(i) => {
                        keyword.aliases.insert(i, (alias.clone(), 1));
                        self.bytes += alias_bytes(alias);
                    }
                }
            }
            keyword.chunks.push((number, mention.count));
            self.bytes += MENTION_BYTES;
        }
    }

    /// `mentions` must be those the chunk was added with.
    fn remove(&mut self, id: Uuid, mentions: &[Mention]) {
        let Some(number) = self.numbers.remove(&id) else {
            return;
        };
        self.places.remove(&number);
        self.bytes -= CHUNK_PLACE_BYTES;
        for mention in mentions {
            let Some(keyword) = self.keywords.get_mut(&mention.key) else {
                continue;
            };
            for alias in &mention.aliases {
                if let Ok(i) = keyword.aliases.binary_search_by(|(a, _)| a.cmp(alias)) {
                    keyword.aliases[i].1 -= 1;
                    if keyword.aliases[i].1 == 0 {
                        keyword.aliases.remove(i);
                        self.bytes -= alias_bytes(alias);
                    }
                }
            }
            if let Ok(i) = keyword.chunks.binary_search_by_key(&number, |(c, _)| *c) {
                keyword.chunks.remove(i);
                self.bytes -= MENTION_BYTES;
            }
            if keyword.chunks.is_empty() {
                self.keywords.remove(&mention.key);
                self.bytes -= keyword_bytes(&mention.key);
            }
        }
    }
}

// Sizes estimate the heap really used, measured with a counting allocator.

/// A hash map entry of `n` bytes: its control byte, and the room the load
/// factor leaves on average.
const fn slot(n: usize) -> usize {
    (n + 1) * 8 / 5
}

/// Its entries in `numbers` and in `places`.
const CHUNK_PLACE_BYTES: u64 =
    (slot(size_of::<(Uuid, u64)>()) + slot(size_of::<(u64, ChunkPlace)>())) as u64;
/// With the spare room of a growing `Vec`.
const MENTION_BYTES: u64 = (size_of::<(u64, u32)>() * 4 / 3) as u64;
/// An entry in the org's evicted ids.
const EVICTED_ID_BYTES: u64 = slot(size_of::<Uuid>()) as u64;
/// What an `Arc` adds to its value: the two counts.
const ARC_HEADER: usize = 16;
/// The allocations of a session besides its fields, measured.
const SESSION_EXTRA: usize = 200;

fn bytes(fixed: usize, texts: &[&str]) -> u64 {
    (fixed + texts.iter().map(|t| t.len()).sum::<usize>()) as u64
}

fn keyword_bytes(key: &str) -> u64 {
    bytes(slot(size_of::<(String, Keyword)>()), &[key])
}

fn alias_bytes(alias: &str) -> u64 {
    bytes(size_of::<(String, u32)>() * 4 / 3, &[alias])
}

/// The `unassigned` project is not data the local server sent, and stays when
/// all of that is deleted.
fn project_bytes(project: &ProjectRecord) -> u64 {
    match project.local_id {
        Some(_) => bytes(
            size_of::<(Uuid, ProjectRecord)>() + size_of::<(Option<Uuid>, Uuid)>(),
            &[&project.name],
        ),
        None => 0,
    }
}

fn session_bytes(session: &SessionView) -> u64 {
    let SessionRecord { payload, name, .. } = &session.record;
    let transitions = session.transitions.len().next_power_of_two().max(4);
    let own = bytes(
        slot(size_of::<(Uuid, Arc<SessionView>)>())
            + ARC_HEADER
            + size_of::<SessionView>()
            + SESSION_EXTRA
            + transitions * size_of::<StateTransition>(),
        &[
            &payload.executor,
            payload.active_subagent.as_deref().unwrap_or_default(),
            name.as_deref().unwrap_or_default(),
        ],
    );
    own + session.turns.values().map(|t| turn_bytes(t)).sum::<u64>()
}

fn turn_bytes(turn: &TurnRecord) -> u64 {
    let chunks = turn.chunks().iter();
    let chunks = chunks.map(|c| bytes(size_of_val(c), &[&c.text]));
    // Its entries in the session's map, with the `Arc`, and in the org's.
    let entries =
        size_of::<(Uuid, Arc<TurnRecord>)>() * 3 / 2 + ARC_HEADER + slot(size_of::<(Uuid, Uuid)>());
    bytes(
        entries + size_of::<TurnRecord>(),
        &[&turn.head.content_hash],
    ) + chunks.sum::<u64>()
}
