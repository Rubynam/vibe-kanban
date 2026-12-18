//! The system of record: projects, sessions, turns, and the keywords derived
//! from them.
//!
//! Every lookup takes the org first (AD-15). Writes go through a [`RecordTx`];
//! the rules about which writes are right are in `services::ingest`.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    auth::ProjectScope,
    domain::{
        Chunk, Mention, Payload, Retention, SessionStatus, StateTransition, chunk_turn, mentions,
    },
    ports::Queued,
};

/// The sources are logged, so they must not carry session text.
#[derive(Debug, Error)]
pub enum RecordStoreError {
    #[error("record store unavailable")]
    Unavailable(#[source] anyhow::Error),
    #[error("record store failed")]
    Other(#[source] anyhow::Error),
    /// The commit would pass the memory cap, and evicting every session that
    /// may go would not make it fit. Nothing was changed.
    #[error("storage is full and nothing can be evicted")]
    Full,
}

type Result<T> = std::result::Result<T, RecordStoreError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRecord {
    pub id: Uuid,
    /// The local server's id. `None` only for the org's `unassigned` project.
    pub local_id: Option<Uuid>,
    pub name: String,
    pub updated_at: DateTime<Utc>,
}

/// The last status event applied to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamPosition {
    pub epoch: Uuid,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    /// The filter record (AD-7) of the session and of each of its chunks:
    /// nothing in it differs between them.
    pub payload: Payload,
    pub name: Option<String>,
    /// `None` until the first status event.
    pub position: Option<StreamPosition>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl SessionRecord {
    pub fn id(&self) -> Uuid {
        self.payload.session_id
    }
}

/// What deciding about a `turn_upserted` needs of the stored turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnHead {
    pub session_id: Uuid,
    pub content_hash: String,
    pub updated_at: DateTime<Utc>,
}

/// A turn. Its text exists only in `chunks` (AD-9). No `Debug`, so it cannot
/// be logged by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct TurnRecord {
    pub id: Uuid,
    pub head: TurnHead,
    pub created_at: DateTime<Utc>,
    chunks: Vec<Chunk>,
    /// Bytes of the joined chunks that are the prompt. `None` without one.
    prompt_len: Option<usize>,
}

impl TurnRecord {
    pub fn new(
        id: Uuid,
        head: TurnHead,
        created_at: DateTime<Utc>,
        prompt: Option<&str>,
        summary: Option<&str>,
    ) -> Self {
        Self {
            id,
            head,
            created_at,
            chunks: chunk_turn(id, prompt, summary),
            prompt_len: prompt.filter(|p| !p.trim().is_empty()).map(str::len),
        }
    }

    /// A turn as a store kept it. `chunks` and `prompt_len` are those of a turn
    /// made by [`new`](Self::new), in `part` order.
    pub fn from_stored(
        id: Uuid,
        head: TurnHead,
        created_at: DateTime<Utc>,
        chunks: Vec<Chunk>,
        prompt_len: Option<usize>,
    ) -> Self {
        Self {
            id,
            head,
            created_at,
            chunks,
            prompt_len,
        }
    }

    /// Gives each part the id it has in `old`, which are those of the stored
    /// turn in `part` order. The vector index knows a chunk by its id.
    pub fn keep_chunk_ids(&mut self, old: impl IntoIterator<Item = Uuid>) {
        for (chunk, id) in self.chunks.iter_mut().zip(old) {
            chunk.id = id;
        }
    }

    /// Bytes of the joined chunks that are the prompt. `None` without one.
    pub fn prompt_len(&self) -> Option<usize> {
        self.prompt_len
    }

    /// In `part` order, so `chunks()[part]` is that part.
    pub fn chunks(&self) -> &[Chunk] {
        &self.chunks
    }

    /// `None` if it was absent or blank.
    pub fn prompt(&self) -> Option<String> {
        let mut text = self.text();
        text.truncate(self.prompt_len?);
        Some(text)
    }

    /// Where the summary starts in the joined chunks, if there is one.
    pub fn summary_start(&self) -> usize {
        self.prompt_len.map_or(0, |len| len + SEPARATOR_LEN)
    }

    /// `None` if it was absent or blank.
    pub fn summary(&self) -> Option<String> {
        let text = self.text();
        let start = self.summary_start();
        text.get(start..).filter(|s| !s.is_empty()).map(Into::into)
    }

    fn text(&self) -> String {
        self.chunks.iter().map(|c| c.text.as_str()).collect()
    }

    /// What the lexical index holds for this turn: each chunk and its mentions.
    pub fn keywords(&self) -> Vec<(&Chunk, Vec<Mention>)> {
        let chunks = self.chunks.iter();
        chunks.map(|c| (c, mentions(&c.text))).collect()
    }
}

