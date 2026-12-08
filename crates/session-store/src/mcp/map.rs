//! Mapping between `session_api` and rmcp types.

use rmcp::{
    ErrorData, RoleServer,
    model::{CallToolResult, ContentBlock},
    service::RequestContext,
};
use serde::Serialize;

use crate::{
    auth::AuthContext,
    services::query::QueryError,
    session_api::{error_code, error_message},
};

#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'a str>,
    message: String,
}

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

/// `structuredContent` plus one text block with the same JSON.
pub fn ok_result<T: Serialize>(out: &T) -> CallToolResult {
    CallToolResult::structured(serde_json::to_value(out).expect("tool outputs serialize"))
}

/// `isError` with the error envelope as text and no `structuredContent`.
pub fn error_result(err: &QueryError) -> CallToolResult {
    let field = match err {
        QueryError::InvalidArgument { field, .. } => Some(field.as_ref()),
        _ => None,
    };
    let envelope = ErrorEnvelope {
        error: ErrorBody {
            code: error_code(err),
            field,
            message: error_message(err),
        },
    };
    let text = serde_json::to_string(&envelope).expect("error envelopes serialize");
    CallToolResult::error(vec![ContentBlock::text(text)])
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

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
}
