//! The read calls as callers see them: argument checks, cursors, snippets and
//! response bodies. `/mcp` and REST both answer with these functions, and each
//! makes one [`SessionQuery`] call.

mod args;
mod body;
mod cursor;

use chrono::Utc;

pub use self::{
    args::{Args, bad_name},
    body::{
        ClarificationDto, GetSessionOutput, ListSessionsOutput, MatchedBy, NearMissDto,
        RelatedSessionsOutput, SearchMetaDto, SearchSessionsOutput, SearchTicketsOutput,
        SessionDetailDto, SessionHitDto, SessionListItemDto, TicketContentDto, TicketDto,
        TicketMatchDto, TicketPageDto, TransitionDto, TurnDto,
    },
};
use self::{
    args::{
        GetSessionArgs, ListSessionsArgs, RelatedSessionsArgs, SearchSessionsArgs,
        SearchTicketsArgs,
    },
    cursor::CursorKey,
};
use crate::{
    auth::AuthContext,
    services::query::{
        GetRequest, ListRequest, Lists, Page, Position, QueryError, RelatedRequest,
        SEARCH_DEPTH_CAP, SearchMode, SearchRequest, SessionQuery,
    },
};

/// The names of the calls. They are MCP tool names, and part of every cursor.
pub const SEARCH: &str = "search_sessions";
pub const RELATED: &str = "related_sessions";
pub const GET: &str = "get_session";
pub const LIST: &str = "list_sessions";
/// The REST ticket search. Its cursors are not valid in MCP, nor the other way.
pub const SEARCH_TICKETS: &str = "sessions_search";

/// REST search pages (AD-H3).
pub const TICKET_PAGE_SIZE: u8 = 10;

const DEFAULT_LIMIT: u8 = 10;
const DEFAULT_TURNS_LIMIT: u8 = 5;

/// Also returns [`SearchPage::complete`](crate::services::query::SearchPage),
/// which is not part of the body.
pub async fn search(
    query: &dyn SessionQuery,
    auth: &AuthContext,
    args: Args,
) -> Result<(SearchSessionsOutput, bool), QueryError> {
    let input = SearchSessionsArgs::parse(args)?;
    args::validate_query(&input.query)?;
    let limit = args::validate_limit("limit", input.limit, DEFAULT_LIMIT)?;
    let key = CursorKey::new(
        SEARCH,
        "cursor",
        &(&input.query, &input.status, input.project_id),
    );
    let cursor = input
        .cursor
        .map(|raw| cursor::decode_offset(&key, &raw))
        .transpose()?;

    let request = SearchRequest {
        query: input.query,
        status: input.status,
        page: Page { limit, cursor },
        lists: Lists::ALL,
        semantic_depth: None,
        clarify_round: None,
    };
    let page = query
        .search(&auth.narrow(input.project_id)?, request)
        .await?;
    let now = Utc::now();
    let output = SearchSessionsOutput {
        items: page
            .hits
            .into_iter()
            .map(|hit| body::search_hit(hit, now))
            .collect(),
        next_cursor: page.next.map(|pos| cursor::encode(&key, &pos)),
    };
    Ok((output, page.complete))
}

/// The REST search: tickets in fixed pages of 10, by `mode`. Also returns
/// [`SearchPage::complete`](crate::services::query::SearchPage).
pub async fn search_tickets(
    query: &dyn SessionQuery,
    auth: &AuthContext,
    args: Args,
) -> Result<(SearchTicketsOutput, bool), QueryError> {
    let input = SearchTicketsArgs::parse(args)?;
    args::validate_query(&input.query)?;
    let key = CursorKey::new(
        SEARCH_TICKETS,
        "cursor",
        &(&input.query, input.mode, &input.status, input.project_id),
    );
    let cursor = input
        .cursor
        .map(|raw| cursor::decode_offset(&key, &raw))
        .transpose()?;
    let offset = match cursor {
        Some(Position::Offset(n)) => n,
        _ => 0,
    };

    let request = SearchRequest {
        query: input.query,
        status: input.status,
        page: Page {
            limit: TICKET_PAGE_SIZE,
            cursor,
        },
        lists: Lists::of(input.mode),
        semantic_depth: (input.mode == SearchMode::Paraphrase)
            .then_some(usize::from(SEARCH_DEPTH_CAP)),
        clarify_round: Some(input.clarify_round),
    };
    let page = query
        .search(&auth.narrow(input.project_id)?, request)
        .await?;
    let effective_mode = match (input.mode, page.degraded_reason) {
        (SearchMode::Hybrid, Some(_)) => SearchMode::Keyword,
        (mode, _) => mode,
    };
    let next_cursor = page.next.map(|pos| cursor::encode(&key, &pos));
    let output = SearchTicketsOutput {
        items: page.hits.into_iter().filter_map(body::ticket).collect(),
        page: TicketPageDto {
            size: TICKET_PAGE_SIZE,
            number: (offset / u16::from(TICKET_PAGE_SIZE) + 1) as u8,
            has_more: next_cursor.is_some(),
            next_cursor,
        },
        meta: SearchMetaDto {
            mode: input.mode,
            effective_mode,
            degraded_reason: page.degraded_reason.map(str::to_owned),
            paraphrase_threshold: page.threshold,
        },
        clarification: page
            .clarification
            .map(|c| body::clarification(c, page.threshold)),
    };
    Ok((output, page.complete))
}

