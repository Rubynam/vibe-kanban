//! Hexagonal ports (`RecordStore`, `VectorIndex`, `Embedder`) that adapters implement.

pub mod embedder;
pub mod index_feed;
pub mod record_store;
pub mod vector_index;

pub use embedder::{EmbedMode, Embedder, EmbedderError};
pub use index_feed::{
    Backlog, Change, ChangeKind, ChunkKey, IndexChunk, IndexFeed, IndexLease, Queued,
};
pub use record_store::{
    ChunkLocation, ChunkMention, EvictionCounts, KeywordHit, KeywordLookup, ProjectRecord,
    RecordStore, RecordStoreError, RecordTx, SessionFilter, SessionRecord, SessionView, StoreStats,
    StreamPosition, TurnHead, TurnRecord,
};
pub use vector_index::{Point, Target, VectorHit, VectorIndex, VectorIndexError, VectorQuery};
