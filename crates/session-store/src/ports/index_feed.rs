//! What the indexer reads from the record store: the changes that the vector
//! index does not have yet, and everything needed to build it again.

use std::time::Duration;

use async_trait::async_trait;
use uuid::Uuid;

use super::RecordStoreError;
use crate::domain::Payload;

type Result<T> = std::result::Result<T, RecordStoreError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// The filter record of a session changed.
    SessionState,
    /// A chunk is new, or has another text.
    ChunkUpsert,
    ChunkDelete,
    /// A session is gone, with all its chunks.
    SessionPurge,
}

impl ChangeKind {
    pub const ALL: [Self; 4] = [
        Self::SessionState,
        Self::ChunkUpsert,
        Self::ChunkDelete,
        Self::SessionPurge,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionState => "session_state",
            Self::ChunkUpsert => "chunk_upsert",
            Self::ChunkDelete => "chunk_delete",
            Self::SessionPurge => "session_purge",
        }
    }
}

/// How many changes of each kind a batch queued.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Queued {
    pub session_state: u64,
    pub chunk_upsert: u64,
    pub chunk_delete: u64,
    pub session_purge: u64,
}

impl Queued {
    pub fn add(&mut self, kind: ChangeKind, count: u64) {
        *match kind {
            ChangeKind::SessionState => &mut self.session_state,
            ChangeKind::ChunkUpsert => &mut self.chunk_upsert,
            ChangeKind::ChunkDelete => &mut self.chunk_delete,
            ChangeKind::SessionPurge => &mut self.session_purge,
        } += count;
    }
}

/// A chunk by org and id.
pub type ChunkKey = (Uuid, Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub org_id: Uuid,
    pub kind: ChangeKind,
    /// Of the chunk or session.
    pub id: Uuid,
    /// Another one if the same thing changes again.
    pub seq: i64,
    /// How often it failed.
    pub attempts: u32,
}

/// No `Debug`: it holds session text.
#[derive(Clone)]
pub struct IndexChunk {
    pub id: Uuid,
    pub text: String,
    /// Of its session.
    pub payload: Payload,
}

/// The changes that wait, over all orgs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backlog {
    pub waiting: u64,
    /// How long the oldest one waits.
    pub oldest: Duration,
}

#[async_trait]
pub trait IndexFeed: Send + Sync {
    /// The sole right to index. `None` while another process has it.
    async fn lease(&self) -> Result<Option<Box<dyn IndexLease>>>;
    async fn backlog(&self) -> Result<Backlog>;
    /// Whether changes of this org wait. If not, the index has everything that
    /// was committed before the call.
    async fn has_changes(&self, org_id: Uuid) -> Result<bool>;
    /// The collection recorded as built, or being built, from this store, as
    /// [`IndexLease::collection`] says, but without the lease.
    async fn active_collection(&self) -> Result<Option<String>>;
}

/// Held until it is dropped. If the store loses the holder, every call fails.
#[async_trait]
pub trait IndexLease: Send {
    /// The collection built, or being built, from this store.
    async fn collection(&mut self) -> Result<Option<String>>;
    /// Says that an empty `collection` is being built. Removes all changes:
    /// what is read from now on has them.
    async fn start_build(&mut self, collection: &str) -> Result<()>;
    async fn chunk_count(&mut self) -> Result<u64>;
    /// How many `ChunkUpsert`s wait, due or not.
    async fn waiting_chunks(&mut self) -> Result<u64>;
    /// The next chunks after `last`, in a fixed order.
    async fn page(&mut self, last: ChunkKey, limit: u32) -> Result<Vec<ChunkKey>>;

    /// Whether `count` changes are due, or one that has waited for `wait`.
    async fn ready(&mut self, count: u32, wait: Duration) -> Result<bool>;
    /// The oldest changes due that are not `ChunkUpsert`.
    async fn due(&mut self, limit: u32) -> Result<Vec<Change>>;
    /// The oldest `ChunkUpsert`s due. Those of a session that waits for a
    /// purge come after it, or the purge would remove them again.
    async fn due_chunks(&mut self, limit: u32) -> Result<Vec<Change>>;

    /// `None` if the session is gone.
    async fn session(&mut self, org_id: Uuid, id: Uuid) -> Result<Option<Payload>>;
    /// Those that still exist.
    async fn chunks(&mut self, keys: &[ChunkKey]) -> Result<Vec<IndexChunk>>;

    /// Removes these changes, except where there is a newer one.
    async fn done(&mut self, changes: &[Change]) -> Result<()>;
    /// Counts a failed attempt, and makes it due again after `delay`.
    async fn postpone(&mut self, change: &Change, delay: Duration) -> Result<()>;
    /// Queues a chunk that a build could not take.
    async fn queue_chunk(&mut self, key: ChunkKey, delay: Duration) -> Result<()>;
}