/// The `"\n\n"` that `chunk_turn` puts between prompt and summary.
const SEPARATOR_LEN: usize = 2;

/// A session with everything that hangs off it.
#[derive(Clone)]
pub struct SessionView {
    pub record: SessionRecord,
    /// In the order applied. `at` is the sender's clock and may go back.
    pub transitions: Vec<StateTransition>,
    pub turns: BTreeMap<Uuid, Arc<TurnRecord>>,
}

/// The sessions of an org that a reader may see. To any other session a
/// filtered read is blind: it changes nothing in the answer.
#[derive(Clone)]
pub struct SessionFilter {
    pub projects: ProjectScope,
    pub retention: Arc<dyn Retention>,
}

impl SessionFilter {
    pub fn admits(&self, session: &SessionRecord) -> bool {
        self.projects.contains(session.payload.project_id) && self.retention.keeps(&session.payload)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkMention {
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub part: u32,
    /// How often the chunk has the keyword.
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordHit {
    pub key: String,
    /// Never empty. In no particular order.
    pub chunks: Vec<ChunkMention>,
}

/// Keywords and the sessions that mention them, as of one moment: every
/// session named in `keywords` is in `sessions`. The texts are not here, since
/// a common word is in far more sessions than a reader looks at; they come
/// from [`RecordStore::sessions`], as of a later moment.
#[derive(Clone, Default)]
pub struct KeywordLookup {
    pub revision: u64,
    /// In the order asked for, without those that were not found.
    pub keywords: Vec<KeywordHit>,
    pub sessions: HashMap<Uuid, SessionStatus>,
}

/// Where a chunk is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLocation {
    pub chunk_id: Uuid,
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub part: u32,
}

/// Totals over all orgs. Counts only, so they can be published.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// As [`RecordStore::memory_bytes`].
    pub memory_bytes: Option<u64>,
    pub sessions: u64,
    /// Sessions evicted since the store was created, by their status then.
    pub evicted: EvictionCounts,
    /// Commits refused because the store was full.
    pub storage_full: u64,
}

/// Evicted sessions by status. Only these three statuses are ever evicted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvictionCounts {
    pub done: u64,
    pub idle: u64,
    pub failed: u64,
}

impl EvictionCounts {
    /// Counts one more session evicted with `status`.
    pub fn add(&mut self, status: SessionStatus) {
        match status {
            SessionStatus::Done => self.done += 1,
            SessionStatus::Idle => self.idle += 1,
            SessionStatus::Failed => self.failed += 1,
            SessionStatus::Todo | SessionStatus::Pending | SessionStatus::Running => {}
        }
    }

    pub fn total(&self) -> u64 {
        self.done + self.idle + self.failed
    }
}

#[async_trait]
pub trait RecordStore: Send + Sync {
    /// Transactions of one org do not overlap: this waits for the previous one
    /// to end.
    async fn begin(&self, org_id: Uuid) -> Result<Box<dyn RecordTx>>;

    /// Fails if the store cannot answer now.
    async fn check(&self) -> Result<()>;

    async fn session(&self, org_id: Uuid, session_id: Uuid) -> Result<Option<Arc<SessionView>>>;

    /// Those of `ids` that exist and `filter` admits.
    async fn sessions(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
    ) -> Result<HashMap<Uuid, Arc<SessionView>>>;

    async fn project(&self, org_id: Uuid, project_id: Uuid) -> Result<Option<ProjectRecord>>;

    /// The sessions `filter` admits, ordered by `status_since` descending, then
    /// id ascending. `status` limits them to some live statuses. `after` is
    /// the `status_since` and id of the last session already seen.
    async fn list_sessions(
        &self,
        org_id: Uuid,
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: usize,
    ) -> Result<Vec<Arc<SessionView>>>;

    /// Looks up canonical keys, such as those of `domain::query_keys`, in the
    /// sessions `filter` admits. Leaves out keys that more than `max_chunks`
    /// chunks of those sessions mention.
    async fn lookup_keywords(
        &self,
        org_id: Uuid,
        keys: &[String],
        filter: &SessionFilter,
        max_chunks: Option<usize>,
    ) -> Result<KeywordLookup>;

    /// Where those of the chunks `ids` are that exist, in sessions that `filter`
    /// admits and whose status is one of `status`. In no particular order.
    async fn locate_chunks(
        &self,
        org_id: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
    ) -> Result<Vec<ChunkLocation>>;

    /// Every surface form of a canonical key in the org, sorted. Not filtered,
    /// so never show these to a caller.
    async fn aliases(&self, org_id: Uuid, key: &str) -> Result<Vec<String>>;

