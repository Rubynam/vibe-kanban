//! [`InMemoryRecordStore`]: records and their lexical index in process memory.
//!
//! Two locks. `writer` is held for a whole transaction, so transactions run
//! one after another. `data` is written only by `commit`, in one go, so a
//! reader sees all of a transaction or nothing of it.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, hash_map::Entry},
    hash::{BuildHasherDefault, Hasher},
    mem::size_of,
    sync::{Arc, RwLock, RwLockReadGuard},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::{Mutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::{
    auth::ports::{SessionLocator, StoreError},
    domain::{Mention, SessionStatus, StateTransition},
    ports::{
        ChunkMention, KeywordHit, KeywordLookup, ProjectRecord, RecordStore, RecordStoreError,
        RecordTx, SessionFilter, SessionRecord, SessionView, TurnHead, TurnRecord,
    },
};

type Result<T> = std::result::Result<T, RecordStoreError>;

#[derive(Default)]
struct Data {
    orgs: HashMap<Uuid, OrgData>,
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
}

impl OrgData {
    fn session(&self, id: Uuid) -> Option<&Arc<SessionView>> {
        self.sessions.get(&id)
    }
}

#[derive(Default)]
pub struct InMemoryRecordStore {
    data: Arc<RwLock<Data>>,
    writer: Arc<Mutex<()>>,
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
            projects: HashMap::new(),
            sessions: HashMap::new(),
            turns: HashMap::new(),
        }))
    }

    async fn session(&self, org_id: Uuid, session_id: Uuid) -> Result<Option<Arc<SessionView>>> {
        let data = read(&self.data);
        let org = data.orgs.get(&org_id);
        Ok(org.and_then(|o| o.session(session_id)).cloned())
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
        let mut visible: HashMap<Uuid, Option<&Arc<SessionView>>> = HashMap::new();
        for key in keys {
            let Some(hit) = org.index.hit(key, max_chunks, |id| {
                let session = visible
                    .entry(id)
                    .or_insert_with(|| org.session(id).filter(|s| filter.admits(&s.record)));
                session.is_some()
            }) else {
                continue;
            };
            for chunk in &hit.chunks {
                if let Entry::Vacant(slot) = found.sessions.entry(chunk.session_id)
                    && let Some(Some(session)) = visible.get(&chunk.session_id)
                {
                    slot.insert(Arc::clone(session));
                }
            }
            found.keywords.push(hit);
        }
        Ok(found)
    }

    async fn revision(&self, org_id: Uuid) -> Result<u64> {
        let data = read(&self.data);
        Ok(data.orgs.get(&org_id).map_or(0, |o| o.revision))
    }

    async fn memory_bytes(&self) -> Result<u64> {
        let data = read(&self.data);
        let orgs = data.orgs.values();
        Ok(orgs.map(|o| o.record_bytes + o.index.bytes).sum())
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
    projects: HashMap<Uuid, Option<ProjectRecord>>,
    sessions: HashMap<Uuid, Option<SessionView>>,
    /// Turns put by this transaction, to their session.
    turns: HashMap<Uuid, Uuid>,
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
        }
        Ok(())
    }

    async fn delete_session(&mut self, id: Uuid) -> Result<()> {
        self.sessions.insert(id, None);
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

    async fn put_turn(&mut self, turn: TurnRecord) -> Result<()> {
        let (id, session_id) = (turn.id, turn.head.session_id);
        let session = self.edit_session(session_id)?;
        session.turns.insert(id, Arc::new(turn));
        self.turns.insert(id, session_id);
        Ok(())
    }

    async fn commit(mut self: Box<Self>) -> Result<u64> {
        // Texts are normalized before the write lock, so that readers wait only
        // for the maps to change. The live data cannot change meanwhile, since
        // this transaction holds `writer`.
        let sessions: Vec<SessionChange> = std::mem::take(&mut self.sessions)
            .into_iter()
            .map(|(id, new)| {
                let old = self.live(|org| org.session(id).cloned());
                SessionChange::new(id, old, new.map(Arc::new))
            })
            .collect();
        let removed: Vec<_> = sessions
            .iter()
            .flat_map(|s| s.removed.iter().map(|t| (t, t.keywords())))
            .collect();
        let added: Vec<_> = sessions
            .iter()
            .flat_map(|s| s.added.iter().map(|t| (t, t.keywords())))
            .collect();

        let mut data = self.data.write().expect("no panic while holding the lock");
        let org = data.orgs.entry(self.org_id).or_default();
        for (id, new) in self.projects {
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
        for (turn, keywords) in &removed {
            org.turns.remove(&turn.id);
            for (chunk, mentions) in keywords {
                org.index.remove(chunk.id, mentions);
            }
        }
        for (turn, keywords) in &added {
            org.turns.insert(turn.id, turn.head.session_id);
            for (chunk, mentions) in keywords {
                let place = ChunkPlace {
                    session_id: turn.head.session_id,
                    turn_id: turn.id,
                    part: chunk.part,
                };
                org.index.add(chunk.id, place, mentions);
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
        org.revision += 1;
        Ok(org.revision)
    }
}

/// A session before and after a transaction.
struct SessionChange {
    id: Uuid,
    new: Option<Arc<SessionView>>,
    old_bytes: u64,
    new_bytes: u64,
    removed: Vec<Arc<TurnRecord>>,
    added: Vec<Arc<TurnRecord>>,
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
                .cloned()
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
#[derive(Default)]
struct Keyword {
    /// Surface form to the number of chunks that have it.
    aliases: Vec<(String, u32)>,
    /// Chunk number to the number of times the keyword is in it.
    chunks: Vec<(u64, u32)>,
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
            aliases: keyword.aliases.iter().map(|(a, _)| a.clone()).collect(),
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
                    self.keywords.entry(mention.key.clone()).or_default()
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

// Sizes count the data itself, not the spare capacity of collections.

const CHUNK_PLACE_BYTES: u64 = (size_of::<(Uuid, u64)>() + size_of::<(u64, ChunkPlace)>()) as u64;
const MENTION_BYTES: u64 = size_of::<(u64, u32)>() as u64;

fn bytes(fixed: usize, texts: &[&str]) -> u64 {
    (fixed + texts.iter().map(|t| t.len()).sum::<usize>()) as u64
}

fn keyword_bytes(key: &str) -> u64 {
    bytes(size_of::<(String, Keyword)>(), &[key])
}

fn alias_bytes(alias: &str) -> u64 {
    bytes(size_of::<(String, u32)>(), &[alias])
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
    let own = bytes(
        size_of::<(Uuid, SessionView)>() + session.transitions.len() * size_of::<StateTransition>(),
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
    // Its entries in the session's map and in the org's.
    let entries = size_of::<(Uuid, Arc<TurnRecord>)>() + size_of::<(Uuid, Uuid)>();
    bytes(
        entries + size_of::<TurnRecord>(),
        &[&turn.head.content_hash],
    ) + chunks.sum::<u64>()
}
