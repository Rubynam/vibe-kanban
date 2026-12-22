//! AD-13 embedder types: where a model runs, which one it is, and the facts
//! about it that the index depends on.

use serde::Serialize;
use thiserror::Error;

/// Makes an enum of models and its `ALL`, from one list, so a model added to
/// the enum is in `ALL` too.
macro_rules! models {
    ($(#[$meta:meta])* $name:ident { $($model:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($model),+
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$model),+];
        }
    };
}

models! {
    /// Models that run on hardware the deployment operator controls.
    OnPremModel { Qwen3_0_6B }
}

models! {
    /// Models behind a third-party vendor's API, which receives the session
    /// text of every org.
    CloudModel { OpenAiSmall }
}

/// Only what this build supports, so an unsupported pair cannot be expressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedderType {
    OnPremise(OnPremModel),
    Cloud(CloudModel),
}

/// Who runs the model, as API answers name it: [`EmbedderType::deployment`] as
/// a type of its own, so that the generated TypeScript lists the names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum EmbedderDeployment {
    /// Hardware that the deployment operator controls.
    OnPremise,
    /// A vendor, which receives the session text of every org.
    Cloud,
}

impl From<EmbedderType> for EmbedderDeployment {
    fn from(embedder: EmbedderType) -> Self {
        match embedder {
            EmbedderType::OnPremise(_) => Self::OnPremise,
            EmbedderType::Cloud(_) => Self::Cloud,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    /// Stored on every point, and in collection names as [`slug`]. One per
    /// model as served: the same weights on another runtime or quantization
    /// embed differently, so they get a `model_id` of their own.
    pub model_id: &'static str,
    pub dim: u16,
    /// What an embedder may call the model in its replies. The first is sent
    /// as `model` in every request.
    pub served_names: &'static [&'static str],
    /// What to embed a search with, if the model takes one. Stored text gets
    /// none.
    pub query_instruction: Option<&'static str>,
    /// How many texts the adapter puts in one request; at least 1.
    pub texts_per_request: usize,
}

const QWEN3_0_6B: ModelSpec = ModelSpec {
    model_id: "qwen3-embedding-0.6b",
    dim: 1024,
    // The first is its name in `embededmodel/models.conf`.
    served_names: &["qwen3-0.6b", "qwen3-embedding-0.6b"],
    // The model's own. It ranked better than one about coding sessions.
    query_instruction: Some(
        "Given a web search query, retrieve relevant passages that answer the query",
    ),
    // llama-server has two slots, and a request with more texts takes both
    // until it is done: with 8, a search had to wait 1.6 s for its vector, with
    // 1 it waits 0.1 s. The indexer is about 6% slower for it.
    texts_per_request: 1,
};

/// At its native dim: the adapter never sends `dimensions` to truncate it.
const OPENAI_SMALL: ModelSpec = ModelSpec {
    model_id: "openai/text-embedding-3-small",
    dim: 1536,
    served_names: &["text-embedding-3-small"],
    // It embeds queries and stored text alike.
    query_instruction: None,
    // A vendor serves many requests at once, but counts each against its rate
    // limit: one text per request would make indexing slow and invite 429s.
    texts_per_request: 64,
};

#[derive(Debug, Error, PartialEq, Eq)]
#[error("deployment {deployment:?} with model {model:?}")]
pub struct UnsupportedEmbedder {
    pub deployment: String,
    pub model: String,
}

/// `model_id` as it goes in a collection name: lowercase, with every character
/// outside `[a-z0-9-]` turned into `-`.
pub fn slug(model_id: &str) -> String {
    model_id
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '-') => c,
            _ => '-',
        })
        .collect()
}

impl ModelSpec {
    pub fn slug(&self) -> String {
        slug(self.model_id)
    }
}

impl Default for EmbedderType {
    fn default() -> Self {
        Self::OnPremise(OnPremModel::Qwen3_0_6B)
    }
}

impl EmbedderType {
    // docker-compose.yml and .env.example name this default pair too: change
    // all three together.
    pub const DEFAULT_DEPLOYMENT: &str = Self::ON_PREMISE;
    pub const DEFAULT_MODEL: &str = QWEN3_0_6B.model_id;
    const ON_PREMISE: &str = "on_premise";
    const CLOUD: &str = "cloud";

    /// The only way to make one from outside input. A pair parses only if it
    /// is one of [`Self::all`].
    pub fn parse(deployment: &str, model: &str) -> Result<Self, UnsupportedEmbedder> {
        Self::all()
            .find(|t| t.deployment() == deployment && t.spec().model_id == model)
            .ok_or_else(|| UnsupportedEmbedder {
                deployment: deployment.into(),
                model: model.into(),
            })
    }

