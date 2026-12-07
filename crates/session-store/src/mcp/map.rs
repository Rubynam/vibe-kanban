//! Validation, and mapping between `services::query` types and tool results.

use chrono::{DateTime, Utc};
use rmcp::{
    ErrorData, RoleServer,
    model::{CallToolResult, ContentBlock},
    service::RequestContext,
};
use serde::Serialize;

use super::dto::{
    ErrorBody, ErrorEnvelope, SessionDetailDto, SessionHitDto, SessionListItemDto, TransitionDto,
    TurnDto,
};
use crate::{
    auth::AuthContext,
    domain::{
        DurationBucket, SNIPPET_LEAD, SnippetPolicy, StateTransition, TransitionKind, snippet,
    },
    services::query::{QueryError, SearchHit, SessionDetail, SessionSummary, TurnView},
};

const LIMIT_MAX: u8 = 20;
const QUERY_MAX: usize = 500;
const KEYWORDS_MAX: usize = 10;
const KEYWORD_LEN_MAX: usize = 64;

/// The context `require_mcp_auth` stored. rmcp hands over the head of the HTTP
/// request that carried this call, so a legacy session never reuses an older
/// caller's context.
pub fn auth_context(ctx: &RequestContext<RoleServer>) -> Result<AuthContext, ErrorData> {
    ctx.extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<AuthContext>())
        .cloned()
        .ok_or_else(|| ErrorData::internal_error("internal server error", None))
}

/// Out-of-range values are rejected, never clamped.
pub fn validate_limit(
    field: &'static str,
    value: Option<i64>,
    default: u8,
) -> Result<u8, QueryError> {
    let Some(value) = value else {
        return Ok(default);
    };
    u8::try_from(value)
        .ok()
        .filter(|v| (1..=LIMIT_MAX).contains(v))
        .ok_or_else(|| QueryError::invalid(field, format!("must be between 1 and {LIMIT_MAX}")))
}

pub fn validate_query(query: &str) -> Result<(), QueryError> {
    if query.trim().is_empty() {
        return Err(QueryError::invalid("query", "must not be blank"));
    }
    if query.chars().count() > QUERY_MAX {
        return Err(QueryError::invalid(
            "query",
            format!("must be at most {QUERY_MAX} characters"),
        ));
    }
    Ok(())
}

/// `structuredContent` plus one text block with the same JSON.
pub fn ok_result<T: Serialize>(out: &T) -> CallToolResult {
    CallToolResult::structured(serde_json::to_value(out).expect("tool outputs serialize"))
}

/// `isError` with the error envelope as text and no `structuredContent`.
pub fn error_result(err: &QueryError) -> CallToolResult {
    let (field, message) = match err {
        QueryError::InvalidArgument { field, reason } => {
            (Some(field.as_ref()), format!("{field} {reason}"))
        }
        QueryError::ForbiddenScope => (
            None,
            "project_id is outside the scope of this token".to_owned(),
        ),
        QueryError::NotFound => (None, "session not found".to_owned()),
        QueryError::Unavailable(_) => (
            None,
            "session search is temporarily unavailable, retry later".to_owned(),
        ),
        QueryError::Internal(_) => (None, "internal server error".to_owned()),
    };
    let envelope = ErrorEnvelope {
        error: ErrorBody {
            code: error_code(err),
            field,
            message,
        },
    };
    let text = serde_json::to_string(&envelope).expect("error envelopes serialize");
    CallToolResult::error(vec![ContentBlock::text(text)])
}

pub fn error_code(err: &QueryError) -> &'static str {
    match err {
        QueryError::InvalidArgument { .. } => "invalid_argument",
        QueryError::ForbiddenScope => "forbidden_scope",
        QueryError::NotFound => "not_found",
        QueryError::Unavailable(_) => "unavailable",
        QueryError::Internal(_) => "internal",
    }
}

fn prefix(text: &str) -> String {
    snippet(text, SnippetPolicy::Prefix)
}

/// Blank text becomes `null`.
fn nullable(text: Option<&str>) -> Option<String> {
    text.map(prefix).filter(|s| !s.is_empty())
}

/// A window around the earliest lexical match, or the start of the best chunk.
pub fn search_hit(hit: SearchHit, now: DateTime<Utc>) -> SessionHitDto {
    let text = snippet(
        &hit.best_chunk_text,
        SnippetPolicy::Window {
            matches: &hit.match_offsets,
            lead: SNIPPET_LEAD,
        },
    );
    session_hit(hit, text, now)
}

/// The start of the best chunk, or else of the last turn summary.
pub fn related_hit(hit: SearchHit, now: DateTime<Utc>) -> SessionHitDto {
    let text = nullable(Some(&hit.best_chunk_text))
        .or_else(|| nullable(hit.session.last_summary.as_deref()))
        .unwrap_or_default();
    session_hit(hit, text, now)
}

