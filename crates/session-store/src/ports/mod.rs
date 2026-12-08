//! Hexagonal ports (`RecordStore`, `VectorIndex`, `Embedder`) that adapters implement.

pub mod record_store;

pub use record_store::{
    ChunkMention, KeywordHit, KeywordLookup, ProjectRecord, RecordStore, RecordStoreError,
    RecordTx, SessionFilter, SessionRecord, SessionView, StreamPosition, TurnHead, TurnRecord,
};
