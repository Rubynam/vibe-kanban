//! Wire shapes of `POST /v1/orgs/{org_id}/events`. They match
//! `crates/session-store/src/services/ingest.rs::Event`, which denies unknown
//! fields. No `project_*` or `session_moved` event is ever sent: every
//! session goes to the `unassigned` project.
//!
//! No `Debug`: events hold session text.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::status::SessionStatus;

/// The store's body cap is 1 MiB; requests stay at half of it.
pub const MAX_REQUEST_BYTES: usize = 512 * 1024;
/// `{"events":[` … `],"backfill":false}`.
const ENVELOPE_BYTES: usize = 32;
/// An event alone must fit in a request.
pub const MAX_EVENT_BYTES: usize = MAX_REQUEST_BYTES - ENVELOPE_BYTES;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event<'a> {
    SessionUpserted {
        session_id: Uuid,
        /// Always `null`: the `unassigned` project.
        project_id: Option<Uuid>,
        name: Option<&'a str>,
        executor: Option<&'a str>,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
    },
    TurnUpserted {
        session_id: Uuid,
        turn_id: Uuid,
        content_hash: String,
        prompt: Option<&'a str>,
        summary: Option<&'a str>,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
    },
    StatusChanged(StatusEvent),
    SessionDeleted {
        session_id: Uuid,
    },
    StatusSnapshot(StatusEvent),
}

#[derive(Serialize)]
pub struct StatusEvent {
    pub session_id: Uuid,
    pub stream_epoch: Uuid,
    pub seq: u64,
    pub status: SessionStatus,
    pub active_subagent: Option<String>,
    pub at: DateTime<Utc>,
}

impl Event<'_> {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("events serialize")
    }
}

/// Hex SHA-256 of `prompt`, a 0x00 byte, and `summary` (absent = empty).
pub fn content_hash(prompt: Option<&str>, summary: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prompt.unwrap_or_default().as_bytes());
    hasher.update([0u8]);
    hasher.update(summary.unwrap_or_default().as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The request body around already encoded events.
pub fn request_body<'a>(events: impl IntoIterator<Item = &'a [u8]>, backfill: bool) -> Vec<u8> {
    let mut body = b"{\"events\":[".to_vec();
    for (i, event) in events.into_iter().enumerate() {
        if i > 0 {
            body.push(b',');
        }
        body.extend_from_slice(event);
    }
    body.extend_from_slice(if backfill {
        b"],\"backfill\":true}"
    } else {
        b"],\"backfill\":false}"
    });
    body
}

/// Splits events, in order, into runs whose request stays under
/// [`MAX_REQUEST_BYTES`]. Every event must be at most [`MAX_EVENT_BYTES`].
pub fn chunks(sizes: impl IntoIterator<Item = usize>) -> Vec<std::ops::Range<usize>> {
    let mut chunks = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    let mut end = 0;
    for (i, size) in sizes.into_iter().enumerate() {
        let added = size + usize::from(i > start);
        if i > start && bytes + added > MAX_EVENT_BYTES {
            chunks.push(start..i);
            start = i;
            bytes = size;
        } else {
            bytes += added;
        }
        end = i + 1;
    }
    if end > start {
        chunks.push(start..end);
    }
    chunks
}

#[derive(Deserialize)]
pub struct IngestResponse {
    pub results: Vec<ResultBody>,
}

#[derive(Deserialize)]
pub struct ResultBody {
    pub outcome: String,
}

#[derive(Deserialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

