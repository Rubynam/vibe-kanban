//! Response bodies. Names and nullability follow `mcp/tools.schema.json`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    domain::{
        DurationBucket, SNIPPET_LEAD, SessionStatus, SnippetPolicy, StateTransition,
        TransitionKind, snippet,
    },
    services::query::{
        AskFor, Clarification, ClarifyReason, ContentSource, SearchHit, SearchMode, SessionDetail,
        SessionSummary, TurnView,
    },
};

const KEYWORDS_MAX: usize = 10;
const KEYWORD_LEN_MAX: usize = 64;
const NEAR_MISS_SNIPPET_MAX: usize = 160;

/// Scores in f32 read as 0.800000011920929 without rounding.
fn similarity(score: f64) -> f64 {
    (score * 1e6).round() / 1e6
}

/// Rounded, but down if rounding would reach `threshold`: a near miss never
/// reads as the threshold itself.
fn below(score: f64, threshold: f64) -> f64 {
    match similarity(score) {
        s if s >= threshold => (score * 1e6).floor() / 1e6,
        s => s,
    }
}

fn title(name: Option<&str>) -> String {
    nullable(name).unwrap_or_else(|| "_".to_owned())
}

pub fn clarification(c: Clarification, threshold: f64) -> ClarificationDto {
    ClarificationDto {
        reason: c.reason,
        best_similarity: c.best_similarity.map(similarity),
        threshold,
        ask_for: c.reason.ask_for().to_vec(),
        candidates: c
            .candidates
            .into_iter()
            .map(|n| NearMissDto {
                ticket_id: n.session_id,
                title: title(n.name.as_deref()),
                similarity: below(n.similarity, threshold),
                snippet: snippet(&n.text, SnippetPolicy::Prefix)
                    .chars()
                    .take(NEAR_MISS_SNIPPET_MAX)
                    .collect(),
            })
            .collect(),
        status_counts: c.status_counts,
    }
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SessionHitDto {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub name: Option<String>,
    pub status: SessionStatus,
    pub executor: String,
    pub active_subagent: Option<String>,
    pub status_since: DateTime<Utc>,
    pub duration_bucket: DurationBucket,
    /// `f64`, since serde_json writes an `f32` differently as text and as `Value`.
    pub score: f64,
    pub matched_keywords: Vec<String>,
    pub snippet: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SearchSessionsOutput {
    pub items: Vec<SessionHitDto>,
    pub next_cursor: Option<String>,
}

/// A ticket is one session (REST search, AD-H6).
#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TicketDto {
    pub ticket_id: Uuid,
    /// The session name; `"_"` when it has none or it is blank.
    pub title: String,
    pub content: TicketContentDto,
    pub status: SessionStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(rename = "match")]
    #[cfg_attr(feature = "ts", ts(rename = "match"))]
    pub matched: TicketMatchDto,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TicketContentDto {
    pub source: ContentSource,
    /// 1–2000 chars, never blank.
    pub text: String,
}

/// Which list ranked a ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum MatchedBy {
    Keyword,
    Paraphrase,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TicketMatchDto {
    pub by: Vec<MatchedBy>,
    /// Query words as the ticket writes them; empty when found by meaning only.
    pub matched_keywords: Vec<String>,
    /// Cosine similarity, when found by meaning.
    pub similarity: Option<f64>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TicketPageDto {
    /// Always 10.
    pub size: u8,
    /// 1–10.
    pub number: u8,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SearchMetaDto {
    /// The mode asked for.
    pub mode: SearchMode,
    /// The mode that ran: `hybrid` becomes `keyword` without the semantic branch.
    pub effective_mode: SearchMode,
    /// Why the semantic branch did not run, or `no_keywords`.
    pub degraded_reason: Option<String>,
    /// `SESSION_STORE_SEMANTIC_MIN_SCORE`.
    pub paraphrase_threshold: f64,
}

/// Set when the caller should ask the user one question before searching
/// again (AD-H7). Codes only: the caller words the question.
#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ClarificationDto {
    pub reason: ClarifyReason,
    /// The best similarity seen, even below the threshold.
    pub best_similarity: Option<f64>,
    /// `SESSION_STORE_SEMANTIC_MIN_SCORE`.
    pub threshold: f64,
    /// Most useful first.
    pub ask_for: Vec<AskFor>,
    /// Near misses, best first; not results.
    pub candidates: Vec<NearMissDto>,
    /// For `filtered_out`: matches per status that the `status` filter removed.
    pub status_counts: Option<BTreeMap<SessionStatus, u32>>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct NearMissDto {
    pub ticket_id: Uuid,
    /// As `TicketDto.title`.
    pub title: String,
    pub similarity: f64,
    /// At most 160 chars.
    pub snippet: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SearchTicketsOutput {
    pub items: Vec<TicketDto>,
    pub page: TicketPageDto,
    pub meta: SearchMetaDto,
    pub clarification: Option<ClarificationDto>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RelatedSessionsOutput {
    pub source_session_id: Uuid,
    pub items: Vec<SessionHitDto>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SessionDetailDto {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub project_name: String,
    pub name: Option<String>,
    pub status: SessionStatus,
    pub executor: String,
    pub active_subagent: Option<String>,
    pub status_since: DateTime<Utc>,
    pub duration_bucket: DurationBucket,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_summary: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TransitionDto {
    pub from: Option<SessionStatus>,
    pub to: SessionStatus,
    pub at: DateTime<Utc>,
    pub reason: &'static str,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TurnDto {
    pub turn_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub prompt_snippet: Option<String>,
    pub summary_snippet: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct GetSessionOutput {
    pub session: SessionDetailDto,
    pub transitions: Vec<TransitionDto>,
    pub turns: Vec<TurnDto>,
    pub turns_next_cursor: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SessionListItemDto {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub name: Option<String>,
    pub status: SessionStatus,
    pub executor: String,
    pub active_subagent: Option<String>,
    pub status_since: DateTime<Utc>,
    pub duration_bucket: DurationBucket,
    pub last_summary: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ListSessionsOutput {
    pub items: Vec<SessionListItemDto>,
    pub next_cursor: Option<String>,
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
        score: hit.score.into(),
        matched_keywords: keywords(hit.matched_keywords),
        snippet,
    }
}

/// `None` when the hit has no text left to show, e.g. its turn was replaced.
pub fn ticket(hit: SearchHit) -> Option<TicketDto> {
    let content = hit.content?;
    let s = hit.session;
    let mut by = Vec::new();
    if hit.by_keyword {
        by.push(MatchedBy::Keyword);
    }
    if hit.similarity.is_some() {
        by.push(MatchedBy::Paraphrase);
    }
    Some(TicketDto {
        ticket_id: s.session_id,
        title: title(s.name.as_deref()),
        content: TicketContentDto {
            source: content.source,
            text: content.text,
        },
        status: s.status,
        created_at: s.created_at,
        updated_at: s.updated_at,
        matched: TicketMatchDto {
            by,
            matched_keywords: keywords(hit.matched_keywords),
            // The index scores in f32: without rounding, 0.8 would read 0.800000011920929.
            similarity: hit.similarity.map(similarity),
        },
    })
}

/// A shortened keyword would no longer be canonical, so long ones are dropped.
fn keywords(all: Vec<String>) -> Vec<String> {
    all.into_iter()
        .filter(|k| k.chars().count() <= KEYWORD_LEN_MAX)
        .take(KEYWORDS_MAX)
        .collect()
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
    use super::*;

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
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                },
                score: 0.5,
                matched_keywords: Vec::new(),
                best_chunk_text: chunk.to_owned(),
                match_offsets: Vec::new(),
                by_keyword: false,
                similarity: None,
                content: None,
            };
            related_hit(hit, Utc::now()).snippet
        };
        assert_eq!(related("chunk", Some("summary")), "chunk");
        assert_eq!(related(" \n ", Some("summary")), "summary");
        assert_eq!(related("", Some(" ")), "");
        assert_eq!(related("", None), "");
    }
}
