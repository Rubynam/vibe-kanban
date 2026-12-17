//! `SessionQuery`: the one read path over sessions, shared by `/mcp` and REST.

use std::{borrow::Cow, collections::BTreeMap, ops::Range};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    auth::context::ProjectScope,
    domain::{SessionStatus, StateTransition},
};

/// Search never reads past this many fused ranks.
pub const SEARCH_DEPTH_CAP: u16 = 100;

/// The org and project set every query must apply (AD-15). Build it only with
/// `AuthContext::narrow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryScope {
    pub org_id: Uuid,
    /// The projects results may come from: the token's, narrowed by the call.
    pub projects: ProjectScope,
    /// Everything the token may see, before narrowing.
    pub token_projects: ProjectScope,
}

#[derive(Debug, Clone)]
pub struct Page {
    /// 1..=20, already validated.
    pub limit: u8,
    pub cursor: Option<Position>,
}

/// Where the next page starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Position {
    /// Fused-rank offset (search).
    Offset(u16),
    /// The last row of the previous page (list, turns).
    Keyset { at: DateTime<Utc>, id: Uuid },
}

/// The ranked lists a search fuses (AD-H1). The caller chooses them: REST
/// from `mode`, MCP always all three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lists {
    /// Sessions with the query's words.
    pub lexical: bool,
    /// Sessions that share words with the best lexical ones. Needs `lexical`.
    pub graph: bool,
    /// Sessions about the same thing, from the vector index.
    pub semantic: bool,
}

impl Lists {
    /// MCP `search_sessions`.
    pub const ALL: Self = Self {
        lexical: true,
        graph: true,
        semantic: true,
    };

    pub fn of(mode: SearchMode) -> Self {
        Self {
            lexical: mode != SearchMode::Paraphrase,
            graph: false,
            semantic: mode != SearchMode::Keyword,
        }
    }

    /// The name logged for these lists.
    pub fn name(self) -> &'static str {
        match (self.lexical, self.graph, self.semantic) {
            (true, true, true) => "lexical,graph,semantic",
            (true, true, false) => "lexical,graph",
            (true, false, true) => "lexical,semantic",
            (true, false, false) => "lexical",
            (false, _, true) => "semantic",
            (false, _, false) => "none",
        }
    }
}

/// How a REST search finds tickets (AD-H1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// By words and by meaning.
    #[default]
    Hybrid,
    /// By words only.
    Keyword,
    /// By meaning only.
    Paraphrase,
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub status: Option<Vec<SessionStatus>>,
    pub page: Page,
    pub lists: Lists,
    /// Sessions the semantic list may hold; `None` for
    /// `SESSION_STORE_SEMANTIC_MAX_SESSIONS`. Paraphrase mode passes the depth
    /// cap, or it would stop after one page (AD-H5).
    pub semantic_depth: Option<usize>,
    /// Clarifying questions already asked for this need (AD-H9). `Some` asks
    /// for a [`Clarification`] when page 1 finds nothing; MCP passes `None`.
    pub clarify_round: Option<u8>,
}

/// Why the caller should ask the user before searching again (AD-H8), in the
/// order they are checked, after [`GiveUp`](Self::GiveUp).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ClarifyReason {
    /// Matches exist, but the status filter removed them all.
    FilteredOut,
    /// The best similarity is below the threshold, but not below the floor.
    NearMiss,
    /// Hybrid fell back to keywords, and they found nothing.
    SemanticDegraded,
    /// The query is only stopwords or punctuation.
    NoKeywords,
    /// One keyword, and nothing passes.
    TooShort,
    NoMatch,
    /// The questions are used up (AD-H9).
    GiveUp,
}

/// What information would help, most useful first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AskFor {
    ErrorMessage,
    FeatureOrScreen,
    FileOrComponent,
    TimeRange,
    Project,
    Status,
    ExpectedVsActual,
    ExactTerms,
    ConfirmCandidate,
    WidenStatus,
}

impl ClarifyReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FilteredOut => "filtered_out",
            Self::NearMiss => "near_miss",
            Self::SemanticDegraded => "semantic_degraded",
            Self::NoKeywords => "no_keywords",
            Self::TooShort => "too_short",
            Self::NoMatch => "no_match",
            Self::GiveUp => "give_up",
        }
    }

    /// The slots to ask for, as in API-CONTRACT §2.1.
    pub fn ask_for(self) -> &'static [AskFor] {
        use AskFor::*;
        match self {
            Self::FilteredOut => &[WidenStatus],
            Self::NearMiss => &[ConfirmCandidate, FeatureOrScreen, ErrorMessage],
            Self::SemanticDegraded => &[ExactTerms, ErrorMessage],
            Self::NoKeywords => &[FeatureOrScreen, ErrorMessage],
            Self::TooShort => &[FeatureOrScreen, TimeRange, ErrorMessage],
            Self::NoMatch => &[FeatureOrScreen, FileOrComponent, ExpectedVsActual, Project],
            Self::GiveUp => &[],
        }
    }
}

/// A session close to the query but below the threshold. Not a result.
#[derive(Debug, Clone)]
pub struct NearMiss {
    pub session_id: Uuid,
    pub name: Option<String>,
    pub similarity: f64,
    /// Its best chunk.
    pub text: String,
}

/// Codes only, never prose (AD-H7).
#[derive(Debug, Clone)]
pub struct Clarification {
    pub reason: ClarifyReason,
    /// The best similarity seen in scope, even below the threshold.
    pub best_similarity: Option<f64>,
    /// Best first; only for `near_miss`.
    pub candidates: Vec<NearMiss>,
    /// Matches per status that the status filter removed; only for
    /// `filtered_out`.
    pub status_counts: Option<BTreeMap<SessionStatus, u32>>,
}