/// The `message` is not read: only codes are logged.
#[derive(Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub index: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_separates_prompt_and_summary() {
        assert_eq!(
            content_hash(Some("ab"), None),
            content_hash(Some("ab"), Some(""))
        );
        assert_ne!(
            content_hash(Some("a"), Some("b")),
            content_hash(Some("ab"), None)
        );
        // printf 'p\0s' | shasum -a 256
        assert_eq!(
            content_hash(Some("p"), Some("s")),
            "c6728888e0819810ae217463a9f7963dd296d8afdd570409831ab702276f194b"
        );
        assert_eq!(content_hash(None, None).len(), 64);
    }

    /// The keys of an encoded event, sorted.
    fn key_set(event: Event<'_>) -> (Vec<String>, serde_json::Value) {
        let value: serde_json::Value = serde_json::from_slice(&event.encode()).unwrap();
        let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        (keys, value)
    }

    fn sorted(keys: &[&str]) -> Vec<String> {
        let mut keys: Vec<_> = keys.iter().map(|k| k.to_string()).collect();
        keys.sort();
        keys
    }

    fn status_event() -> StatusEvent {
        StatusEvent {
            session_id: Uuid::nil(),
            stream_epoch: Uuid::nil(),
            seq: 1,
            status: SessionStatus::Pending,
            active_subagent: None,
            at: DateTime::UNIX_EPOCH,
        }
    }

    const STATUS_KEYS: &[&str] = &[
        "kind",
        "session_id",
        "stream_epoch",
        "seq",
        "status",
        "active_subagent",
        "at",
    ];

    #[test]
    fn session_upserted_has_exactly_the_store_fields() {
        let (keys, value) = key_set(Event::SessionUpserted {
            session_id: Uuid::nil(),
            project_id: None,
            name: None,
            executor: Some("CLAUDE_CODE"),
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
        });
        assert_eq!(
            keys,
            sorted(&[
                "kind",
                "session_id",
                "project_id",
                "name",
                "executor",
                "created_at",
                "updated_at"
            ])
        );
        assert_eq!(value["kind"], "session_upserted");
        assert!(value["project_id"].is_null());
    }

    #[test]
    fn turn_upserted_has_exactly_the_store_fields() {
        let (keys, value) = key_set(Event::TurnUpserted {
            session_id: Uuid::nil(),
            turn_id: Uuid::nil(),
            content_hash: content_hash(None, None),
            prompt: None,
            summary: None,
            created_at: DateTime::UNIX_EPOCH,
            updated_at: DateTime::UNIX_EPOCH,
        });
        assert_eq!(
            keys,
            sorted(&[
                "kind",
                "session_id",
                "turn_id",
                "content_hash",
                "prompt",
                "summary",
                "created_at",
                "updated_at"
            ])
        );
        assert_eq!(value["kind"], "turn_upserted");
    }

    #[test]
    fn status_events_have_exactly_the_store_fields() {
        let (keys, value) = key_set(Event::StatusChanged(status_event()));
        assert_eq!(keys, sorted(STATUS_KEYS));
        assert_eq!(value["kind"], "status_changed");
        assert_eq!(value["status"], "pending");
        assert!(value["active_subagent"].is_null());
        let (keys, value) = key_set(Event::StatusSnapshot(status_event()));
        assert_eq!(keys, sorted(STATUS_KEYS));
        assert_eq!(value["kind"], "status_snapshot");
    }

    #[test]
    fn session_deleted_has_exactly_the_store_fields() {
        let (keys, value) = key_set(Event::SessionDeleted {
            session_id: Uuid::nil(),
        });
        assert_eq!(keys, sorted(&["kind", "session_id"]));
        assert_eq!(value["kind"], "session_deleted");
    }

    #[test]
    fn body_and_chunks_stay_under_the_cap() {
        let body = request_body([&b"{}"[..], &b"{}"[..]], true);
        assert_eq!(body, br#"{"events":[{},{}],"backfill":true}"#);
        assert!(request_body([], false).len() <= ENVELOPE_BYTES);

        let sizes = [200 * 1024, 200 * 1024, 200 * 1024, 10, MAX_EVENT_BYTES];
        let chunks = chunks(sizes);
        assert_eq!(chunks, vec![0..2, 2..4, 4..5]);
        for range in chunks {
            let bytes: usize = sizes[range.clone()].iter().sum::<usize>() + range.len() - 1;
            assert!(bytes + ENVELOPE_BYTES <= MAX_REQUEST_BYTES);
        }
        assert!(super::chunks([]).is_empty());
    }
}