fn session_hit(hit: SearchHit, snippet: String, now: DateTime<Utc>) -> SessionHitDto {
    let s = hit.session;
    SessionHitDto {
        session_id: s.session_id,
        project_id: s.project_id,
        name: nullable(s.name.as_deref()),
        status: s.status,
        executor: s.executor,
        active_subagent: s.active_subagent,
        status_since: s.status_since,
        duration_bucket: DurationBucket::of(now - s.status_since),
        score: hit.score,
        // A shortened keyword would no longer be canonical, so drop long ones.
        matched_keywords: hit
            .matched_keywords
            .into_iter()
            .filter(|k| k.chars().count() <= KEYWORD_LEN_MAX)
            .take(KEYWORDS_MAX)
            .collect(),
        snippet,
    }
}

pub fn list_item(s: SessionSummary, now: DateTime<Utc>) -> SessionListItemDto {
    SessionListItemDto {
        session_id: s.session_id,
        project_id: s.project_id,
        name: nullable(s.name.as_deref()),
        status: s.status,
        executor: s.executor,
        active_subagent: s.active_subagent,
        status_since: s.status_since,
        duration_bucket: DurationBucket::of(now - s.status_since),
        last_summary: nullable(s.last_summary.as_deref()),
    }
}

pub fn session_detail(detail: &SessionDetail, now: DateTime<Utc>) -> SessionDetailDto {
    let s = &detail.session;
    SessionDetailDto {
        session_id: s.session_id,
        project_id: s.project_id,
        project_name: prefix(&detail.project_name),
        name: nullable(s.name.as_deref()),
        status: s.status,
        executor: s.executor.clone(),
        active_subagent: s.active_subagent.clone(),
        status_since: s.status_since,
        duration_bucket: DurationBucket::of(now - s.status_since),
        created_at: detail.created_at,
        updated_at: detail.updated_at,
        last_summary: nullable(s.last_summary.as_deref()),
    }
}

pub fn transition(t: &StateTransition) -> TransitionDto {
    TransitionDto {
        from: t.from,
        to: t.to,
        at: t.at,
        reason: match t.kind {
            TransitionKind::Normal => "event",
            TransitionKind::Resync => "resync",
        },
    }
}

pub fn turn(t: &TurnView) -> TurnDto {
    TurnDto {
        turn_id: t.turn_id,
        created_at: t.created_at,
        prompt_snippet: nullable(t.prompt.as_deref()),
        summary_snippet: nullable(t.summary.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;
    use crate::domain::SessionStatus;

    fn envelope(err: &QueryError) -> Value {
        let result = error_result(err);
        assert_eq!(result.is_error, Some(true));
        assert!(result.structured_content.is_none());
        let [block] = result.content.as_slice() else {
            panic!("one content block");
        };
        serde_json::from_str(&block.as_text().unwrap().text).unwrap()
    }

    /// CT-U-03
    #[test]
    fn every_error_has_its_code_and_hides_its_source() {
        let secret = || anyhow::anyhow!("secret detail");
        let cases = [
            (
                QueryError::invalid("limit", "must be between 1 and 20"),
                "invalid_argument",
            ),
            (QueryError::ForbiddenScope, "forbidden_scope"),
            (QueryError::NotFound, "not_found"),
            (QueryError::Unavailable(secret()), "unavailable"),
            (QueryError::Internal(secret()), "internal"),
        ];
        for (err, code) in cases {
            assert_eq!(error_code(&err), code);
            let body = envelope(&err);
            assert_eq!(body["error"]["code"], code);
            assert!(!body.to_string().contains("secret"));
        }
        assert_eq!(
            envelope(&QueryError::invalid("limit", "must be between 1 and 20")),
            json!({"error": {
                "code": "invalid_argument",
                "field": "limit",
                "message": "limit must be between 1 and 20",
            }})
        );
    }

    #[test]
    fn limits_are_checked_not_clamped() {
        assert_eq!(validate_limit("limit", None, 10).unwrap(), 10);
        for ok in [1, 20] {
            assert_eq!(
                i64::from(validate_limit("limit", Some(ok), 10).unwrap()),
                ok
            );
        }
        for bad in [i64::MIN, -1, 0, 21, 257, i64::MAX] {
            assert!(validate_limit("limit", Some(bad), 10).is_err(), "{bad}");
        }
    }

    #[test]
    fn query_length_counts_code_points() {
        assert!(validate_query(&"ỗ".repeat(500)).is_ok());
        assert!(validate_query(&"ỗ".repeat(501)).is_err());
        assert!(validate_query(" \n ").is_err());
        assert!(validate_query("").is_err());
    }

    #[test]
    fn related_snippet_falls_back_to_the_last_summary() {
        let related = |chunk: &str, summary: Option<&str>| {
            let hit = SearchHit {
                session: SessionSummary {
                    session_id: Uuid::nil(),
                    project_id: Uuid::nil(),
                    name: None,
                    status: SessionStatus::Idle,
                    executor: String::new(),
                    active_subagent: None,
                    status_since: Utc::now(),
                    last_summary: summary.map(str::to_owned),
                },
                score: 0.5,
                matched_keywords: Vec::new(),
                best_chunk_text: chunk.to_owned(),
                match_offsets: Vec::new(),
            };
            related_hit(hit, Utc::now()).snippet
        };
        assert_eq!(related("chunk", Some("summary")), "chunk");
        assert_eq!(related(" \n ", Some("summary")), "summary");
        assert_eq!(related("", Some(" ")), "");
        assert_eq!(related("", None), "");
    }
}