#[derive(Debug, Clone)]
pub struct RelatedRequest {
    pub session_id: Uuid,
    pub status: Option<Vec<SessionStatus>>,
    pub limit: u8,
}

#[derive(Debug, Clone)]
pub struct GetRequest {
    pub session_id: Uuid,
    pub turns: Page,
}

#[derive(Debug, Clone)]
pub struct ListRequest {
    pub status: Option<Vec<SessionStatus>>,
    pub page: Page,
}

/// Live session fields (AD-4). Text is the stored original; callers shorten it.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub name: Option<String>,
    pub status: SessionStatus,
    pub executor: String,
    pub active_subagent: Option<String>,
    pub status_since: DateTime<Utc>,
    pub last_summary: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub session: SessionSummary,
    pub score: f32,
    /// Canonical surface forms, in rank order.
    pub matched_keywords: Vec<String>,
    pub best_chunk_text: String,
    /// Byte ranges of the lexical matches in `best_chunk_text`.
    pub match_offsets: Vec<Range<usize>>,
    /// Whether a list of words ranked it.
    pub by_keyword: bool,
    /// The cosine of its best chunk, if the semantic list ranked it.
    pub similarity: Option<f64>,
    /// The prompt or answer that holds the match (AD-H6).
    pub content: Option<HitContent>,
}

/// Which part of a turn some text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ContentSource {
    Prompt,
    /// The turn summary.
    Answer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitContent {
    pub source: ContentSource,
    /// The whole part when it is at most 2000 chars, else the chunk's slice of
    /// it. Never blank.
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    /// `None` past [`SEARCH_DEPTH_CAP`].
    pub next: Option<Position>,
    /// Whether every part of the search was there and had all changes. If not,
    /// the same search may find more soon, although nothing is ingested.
    pub complete: bool,
    /// Why the semantic list was asked for but did not run, or `no_keywords`
    /// when only words were asked for and the query has none.
    pub degraded_reason: Option<&'static str>,
    /// `SESSION_STORE_SEMANTIC_MIN_SCORE`.
    pub threshold: f64,
    pub clarification: Option<Clarification>,
}

#[derive(Debug, Clone)]
pub struct RelatedPage {
    pub source_session_id: Uuid,
    pub hits: Vec<SearchHit>,
    /// As in [`SearchPage::complete`]: false when the semantic list is missing
    /// or may be.
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub struct SessionDetail {
    pub session: SessionSummary,
    pub project_name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// The last 10, newest first.
    pub transitions: Vec<StateTransition>,
    /// Ordered by `created_at` descending, then `turn_id` ascending.
    pub turns: Vec<TurnView>,
    pub turns_next: Option<Position>,
}

#[derive(Debug, Clone)]
pub struct TurnView {
    pub turn_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub prompt: Option<String>,
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ListPage {
    pub sessions: Vec<SessionSummary>,
    pub next: Option<Position>,
}

#[derive(Debug, Error)]
pub enum QueryError {
    /// `reason` completes a sentence that starts with the field name, such as
    /// "must be between 1 and 20". `field` is owned only for argument names
    /// the caller made up.
    #[error("invalid argument {field}: {reason}")]
    InvalidArgument {
        field: Cow<'static, str>,
        reason: String,
    },
    #[error("forbidden scope")]
    ForbiddenScope,
    #[error("session not found")]
    NotFound,
    /// The source is logged, so it must not carry query or session text.
    #[error("backend unavailable")]
    Unavailable(#[source] anyhow::Error),
    /// Only meaning was asked for, and the semantic branch cannot run; the
    /// code says why (AD-H4).
    #[error("semantic search unavailable ({0})")]
    SemanticUnavailable(&'static str),
    /// The source is logged, so it must not carry query or session text.
    #[error("internal")]
    Internal(#[source] anyhow::Error),
}

impl QueryError {
    pub fn invalid(field: impl Into<Cow<'static, str>>, reason: impl Into<String>) -> Self {
        Self::InvalidArgument {
            field: field.into(),
            reason: reason.into(),
        }
    }
}

/// Implementations apply `scope` and the org's retention to every read.
///
/// When `scope.token_projects` is `All` and `scope.projects` names a project
/// that is not in `scope.org_id`, the result is [`QueryError::ForbiddenScope`],
/// whether or not the project exists elsewhere: `AuthContext::narrow` cannot
/// check that case without a lookup. In every other case a project that does
/// not exist, such as a deleted one in a token's allowlist, matches nothing.
///
/// A session id that is unknown, in another org, outside the token's projects
/// or past retention is [`QueryError::NotFound`].
#[async_trait]
pub trait SessionQuery: Send + Sync {
    async fn search(
        &self,
        scope: &QueryScope,
        req: SearchRequest,
    ) -> Result<SearchPage, QueryError>;

    /// Resolves the source session in `scope.token_projects` and returns hits
    /// only from `scope.projects`, never the source itself.
    async fn related(
        &self,
        scope: &QueryScope,
        req: RelatedRequest,
    ) -> Result<RelatedPage, QueryError>;

    async fn get(&self, scope: &QueryScope, req: GetRequest) -> Result<SessionDetail, QueryError>;

    /// Ordered by `status_since` descending, then `session_id` ascending.
    async fn list(&self, scope: &QueryScope, req: ListRequest) -> Result<ListPage, QueryError>;
}
