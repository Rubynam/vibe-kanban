//! Turns text into vectors (AD-13).

use async_trait::async_trait;
use thiserror::Error;

use crate::domain::ModelSpec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedMode {
    /// Text that is stored and searched in.
    Passage,
    /// What someone asks. The instruction, for a model that takes one, tells
    /// it what to look for.
    Query { instruction: Option<String> },
}

/// Carries nothing the embedder sent, which could quote session text.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EmbedderError {
    /// The same request may succeed later.
    #[error("embedder unavailable: {0}")]
    Unavailable(&'static str),
    /// It does not take one of these texts. Others may still work.
    #[error("the embedder refused the text with status {status}")]
    Rejected { status: u16 },
    /// 401 or 403: the API key is wrong, revoked or missing, or (403) it may
    /// not use this model or region. Never carries the key.
    #[error("the embedder refused access: check the API key (status {status})")]
    Unauthorized { status: u16 },
    #[error("the embedder does not serve {expected}")]
    WrongModel { expected: &'static str },
    #[error("the embedder returned {actual} dimensions instead of {expected}")]
    DimMismatch { expected: u16, actual: usize },
    /// Probably not an embedder.
    #[error("the embedder sent an unexpected answer: {0}")]
    BadResponse(&'static str),
}

#[async_trait]
pub trait Embedder: Send + Sync {
    fn spec(&self) -> ModelSpec;

    /// One vector of `spec().dim` finite numbers for each text, in the same
    /// order, all from the model in `spec()`. Fails as a whole.
    async fn embed(
        &self,
        texts: &[String],
        mode: &EmbedMode,
    ) -> Result<Vec<Vec<f32>>, EmbedderError>;
}
