//! AD-13 embedder types: where a model runs, which one it is, and the facts
//! about it that the index depends on.

use thiserror::Error;

/// Models that run on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnPremModel {
    Qwen3_0_6B,
}

/// Only what this build supports, so an unsupported pair cannot be expressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedderType {
    OnPremise(OnPremModel),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    /// Stored on every point.
    pub model_id: &'static str,
    pub dim: u16,
    /// What an embedder may call the model in its replies.
    pub served_names: &'static [&'static str],
    /// What to embed a search with. Stored text gets none.
    pub query_instruction: &'static str,
}

const QWEN3_0_6B: ModelSpec = ModelSpec {
    model_id: "qwen3-embedding-0.6b",
    dim: 1024,
    // The first is its name in `embededmodel/models.conf`.
    served_names: &["qwen3-0.6b", "qwen3-embedding-0.6b"],
    // The model's own. It ranked better than one about coding sessions.
    query_instruction: "Given a web search query, retrieve relevant passages that answer the query",
};

#[derive(Debug, Error, PartialEq, Eq)]
#[error("deployment {deployment:?} with model {model:?}")]
pub struct UnsupportedEmbedder {
    pub deployment: String,
    pub model: String,
}

impl Default for EmbedderType {
    fn default() -> Self {
        Self::OnPremise(OnPremModel::Qwen3_0_6B)
    }
}

impl EmbedderType {
    pub const DEFAULT_DEPLOYMENT: &str = "on_premise";
    pub const DEFAULT_MODEL: &str = QWEN3_0_6B.model_id;

    /// The only way to make one from outside input.
    pub fn parse(deployment: &str, model: &str) -> Result<Self, UnsupportedEmbedder> {
        match (deployment, model) {
            (Self::DEFAULT_DEPLOYMENT, Self::DEFAULT_MODEL) => Ok(Self::default()),
            _ => Err(UnsupportedEmbedder {
                deployment: deployment.into(),
                model: model.into(),
            }),
        }
    }

    pub fn spec(self) -> ModelSpec {
        match self {
            Self::OnPremise(OnPremModel::Qwen3_0_6B) => QWEN3_0_6B,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_one_model_parses() {
        let parsed = EmbedderType::parse("on_premise", "qwen3-embedding-0.6b").unwrap();
        assert_eq!(parsed, EmbedderType::default());
        assert_eq!(parsed.spec().dim, 1024);
        for (deployment, model) in [
            ("on_premise", "qwen3-embedding-4b"),
            ("on_premise", "bge-m3"),
            ("on_premise", "openai/text-embedding-3-small"),
            ("cloud", "openai/text-embedding-3-small"),
            ("cloud", "qwen3-embedding-0.6b"),
            ("hybrid", "qwen3-embedding-0.6b"),
        ] {
            assert!(EmbedderType::parse(deployment, model).is_err(), "{model}");
        }
    }
}
