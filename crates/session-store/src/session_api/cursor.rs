//! Opaque page cursors.
//!
//! Cursors are not signed: scope is applied again on every call, so a forged
//! one only reaches data the token can already see.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::services::query::{Position, QueryError, SEARCH_DEPTH_CAP};

const CURSOR_MAX: usize = 512;

/// What a cursor is valid for.
pub struct CursorKey {
    tool: &'static str,
    /// The argument that carries the cursor, named in errors.
    field: &'static str,
    fingerprint: [u8; 16],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    t: String,
    f: [u8; 16],
    p: WirePosition,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WirePosition {
    Offset(u16),
    Keyset(DateTime<Utc>, Uuid),
}

impl CursorKey {
    /// `args` is every argument that decides which rows match, so not `limit`.
    pub fn new(tool: &'static str, field: &'static str, args: &impl Serialize) -> Self {
        let digest = Sha256::digest(serde_json::to_vec(args).expect("arguments serialize"));
        let mut fingerprint = [0; 16];
        fingerprint.copy_from_slice(&digest[..16]);
        Self {
            tool,
            field,
            fingerprint,
        }
    }

    fn invalid(&self) -> QueryError {
        QueryError::invalid(
            self.field,
            "is not valid for this call; pass it back unchanged with the same arguments, or omit it",
        )
    }
}

pub fn encode(key: &CursorKey, pos: &Position) -> String {
    let wire = Wire {
        t: key.tool.to_owned(),
        f: key.fingerprint,
        p: match *pos {
            Position::Offset(n) => WirePosition::Offset(n),
            Position::Keyset { at, id } => WirePosition::Keyset(at, id),
        },
    };
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(&wire).expect("cursors serialize"))
}

/// Accepts only a fused-rank position below the search depth cap.
pub fn decode_offset(key: &CursorKey, raw: &str) -> Result<Position, QueryError> {
    match decode(key, raw)? {
        pos @ Position::Offset(n) if n < SEARCH_DEPTH_CAP => Ok(pos),
        _ => Err(key.invalid()),
    }
}

/// Accepts only a keyset position.
pub fn decode_keyset(key: &CursorKey, raw: &str) -> Result<Position, QueryError> {
    match decode(key, raw)? {
        pos @ Position::Keyset { .. } => Ok(pos),
        Position::Offset(_) => Err(key.invalid()),
    }
}

fn decode(key: &CursorKey, raw: &str) -> Result<Position, QueryError> {
    if raw.len() > CURSOR_MAX {
        return Err(key.invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| key.invalid())?;
    let wire: Wire = serde_json::from_slice(&bytes).map_err(|_| key.invalid())?;
    if wire.t != key.tool || wire.f != key.fingerprint {
        return Err(key.invalid());
    }
    Ok(match wire.p {
        WirePosition::Offset(n) => Position::Offset(n),
        WirePosition::Keyset(at, id) => Position::Keyset { at, id },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(tool: &'static str, args: &str) -> CursorKey {
        CursorKey::new(tool, "cursor", &args)
    }

    fn keyset() -> Position {
        Position::Keyset {
            // Sub-microsecond precision must survive, or keyset paging skips rows.
            at: DateTime::from_timestamp(1_790_000_000, 123_456_789).unwrap(),
            id: Uuid::max(),
        }
    }

    #[test]
    fn round_trip_within_the_length_limit() {
        let key = CursorKey {
            tool: "related_sessions",
            field: "cursor",
            fingerprint: [255; 16],
        };
        let raw = encode(&key, &keyset());
        assert!(raw.len() <= CURSOR_MAX, "{}", raw.len());
        assert_eq!(decode_keyset(&key, &raw).unwrap(), keyset());

        let raw = encode(&key, &Position::Offset(99));
        assert_eq!(decode_offset(&key, &raw).unwrap(), Position::Offset(99));
    }

    #[test]
    fn anything_else_is_an_invalid_argument() {
        let a = key("list_sessions", "a");
        let offset = |n| encode(&a, &Position::Offset(n));
        let results = [
            decode_keyset(&key("list_sessions", "b"), &encode(&a, &keyset())),
            decode_keyset(&key("get_session", "a"), &encode(&a, &keyset())),
            decode_keyset(&a, &offset(10)),
            decode_offset(&a, &encode(&a, &keyset())),
            decode_offset(&a, &offset(SEARCH_DEPTH_CAP)),
            decode_offset(&a, ""),
            decode_offset(&a, "not base64!"),
            decode_offset(&a, &URL_SAFE_NO_PAD.encode("{}")),
            decode_offset(&a, &"A".repeat(CURSOR_MAX + 1)),
        ];
        for (i, result) in results.into_iter().enumerate() {
            assert!(
                matches!(&result, Err(QueryError::InvalidArgument { field, .. }) if field == "cursor"),
                "case {i}: {result:?}"
            );
        }
    }
}