    /// Every type this build knows.
    pub fn all() -> impl Iterator<Item = Self> {
        // No `_` arm: a new deployment does not compile until it is added below.
        let _ = |t: Self| match t {
            Self::OnPremise(_) | Self::Cloud(_) => (),
        };
        let on_premise = OnPremModel::ALL.iter().copied().map(Self::OnPremise);
        on_premise.chain(CloudModel::ALL.iter().copied().map(Self::Cloud))
    }

    /// As `SESSION_STORE_EMBEDDER_DEPLOYMENT` names it.
    pub fn deployment(self) -> &'static str {
        match self {
            Self::OnPremise(_) => Self::ON_PREMISE,
            Self::Cloud(_) => Self::CLOUD,
        }
    }

    /// A vendor receives the session text of every org (AD-19).
    pub fn is_cloud(self) -> bool {
        matches!(self, Self::Cloud(_))
    }

    pub fn spec(self) -> ModelSpec {
        match self {
            Self::OnPremise(OnPremModel::Qwen3_0_6B) => QWEN3_0_6B,
            Self::Cloud(CloudModel::OpenAiSmall) => OPENAI_SMALL,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn only_listed_pairs_parse() {
        let parsed = EmbedderType::parse("on_premise", "qwen3-embedding-0.6b").unwrap();
        assert_eq!(parsed, EmbedderType::default());
        assert_eq!(parsed.spec().dim, 1024);
        assert!(parsed.spec().query_instruction.is_some());
        assert!(!parsed.is_cloud());

        let parsed = EmbedderType::parse("cloud", "openai/text-embedding-3-small").unwrap();
        assert_eq!(parsed, EmbedderType::Cloud(CloudModel::OpenAiSmall));
        assert!(parsed.is_cloud());
        let spec = parsed.spec();
        assert_eq!(spec.dim, 1536);
        assert_eq!(spec.query_instruction, None);
        assert_eq!(spec.served_names, ["text-embedding-3-small"]);

        for (deployment, model) in [
            ("on_premise", "qwen3-embedding-4b"),
            ("on_premise", "bge-m3"),
            ("on_premise", "openai/text-embedding-3-small"),
            ("cloud", "openai/text-embedding-3-large"),
            ("cloud", "text-embedding-3-small"),
            ("cloud", "qwen3-embedding-0.6b"),
            ("Cloud", "openai/text-embedding-3-small"),
            ("hybrid", "qwen3-embedding-0.6b"),
        ] {
            let err = EmbedderType::parse(deployment, model).unwrap_err();
            assert_eq!(
                (err.deployment.as_str(), err.model.as_str()),
                (deployment, model)
            );
        }
    }

    #[test]
    fn every_type_parses_from_its_own_names() {
        for t in EmbedderType::all() {
            assert_eq!(
                EmbedderType::parse(t.deployment(), t.spec().model_id),
                Ok(t)
            );
        }
    }

    #[test]
    fn answers_name_the_deployment_as_the_config_does() {
        for t in EmbedderType::all() {
            assert_eq!(
                serde_json::to_value(EmbedderDeployment::from(t)).unwrap(),
                t.deployment()
            );
        }
    }

    #[test]
    fn slug_keeps_only_lowercase_letters_digits_and_dashes() {
        assert_eq!(slug("qwen3-embedding-0.6b"), "qwen3-embedding-0-6b");
        assert_eq!(
            slug("openai/text-embedding-3-small"),
            "openai-text-embedding-3-small"
        );
        assert_eq!(slug("BGE-M3_Q8 GGUF"), "bge-m3-q8-gguf");
        assert_eq!(slug("é"), "-");
    }

    #[test]
    fn every_model_has_its_own_slug() {
        let mut seen = HashMap::new();
        for t in EmbedderType::all() {
            let spec = t.spec();
            assert_eq!(spec.slug(), slug(spec.model_id));
            // Qdrant takes names of up to 255 bytes.
            assert!(spec.slug().trim_matches('-').len() > 1, "{t:?}");
            assert!(spec.slug().len() <= 128, "{t:?}");
            if let Some(other) = seen.insert(spec.slug(), t) {
                panic!("{t:?} and {other:?} share the slug {}", spec.slug());
            }
        }
        assert!(seen.contains_key("qwen3-embedding-0-6b"));
        assert!(seen.contains_key("openai-text-embedding-3-small"));
    }

    #[test]
    fn every_model_has_a_request_size_and_a_name_to_send() {
        for t in EmbedderType::all() {
            assert!(t.spec().texts_per_request >= 1, "{t:?}");
            // The adapter sends the first as `model`.
            assert!(!t.spec().served_names.is_empty(), "{t:?}");
        }
        assert_eq!(EmbedderType::default().spec().texts_per_request, 1);
    }
}
