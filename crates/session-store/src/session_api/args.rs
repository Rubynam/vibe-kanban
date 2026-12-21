//! Arguments. Names and limits follow `mcp/tools.schema.json`.

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::{
    domain::SessionStatus,
    services::{
        query::{QueryError, SearchMode},
        search::CLARIFY_ROUND_MAX,
    },
};

const A_UUID: &str = "must be a UUID string";
const A_STRING: &str = "must be a string";
const A_LIMIT: &str = "must be an integer between 1 and 20";
const A_MODE: &str = "must be one of hybrid, keyword, paraphrase";
const A_ROUND: &str = "must be an integer between 0 and 2";
const STATUSES: &str =
    "must be an array of 1 to 6 distinct values from todo, pending, running, idle, failed, done";

const LIMIT_MAX: u8 = 20;
const QUERY_MAX: usize = 500;

/// Longest caller-chosen argument name repeated in an error.
const ARG_NAME_MAX: usize = 64;

// The arguments each call reads: a route has no other parameters, and none
// names the model (AD-19, tested below).
const SEARCH_SESSIONS: &[&str] = &["query", "status", "project_id", "limit", "cursor"];
const SEARCH_TICKETS: &[&str] = &[
    "query",
    "mode",
    "status",
    "project_id",
    "cursor",
    "clarify_round",
];
const RELATED_SESSIONS: &[&str] = &["session_id", "status", "project_id", "limit"];
const GET_SESSION: &[&str] = &["session_id", "turns_limit", "turns_cursor"];
const LIST_SESSIONS: &[&str] = &["status", "project_id", "limit", "cursor"];

/// Arguments as the caller sent them.
pub type Args = Map<String, Value>;

/// An error about an argument whose name the caller chose.
pub fn bad_name(name: &str, reason: &str) -> QueryError {
    let name: String = name.chars().take(ARG_NAME_MAX).collect();
    QueryError::invalid(name, reason)
}

/// Reads arguments one by one, so every shape error names its field.
struct ArgReader(Args);

impl ArgReader {
    fn new(args: Args, known: &[&str]) -> Result<Self, QueryError> {
        if let Some(name) = args.keys().find(|k| !known.contains(&k.as_str())) {
            return Err(bad_name(name, "is not an argument of this tool"));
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

/// Limits are `i64` here; [`validate_limit`] checks the range.
pub struct SearchSessionsArgs {
    pub query: String,
    pub status: Option<Vec<SessionStatus>>,
    pub project_id: Option<Uuid>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

impl SearchSessionsArgs {
    pub fn parse(args: Args) -> Result<Self, QueryError> {
        let mut args = ArgReader::new(args, SEARCH_SESSIONS)?;
        Ok(Self {
            query: args.required("query", A_STRING)?,
            status: args.status()?,
            project_id: args.optional("project_id", A_UUID)?,
            limit: args.optional("limit", A_LIMIT)?,
            cursor: args.optional("cursor", A_STRING)?,
        })
    }
}

/// The REST search body. Page size is fixed, so there is no `limit`.
pub struct SearchTicketsArgs {
    pub query: String,
    pub mode: SearchMode,
    pub status: Option<Vec<SessionStatus>>,
    pub project_id: Option<Uuid>,
    pub cursor: Option<String>,
    /// Clarifying questions already asked for this need, 0..=2.
    pub clarify_round: u8,
}

impl SearchTicketsArgs {
    pub fn parse(args: Args) -> Result<Self, QueryError> {
        let mut args = ArgReader::new(args, SEARCH_TICKETS)?;
        Ok(Self {
            query: args.required("query", A_STRING)?,
            mode: args.optional("mode", A_MODE)?.unwrap_or_default(),
            status: args.status()?,
            project_id: args.optional("project_id", A_UUID)?,
            cursor: args.optional("cursor", A_STRING)?,
            clarify_round: args
                .optional::<u8>("clarify_round", A_ROUND)?
                .map(|round| {
                    (round <= CLARIFY_ROUND_MAX)
                        .then_some(round)
                        .ok_or_else(|| QueryError::invalid("clarify_round", A_ROUND))
                })
                .transpose()?
                .unwrap_or(0),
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
    pub fn parse(args: Args) -> Result<Self, QueryError> {
        let mut args = ArgReader::new(args, RELATED_SESSIONS)?;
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
    pub fn parse(args: Args) -> Result<Self, QueryError> {
        let mut args = ArgReader::new(args, GET_SESSION)?;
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
    pub fn parse(args: Args) -> Result<Self, QueryError> {
        let mut args = ArgReader::new(args, LIST_SESSIONS)?;
        Ok(Self {
            status: args.status()?,
            project_id: args.optional("project_id", A_UUID)?,
            limit: args.optional("limit", A_LIMIT)?,
            cursor: args.optional("cursor", A_STRING)?,
        })
    }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// The arguments of each call, by the name of its MCP tool, or of the
    /// REST body for `search_tickets`.
    const ARGUMENTS: [(&str, &[&str]); 5] = [
        ("search_sessions", SEARCH_SESSIONS),
        ("search_tickets", SEARCH_TICKETS),
        ("related_sessions", RELATED_SESSIONS),
        ("get_session", GET_SESSION),
        ("list_sessions", LIST_SESSIONS),
    ];

    /// Words that would name the embedding model, or a way to override it.
    const MODEL_WORDS: [&str; 4] = ["model", "embed", "dimension", "deployment"];

    fn names_the_model(name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        MODEL_WORDS.iter().any(|word| name.contains(word))
    }

    /// Every property name in `schema`, at any depth.
    fn property_names(schema: &Value, names: &mut Vec<String>) {
        match schema {
            Value::Object(map) => {
                if let Some(Value::Object(properties)) = map.get("properties") {
                    names.extend(properties.keys().cloned());
                }
                map.values().for_each(|v| property_names(v, names));
            }
            Value::Array(items) => items.iter().for_each(|v| property_names(v, names)),
            _ => {}
        }
    }

    /// FR9, AD-19: no REST or MCP parameter selects or overrides the model.
    /// The routes read only [`ARGUMENTS`], and MCP lists only its schema.
    #[test]
    fn no_route_takes_a_model() {
        let catalog: Value =
            serde_json::from_str(include_str!("../mcp/tools.schema.json")).unwrap();
        let tools = catalog["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let input = &tool["inputSchema"];
            // Nothing outside the listed properties is taken.
            assert_eq!(input["additionalProperties"], false, "{name}");
            let schema: BTreeSet<&str> = input["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let (_, read) = ARGUMENTS.iter().find(|(tool, _)| *tool == name).unwrap();
            assert_eq!(schema, read.iter().copied().collect(), "{name}");
            let mut names = Vec::new();
            property_names(input, &mut names);
            assert!(
                !names.iter().any(|n| names_the_model(n)),
                "{name}: {names:?}"
            );
        }
        for (call, names) in ARGUMENTS {
            assert!(
                !names.iter().any(|n| names_the_model(n)),
                "{call}: {names:?}"
            );
            let mut args = Args::new();
            args.insert("model".into(), Value::from("openai/text-embedding-3-small"));
            let err = ArgReader::new(args, names).err().unwrap();
            assert!(err.to_string().contains("model"), "{call}: {err}");
        }
        assert!(names_the_model("embedder_model") && names_the_model("Dimensions"));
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
}
