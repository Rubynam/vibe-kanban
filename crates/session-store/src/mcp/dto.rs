//! Tool arguments and results. Field names and nullability follow
//! `tools.schema.json`.

use chrono::{DateTime, Utc};
use rmcp::model::JsonObject;
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    domain::{DurationBucket, SessionStatus},
    services::query::QueryError,
};

const A_UUID: &str = "must be a UUID string";
const A_STRING: &str = "must be a string";
const A_LIMIT: &str = "must be an integer between 1 and 20";
const STATUSES: &str =
    "must be an array of 1 to 6 distinct values from todo, pending, running, idle, failed, done";

/// Longest caller-chosen argument name repeated in an error.
const ARG_NAME_MAX: usize = 64;

/// Reads arguments one by one, so every shape error names its field.
struct ArgReader(JsonObject);

impl ArgReader {
    fn new(args: Option<JsonObject>, known: &[&str]) -> Result<Self, QueryError> {
        let args = args.unwrap_or_default();
        if let Some(name) = args.keys().find(|k| !known.contains(&k.as_str())) {
            let name: String = name.chars().take(ARG_NAME_MAX).collect();
            return Err(QueryError::invalid(name, "is not an argument of this tool"));
        }
        Ok(Self(args))
    }

    /// `null` counts as absent: agents often send it for optional arguments.
    fn optional<T: DeserializeOwned>(
        &mut self,
        field: &'static str,
        expected: &str,
    ) -> Result<Option<T>, QueryError> {
        match self.0.remove(field) {
            None => Ok(None),
            Some(value) => {
                serde_json::from_value(value).map_err(|_| QueryError::invalid(field, expected))
            }
        }
    }

    fn required<T: DeserializeOwned>(
        &mut self,
        field: &'static str,
        expected: &str,
    ) -> Result<T, QueryError> {
        self.optional(field, expected)?
            .ok_or_else(|| QueryError::invalid(field, format!("is required and {expected}")))
    }

    /// Sorted, so equal filters give equal cursors.
    fn status(&mut self) -> Result<Option<Vec<SessionStatus>>, QueryError> {
        let Some(mut status) = self.optional::<Vec<SessionStatus>>("status", STATUSES)? else {
            return Ok(None);
        };
        let len = status.len();
        status.sort_by_key(|s| s.as_str());
        status.dedup();
        if len == 0 || status.len() != len {
            return Err(QueryError::invalid("status", STATUSES));
        }
        Ok(Some(status))
    }
}

/// Limits are `i64` here; `map::validate_limit` checks the range.
pub struct SearchSessionsArgs {
    pub query: String,
    pub status: Option<Vec<SessionStatus>>,
    pub project_id: Option<Uuid>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

impl SearchSessionsArgs {
    pub fn parse(args: Option<JsonObject>) -> Result<Self, QueryError> {
        let known = ["query", "status", "project_id", "limit", "cursor"];
        let mut args = ArgReader::new(args, &known)?;
        Ok(Self {
            query: args.required("query", A_STRING)?,
            status: args.status()?,
            project_id: args.optional("project_id", A_UUID)?,
            limit: args.optional("limit", A_LIMIT)?,
            cursor: args.optional("cursor", A_STRING)?,
        })
    }
}

pub struct RelatedSessionsArgs {
    pub session_id: Option<Uuid>,
    pub status: Option<Vec<SessionStatus>>,
    pub project_id: Option<Uuid>,
    pub limit: Option<i64>,
}

impl RelatedSessionsArgs {
    pub fn parse(args: Option<JsonObject>) -> Result<Self, QueryError> {
        let known = ["session_id", "status", "project_id", "limit"];
        let mut args = ArgReader::new(args, &known)?;
        Ok(Self {
            session_id: args.optional("session_id", A_UUID)?,
            status: args.status()?,
            project_id: args.optional("project_id", A_UUID)?,
            limit: args.optional("limit", A_LIMIT)?,
        })
    }
}

pub struct GetSessionArgs {
    pub session_id: Uuid,
    pub turns_limit: Option<i64>,
    pub turns_cursor: Option<String>,
}

impl GetSessionArgs {
    pub fn parse(args: Option<JsonObject>) -> Result<Self, QueryError> {
        let known = ["session_id", "turns_limit", "turns_cursor"];
        let mut args = ArgReader::new(args, &known)?;
        Ok(Self {
            session_id: args.required("session_id", A_UUID)?,
            turns_limit: args.optional("turns_limit", A_LIMIT)?,
            turns_cursor: args.optional("turns_cursor", A_STRING)?,
        })
    }
}

pub struct ListSessionsArgs {
    pub status: Option<Vec<SessionStatus>>,
    pub project_id: Option<Uuid>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

impl ListSessionsArgs {
    pub fn parse(args: Option<JsonObject>) -> Result<Self, QueryError> {
        let known = ["status", "project_id", "limit", "cursor"];
        let mut args = ArgReader::new(args, &known)?;
        Ok(Self {
            status: args.status()?,
            project_id: args.optional("project_id", A_UUID)?,
            limit: args.optional("limit", A_LIMIT)?,
            cursor: args.optional("cursor", A_STRING)?,
        })
    }
}

#[derive(Serialize)]
pub struct SessionHitDto {
    pub session_id: Uuid,
    pub project_id: Uuid,
    pub name: Option<String>,
    pub status: SessionStatus,
    pub executor: String,
    pub active_subagent: Option<String>,
    pub status_since: DateTime<Utc>,
    pub duration_bucket: DurationBucket,
    pub score: f32,
    pub matched_keywords: Vec<String>,
    pub snippet: String,
}

#[derive(Serialize)]
pub struct SearchSessionsOutput {
    pub items: Vec<SessionHitDto>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize)]
pub struct RelatedSessionsOutput {
    pub source_session_id: Uuid,
    pub items: Vec<SessionHitDto>,
}

#[derive(Serialize)]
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
pub struct TransitionDto {
    pub from: Option<SessionStatus>,
    pub to: SessionStatus,
    pub at: DateTime<Utc>,
    pub reason: &'static str,
}

#[derive(Serialize)]
pub struct TurnDto {
    pub turn_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub prompt_snippet: Option<String>,
    pub summary_snippet: Option<String>,
}

#[derive(Serialize)]
pub struct GetSessionOutput {
    pub session: SessionDetailDto,
    pub transitions: Vec<TransitionDto>,
    pub turns: Vec<TurnDto>,
    pub turns_next_cursor: Option<String>,
}

#[derive(Serialize)]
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
pub struct ListSessionsOutput {
    pub items: Vec<SessionListItemDto>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize)]
pub struct ErrorEnvelope<'a> {
    pub error: ErrorBody<'a>,
}

#[derive(Serialize)]
pub struct ErrorBody<'a> {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<&'a str>,
    pub message: String,
}