pub async fn related(
    query: &dyn SessionQuery,
    auth: &AuthContext,
    args: Args,
) -> Result<(RelatedSessionsOutput, bool), QueryError> {
    let input = RelatedSessionsArgs::parse(args)?;
    let limit = args::validate_limit("limit", input.limit, DEFAULT_LIMIT)?;
    let session_id = input
        .session_id
        .or(auth.token_session_id)
        .ok_or_else(|| QueryError::invalid("session_id", "is required for this token"))?;

    let request = RelatedRequest {
        session_id,
        status: input.status,
        limit,
    };
    let page = query
        .related(&auth.narrow(input.project_id)?, request)
        .await?;
    let now = Utc::now();
    let output = RelatedSessionsOutput {
        source_session_id: page.source_session_id,
        items: page
            .hits
            .into_iter()
            .map(|hit| body::related_hit(hit, now))
            .collect(),
    };
    Ok((output, page.complete))
}

pub async fn get(
    query: &dyn SessionQuery,
    auth: &AuthContext,
    args: Args,
) -> Result<GetSessionOutput, QueryError> {
    let input = GetSessionArgs::parse(args)?;
    let limit = args::validate_limit("turns_limit", input.turns_limit, DEFAULT_TURNS_LIMIT)?;
    let key = CursorKey::new(GET, "turns_cursor", &input.session_id);
    let cursor = input
        .turns_cursor
        .map(|raw| cursor::decode_keyset(&key, &raw))
        .transpose()?;

    let request = GetRequest {
        session_id: input.session_id,
        turns: Page { limit, cursor },
    };
    let detail = query.get(&auth.narrow(None)?, request).await?;
    Ok(GetSessionOutput {
        session: body::session_detail(&detail, Utc::now()),
        transitions: detail.transitions.iter().map(body::transition).collect(),
        turns: detail.turns.iter().map(body::turn).collect(),
        turns_next_cursor: detail.turns_next.map(|pos| cursor::encode(&key, &pos)),
    })
}

pub async fn list(
    query: &dyn SessionQuery,
    auth: &AuthContext,
    args: Args,
) -> Result<ListSessionsOutput, QueryError> {
    let input = ListSessionsArgs::parse(args)?;
    let limit = args::validate_limit("limit", input.limit, DEFAULT_LIMIT)?;
    let key = CursorKey::new(LIST, "cursor", &(&input.status, input.project_id));
    let cursor = input
        .cursor
        .map(|raw| cursor::decode_keyset(&key, &raw))
        .transpose()?;

    let request = ListRequest {
        status: input.status,
        page: Page { limit, cursor },
    };
    let page = query.list(&auth.narrow(input.project_id)?, request).await?;
    let now = Utc::now();
    Ok(ListSessionsOutput {
        items: page
            .sessions
            .into_iter()
            .map(|s| body::list_item(s, now))
            .collect(),
        next_cursor: page.next.map(|pos| cursor::encode(&key, &pos)),
    })
}

pub fn error_code(err: &QueryError) -> &'static str {
    match err {
        QueryError::InvalidArgument { .. } => "invalid_argument",
        QueryError::ForbiddenScope => "forbidden_scope",
        QueryError::NotFound => "not_found",
        QueryError::Unavailable(_) => "unavailable",
        QueryError::SemanticUnavailable(_) => "semantic_unavailable",
        QueryError::Internal(_) => "internal",
    }
}

/// For the caller, so without the source of the error.
pub fn error_message(err: &QueryError) -> String {
    match err {
        QueryError::InvalidArgument { field, reason } => format!("{field} {reason}"),
        QueryError::ForbiddenScope => "project_id is outside the scope of this token".to_owned(),
        QueryError::NotFound => "session not found".to_owned(),
        QueryError::Unavailable(_) => {
            "session search is temporarily unavailable, retry later".to_owned()
        }
        QueryError::SemanticUnavailable(_) => "search by meaning is not available now".to_owned(),
        QueryError::Internal(_) => "internal server error".to_owned(),
    }
}