    /// The number of commits in the org since the store was created.
    async fn revision(&self, org_id: Uuid) -> Result<u64>;

    /// How many chunks there are in the sessions `filter` admits: those
    /// [`lookup_keywords`](Self::lookup_keywords) looks at.
    async fn visible_chunks(&self, org_id: Uuid, filter: &SessionFilter) -> Result<u64>;

    /// Estimated bytes held for all orgs. A store with a memory cap keeps it
    /// at or below the cap after every commit. `None` for a store that does
    /// not keep the data in memory.
    async fn memory_bytes(&self) -> Result<Option<u64>>;

    async fn stats(&self) -> Result<StoreStats>;
}

/// Changes to one org that take effect together at [`commit`](Self::commit),
/// keywords included. Reads see the changes made so far. Dropping it undoes
/// everything.
///
/// A store with a memory cap may evict finished sessions, of any org, in the
/// same commit (`domain::eviction_key` gives the order). It remembers their
/// ids until a `delete_session`, `forget_evicted` or `put_session` of the
/// same id. A store without a cap never evicts.
#[async_trait]
pub trait RecordTx: Send {
    /// The org's revision before this transaction.
    async fn revision(&mut self) -> Result<u64>;

    async fn project(&mut self, id: Uuid) -> Result<Option<ProjectRecord>>;
    /// `None` asks for the `unassigned` project.
    async fn project_by_local_id(&mut self, local: Option<Uuid>) -> Result<Option<ProjectRecord>>;
    async fn put_project(&mut self, project: ProjectRecord) -> Result<()>;
    /// Also deletes the project's sessions, as `delete_session` does.
    async fn delete_project(&mut self, id: Uuid) -> Result<()>;

    async fn session(&mut self, id: Uuid) -> Result<Option<SessionRecord>>;
    /// Keeps the transitions and turns of an existing session.
    async fn put_session(&mut self, session: SessionRecord) -> Result<()>;
    /// Also deletes its transitions, turns and mentions, and the keywords and
    /// aliases nothing else mentions. Forgets the id if it was evicted.
    async fn delete_session(&mut self, id: Uuid) -> Result<()>;
    /// Whether the session was evicted and its id is still remembered. A
    /// store that never evicts answers `false`.
    async fn evicted(&mut self, id: Uuid) -> Result<bool>;
    /// Forgets that the session was evicted, so that it can be created again.
    async fn forget_evicted(&mut self, id: Uuid) -> Result<()>;
    /// The session must exist.
    async fn append_transition(&mut self, session_id: Uuid, t: StateTransition) -> Result<()>;

    async fn turn(&mut self, id: Uuid) -> Result<Option<TurnHead>>;
    /// Replaces the turn and its mentions. Its session must exist, and an
    /// existing turn must be in the same session. A part that the turn already
    /// had keeps its chunk id.
    async fn put_turn(&mut self, turn: TurnRecord) -> Result<()>;

    /// What this transaction has queued for the vector index so far. Nothing
    /// in a store that feeds no index.
    fn queued(&self) -> Queued {
        Queued::default()
    }

    /// Returns the new revision of the org. Each other org that lost
    /// sessions to eviction gets a new revision too. Fails with
    /// [`RecordStoreError::Full`], changing nothing, if the changes raise the
    /// memory used and do not fit under the cap even after evicting.
    async fn commit(self: Box<Self>) -> Result<u64>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::CHUNK_CHAR_BUDGET;

    fn turn(prompt: Option<&str>, summary: Option<&str>) -> TurnRecord {
        let head = TurnHead {
            session_id: Uuid::nil(),
            content_hash: "h".into(),
            updated_at: DateTime::UNIX_EPOCH,
        };
        TurnRecord::new(Uuid::nil(), head, DateTime::UNIX_EPOCH, prompt, summary)
    }

    #[test]
    fn prompt_and_summary_come_back_from_the_chunks() {
        let long = "tìm kiếm phiên ".repeat(CHUNK_CHAR_BUDGET / 5);
        let cases = [
            (Some("xin chào"), Some("done")),
            (Some(long.as_str()), Some(long.as_str())),
            (Some("only\n\nprompt"), None),
            (None, Some("only summary")),
            (None, None),
        ];
        for (prompt, summary) in cases {
            let t = turn(prompt, summary);
            assert_eq!(t.prompt().as_deref(), prompt);
            assert_eq!(t.summary().as_deref(), summary);
        }
        let blank = turn(Some("  "), Some("s"));
        assert_eq!((blank.prompt(), blank.summary()), (None, Some("s".into())));
    }
}
