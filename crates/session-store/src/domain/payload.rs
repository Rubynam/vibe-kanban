//! AD-7 typed payload (simplified): the one filter record held next to each
//! session and chunk. Only points in the
//! vector index have the model fields, and nothing has a card yet.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{embedder::ModelSpec, normalizer::NORMALIZER_VERSION, status::SessionStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadKind {
    Chunk,
    SessionCard,
    Keyword,
}

/// Exactly the twelve AD-7 fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payload {
    pub org_id: Uuid,
    pub kind: PayloadKind,
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub status: SessionStatus,
    pub executor: String,
    pub active_subagent: Option<String>,
    pub status_since: DateTime<Utc>,
    pub card_template_version: Option<u32>,
    pub model_id: Option<String>,
    pub dim: Option<u32>,
    pub normalizer_version: u32,
}

impl Payload {
    /// Payload for a chunk. `model_id`, `dim` and `card_template_version` are
    /// `None`; `normalizer_version` is the current Normalizer version.
    pub fn chunk(
        org_id: Uuid,
        session_id: Uuid,
        project_id: Uuid,
        status: SessionStatus,
        executor: impl Into<String>,
        active_subagent: Option<String>,
        status_since: DateTime<Utc>,
    ) -> Self {
        Self {
            org_id,
            kind: PayloadKind::Chunk,
            session_id,
            project_id,
            status,
            executor: executor.into(),
            active_subagent,
            status_since,
            card_template_version: None,
            model_id: None,
            dim: None,
            normalizer_version: NORMALIZER_VERSION,
        }
    }

    /// Names the model that made the vector next to it.
    pub fn with_model(mut self, spec: ModelSpec) -> Self {
        self.model_id = Some(spec.model_id.into());
        self.dim = Some(spec.dim.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::Value;

    use super::*;

    fn sample() -> Payload {
        Payload::chunk(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            SessionStatus::Running,
            "CLAUDE_CODE",
            Some("explorer".to_string()),
            Utc.with_ymd_and_hms(2026, 12, 2, 10, 0, 0).unwrap(),
        )
    }

    #[test]
    fn chunk_json_has_exactly_the_ad7_keys() {
        let json = serde_json::to_value(sample()).unwrap();
        let obj = json.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = vec![
            "org_id",
            "kind",
            "session_id",
            "project_id",
            "status",
            "executor",
            "active_subagent",
            "status_since",
            "card_template_version",
            "model_id",
            "dim",
            "normalizer_version",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!(obj.len(), 12);
        assert_eq!(obj["model_id"], Value::Null);
        assert_eq!(obj["dim"], Value::Null);
        assert_eq!(obj["card_template_version"], Value::Null);
        assert_eq!(obj["kind"], "chunk");
        assert_eq!(obj["status"], "running");
        assert_eq!(obj["normalizer_version"], NORMALIZER_VERSION);
    }

    #[test]
    fn payload_json_round_trip() {
        let p = sample();
        let back: Payload = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);

        let mut none_sub = sample();
        none_sub.active_subagent = None;
        let json = serde_json::to_value(&none_sub).unwrap();
        assert_eq!(json["active_subagent"], Value::Null);
        assert_eq!(serde_json::from_value::<Payload>(json).unwrap(), none_sub);
    }

    #[test]
    fn chunk_maps_each_argument_to_its_field() {
        let at = Utc.with_ymd_and_hms(2026, 12, 2, 10, 0, 0).unwrap();
        let p = sample();
        assert_eq!(p.org_id, Uuid::from_u128(1));
        assert_eq!(p.session_id, Uuid::from_u128(2));
        assert_eq!(p.project_id, Uuid::from_u128(3));
        assert_eq!(p.executor, "CLAUDE_CODE");
        assert_eq!(p.active_subagent.as_deref(), Some("explorer"));
        assert_eq!(p.status_since, at);
        assert_eq!(p.status, SessionStatus::Running);
        assert_eq!(p.kind, PayloadKind::Chunk);
    }

    #[test]
    fn payload_kind_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&PayloadKind::SessionCard).unwrap(),
            "\"session_card\""
        );
        assert_eq!(
            serde_json::to_string(&PayloadKind::Keyword).unwrap(),
            "\"keyword\""
        );
    }
}
