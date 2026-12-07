//! The MCP server handler: four read-only tools, one `SessionQuery` call each.

use std::{
    pin::Pin,
    sync::{Arc, LazyLock},
};

use chrono::Utc;
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::{
        router::tool::{ToolRoute, ToolRouter},
        tool::ToolCallContext,
    },
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CustomRequest, CustomResult,
        ErrorCode, Implementation, JsonObject, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    service::RequestContext,
};
use serde::Deserialize;
use serde_json::Value;
use tracing::Instrument;
use uuid::Uuid;

use super::{
    cursor::{self, CursorKey},
    dto::{
        GetSessionArgs, GetSessionOutput, ListSessionsArgs, ListSessionsOutput,
        RelatedSessionsArgs, RelatedSessionsOutput, SearchSessionsArgs, SearchSessionsOutput,
    },
    map,
};
use crate::{
    auth::AuthContext,
    services::query::{
        GetRequest, ListRequest, Page, QueryError, RelatedRequest, SearchRequest, SessionQuery,
    },
};

const SEARCH: &str = "search_sessions";
const RELATED: &str = "related_sessions";
const GET: &str = "get_session";
const LIST: &str = "list_sessions";

const DEFAULT_LIMIT: u8 = 10;
const DEFAULT_TURNS_LIMIT: u8 = 5;

const INSTRUCTIONS: &str = "Read-only memory of past coding-agent sessions. Search before you \
                            start; results are limited to your token's scope.";

/// The normative tool catalog, in its own order.
static CATALOG: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Catalog {
        tools: Vec<CatalogTool>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct CatalogTool {
        name: String,
        title: String,
        description: String,
        annotations: ToolAnnotations,
        input_schema: JsonObject,
        output_schema: JsonObject,
    }
    let catalog: Catalog = serde_json::from_str(include_str!("tools.schema.json"))
        .expect("tools.schema.json is a valid catalog");
    catalog
        .tools
        .into_iter()
        .map(|t| {
            Tool::new(t.name, t.description, t.input_schema)
                .with_title(t.title)
                .with_raw_output_schema(Arc::new(t.output_schema))
                .with_annotations(t.annotations)
        })
        .collect()
});

type ToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CallToolResponse, ErrorData>> + Send + 'a>>;

#[derive(Clone)]
pub struct SessionStoreMcp {
    query: Arc<dyn SessionQuery>,
    tool_router: Arc<ToolRouter<Self>>,
}

impl SessionStoreMcp {
    pub fn new(query: Arc<dyn SessionQuery>) -> Self {
        let mut tool_router = ToolRouter::new();
        for tool in CATALOG.iter() {
            tool_router.add_route(ToolRoute::new_dyn(tool.clone(), call));
        }
        Self {
            query,
            tool_router: Arc::new(tool_router),
        }
    }

    async fn run(
        &self,
        tool: &str,
        auth: &AuthContext,
        args: Option<JsonObject>,
    ) -> Result<CallToolResult, QueryError> {
        match tool {
            SEARCH => self.search_sessions(auth, args).await,
            RELATED => self.related_sessions(auth, args).await,
            GET => self.get_session(auth, args).await,
            LIST => self.list_sessions(auth, args).await,
            _ => Err(QueryError::Internal(anyhow::anyhow!(
                "catalog tool without a handler"
            ))),
        }
    }

    async fn search_sessions(
        &self,
        auth: &AuthContext,
        args: Option<JsonObject>,
    ) -> Result<CallToolResult, QueryError> {
        let args = SearchSessionsArgs::parse(args)?;
        map::validate_query(&args.query)?;
        let limit = map::validate_limit("limit", args.limit, DEFAULT_LIMIT)?;
        let key = CursorKey::new(
            SEARCH,
            "cursor",
            &(&args.query, &args.status, args.project_id),
        );
        let cursor = args
            .cursor
            .map(|raw| cursor::decode_offset(&key, &raw))
            .transpose()?;

        let request = SearchRequest {
            query: args.query,
            status: args.status,
            page: Page { limit, cursor },
        };
        let page = self
            .query
            .search(&auth.narrow(args.project_id)?, request)
            .await?;
        let now = Utc::now();
        Ok(map::ok_result(&SearchSessionsOutput {
            items: page
                .hits
                .into_iter()
                .map(|hit| map::search_hit(hit, now))
                .collect(),
            next_cursor: page.next.map(|pos| cursor::encode(&key, &pos)),
        }))
    }

    async fn related_sessions(
        &self,
        auth: &AuthContext,
        args: Option<JsonObject>,
    ) -> Result<CallToolResult, QueryError> {
        let args = RelatedSessionsArgs::parse(args)?;
        let limit = map::validate_limit("limit", args.limit, DEFAULT_LIMIT)?;
        let session_id = args
            .session_id
            .or(auth.token_session_id)
            .ok_or_else(|| QueryError::invalid("session_id", "is required for this token"))?;

        let request = RelatedRequest {
            session_id,
            status: args.status,
            limit,
        };
        let page = self
            .query
            .related(&auth.narrow(args.project_id)?, request)
            .await?;
        let now = Utc::now();
        Ok(map::ok_result(&RelatedSessionsOutput {
            source_session_id: page.source_session_id,
            items: page
                .hits
                .into_iter()
                .map(|hit| map::related_hit(hit, now))
                .collect(),
        }))
    }

