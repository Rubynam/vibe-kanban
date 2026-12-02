//! Pure domain core (status machine, payload, chunking, Normalizer); no I/O, never depends on outer layers.

pub mod chunk;
pub mod normalizer;
pub mod payload;
pub mod status;

pub use chunk::{CHUNK_CHAR_BUDGET, Chunk, chunk_id, chunk_turn};
pub use normalizer::{NORMALIZER_VERSION, Term, TermKind, normalize, query_keys};
pub use payload::{Payload, PayloadKind};
pub use status::{
    SessionStatus, StateTransition, StatusError, TransitionKind, can_transition, snapshot,
    transition,
};
