//! Pure domain core (status machine, payload, chunking, Normalizer, snippets); no I/O, never depends on outer layers.

pub mod chunk;
pub mod duration;
pub mod embedder;
pub mod keyword;
pub mod normalizer;
pub mod payload;
pub mod retention;
pub mod snippet;
pub mod status;

pub use chunk::{CHUNK_CHAR_BUDGET, Chunk, chunk_turn};
pub use duration::DurationBucket;
pub use embedder::{
    CloudModel, EmbedderDeployment, EmbedderType, ModelSpec, OnPremModel, UnsupportedEmbedder, slug,
};
pub use keyword::{Mention, mentions};
pub use normalizer::{NORMALIZER_VERSION, Term, TermKind, key_ranges, normalize, query_keys};
pub use payload::{Payload, PayloadKind};
pub use retention::{EvictionKey, KeepAll, Retention, eviction_key};
pub use snippet::{SNIPPET_LEAD, SNIPPET_MAX, SnippetPolicy, snippet};
pub use status::{
    SessionStatus, StateTransition, StatusError, TransitionKind, can_transition, snapshot,
    transition,
};