    async fn get_session(
        &self,
        auth: &AuthContext,
        args: Option<JsonObject>,
    ) -> Result<CallToolResult, QueryError> {
        let args = GetSessionArgs::parse(args)?;
        let limit = map::validate_limit("turns_limit", args.turns_limit, DEFAULT_TURNS_LIMIT)?;
        let key = CursorKey::new(GET, "turns_cursor", &args.session_id);
        let cursor = args
            .turns_cursor
            .map(|raw| cursor::decode_keyset(&key, &raw))
            .transpose()?;

        let request = GetRequest {
            session_id: args.session_id,
            turns: Page { limit, cursor },
        };
        let detail = self.query.get(&auth.narrow(None)?, request).await?;
        Ok(map::ok_result(&GetSessionOutput {
            session: map::session_detail(&detail, Utc::now()),
            transitions: detail.transitions.iter().map(map::transition).collect(),
            turns: detail.turns.iter().map(map::turn).collect(),
            turns_next_cursor: detail.turns_next.map(|pos| cursor::encode(&key, &pos)),
        }))
    }

    async fn list_sessions(
        &self,
        auth: &AuthContext,
        args: Option<JsonObject>,
    ) -> Result<CallToolResult, QueryError> {
        let args = ListSessionsArgs::parse(args)?;
        let limit = map::validate_limit("limit", args.limit, DEFAULT_LIMIT)?;
        let key = CursorKey::new(LIST, "cursor", &(&args.status, args.project_id));
        let cursor = args
            .cursor
            .map(|raw| cursor::decode_keyset(&key, &raw))
            .transpose()?;

        let request = ListRequest {
            status: args.status,
            page: Page { limit, cursor },
        };
        let page = self
            .query
            .list(&auth.narrow(args.project_id)?, request)
            .await?;
        let now = Utc::now();
        Ok(map::ok_result(&ListSessionsOutput {
            items: page
                .sessions
                .into_iter()
                .map(|s| map::list_item(s, now))
                .collect(),
            next_cursor: page.next.map(|pos| cursor::encode(&key, &pos)),
        }))
    }
}

/// Runs one tool. Every `QueryError` becomes an `isError` result; a JSON-RPC
/// error means the auth layer is missing.
fn call(ctx: ToolCallContext<'_, SessionStoreMcp>) -> ToolFuture<'_> {
    Box::pin(async move {
        let auth = map::auth_context(&ctx.request_context)?;
        let (principal, principal_id) = auth.principal.log_fields();
        // Never log arguments or results: they hold session content.
        let span = tracing::info_span!(
            "mcp_tool_call",
            tool = %ctx.name,
            request_id = %Uuid::new_v4(),
            org_id = %auth.org_id,
            principal,
            %principal_id,
        );
        async move {
            let result = ctx.service.run(&ctx.name, &auth, ctx.arguments).await;
            Ok(result
                .unwrap_or_else(|err| {
                    if let QueryError::Unavailable(source) | QueryError::Internal(source) = &err {
                        let detail = format!("{source:#}");
                        tracing::error!(code = map::error_code(&err), detail, "mcp tool failed");
                    }
                    map::error_result(&err)
                })
                .into())
        }
        .instrument(span)
        .await
    })
}

impl ServerHandler for SessionStoreMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "session-store",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        // Not `ToolRouter::list_all`, which sorts by name.
        Ok(ListToolsResult::with_all_items(CATALOG.clone()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool_router.get(name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.tool_router
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    /// rmcp routes a `tools/call` whose params do not deserialize here, as an
    /// unknown method. Answer it like any other bad argument or bad request.
    async fn on_custom_request(
        &self,
        request: CustomRequest,
        _context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        if request.method != "tools/call" {
            return Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                request.method,
                None,
            ));
        }
        let params = request.params.unwrap_or_default();
        let known_tool = params["name"]
            .as_str()
            .is_some_and(|name| self.tool_router.has_route(name));
        let bad_arguments = !matches!(params["arguments"], Value::Null | Value::Object(_));
        if known_tool && bad_arguments {
            let result =
                map::error_result(&QueryError::invalid("arguments", "must be a JSON object"));
            return Ok(CustomResult::new(
                serde_json::to_value(result).expect("tool results serialize"),
            ));
        }
        Err(ErrorData::invalid_params("invalid tools/call params", None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_catalog_tool_has_a_handler() {
        let names: Vec<_> = CATALOG.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, [SEARCH, RELATED, GET, LIST]);
    }
}
