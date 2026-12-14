//! `SessionQuery`: the one read path over sessions, shared by `/mcp` and REST.

use std::{borrow::Cow, ops::Range};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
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

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub status: Option<Vec<SessionStatus>>,
    pub page: Page,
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
}

#[derive(Debug, Clone)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    /// `None` past [`SEARCH_DEPTH_CAP`].
    pub next: Option<Position>,
    /// Whether every part of the search was there and had all changes. If not,
    /// the same search may find more soon, although nothing is ingested.
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub struct RelatedPage {
    pub source_session_id: Uuid,
    pub hits: Vec<SearchHit>,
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
