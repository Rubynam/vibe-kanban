//! `/v1/orgs/{org_id}/sessions…`: search, list, get and related (CAP-2). The
//! `session_api` functions do the work; `/mcp` calls the same ones.

use axum::{
    Extension, Json, Router,
    extract::{Path, RawQuery, State, rejection::PathRejection},
    http::{HeaderValue, header},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, map::Entry};
use tower_http::set_header::SetResponseHeaderLayer;
use url::form_urlencoded;
use uuid::Uuid;

use crate::{
    auth::extract::{Authed, SessionsRead},
    error::ApiError,
    http::{Incomplete, json::ApiJson, org_routes},
    ports::RecordStoreError,
    services::query::QueryError,
    session_api::{
        self, Args, GetSessionOutput, ListSessionsOutput, RelatedSessionsOutput,
        SearchTicketsOutput,
    },
    state::AppState,
};

type Reply<T> = Result<Json<T>, ApiError>;

pub fn router(state: &AppState) -> Router<AppState> {
    let routes = Router::new()
        .route("/orgs/{org_id}/sessions", get(list))
        // A POST keeps the query text out of URLs, which proxies log.
        .route("/orgs/{org_id}/sessions/search", post(search))
        .route("/orgs/{org_id}/sessions/{session_id}", get(detail))
        .route("/orgs/{org_id}/sessions/{session_id}/related", get(related));
    // Responses carry session text, which must not stay in a browser's disk cache.
    org_routes(routes, state).route_layer(SetResponseHeaderLayer::overriding(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    ))
}

async fn search(
    State(state): State<AppState>,
    Authed(ctx, _): Authed<SessionsRead>,
    ApiJson(args): ApiJson<Args>,
) -> Result<(Option<Extension<Incomplete>>, Json<SearchTicketsOutput>), ApiError> {
    let (found, complete) = session_api::search_tickets(state.query.as_ref(), &ctx, args).await?;
    Ok(((!complete).then_some(Extension(Incomplete)), Json(found)))
}

async fn list(
    State(state): State<AppState>,
    Authed(ctx, _): Authed<SessionsRead>,
    RawQuery(query): RawQuery,
) -> Reply<ListSessionsOutput> {
    let args = url_args(query, Args::new())?;
    let found = session_api::list(state.query.as_ref(), &ctx, args).await?;
    Ok(Json(found))
}

async fn detail(
    State(state): State<AppState>,
    Authed(ctx, _): Authed<SessionsRead>,
    path: Result<Path<SessionPath>, PathRejection>,
    RawQuery(query): RawQuery,
) -> Reply<GetSessionOutput> {
    let args = url_args(query, path_args(path)?)?;
    let found = session_api::get(state.query.as_ref(), &ctx, args).await?;
    Ok(Json(found))
}

async fn related(
    State(state): State<AppState>,
    Authed(ctx, _): Authed<SessionsRead>,
    path: Result<Path<SessionPath>, PathRejection>,
    RawQuery(query): RawQuery,
) -> Result<(Option<Extension<Incomplete>>, Json<RelatedSessionsOutput>), ApiError> {
    let args = url_args(query, path_args(path)?)?;
    let (found, complete) = session_api::related(state.query.as_ref(), &ctx, args).await?;
    Ok(((!complete).then_some(Extension(Incomplete)), Json(found)))
}

#[derive(Deserialize)]
struct SessionPath {
    session_id: Uuid,
}

/// An id that is not a UUID is answered like any other unknown id.
fn path_args(path: Result<Path<SessionPath>, PathRejection>) -> Result<Args, QueryError> {
    let Path(SessionPath { session_id }) = path.map_err(|_| QueryError::NotFound)?;
    Ok(Args::from_iter([(
        "session_id".to_owned(),
        Value::String(session_id.to_string()),
    )]))
}

/// Adds the arguments of a URL query to `args`, in the form that `session_api`
/// expects. It does the checks, so a value of the wrong form is passed on.
fn url_args(query: Option<String>, mut args: Args) -> Result<Args, QueryError> {
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        let value = match name.as_ref() {
            "status" => value.split(',').collect(),
            "limit" | "turns_limit" => match value.parse::<i64>() {
                Ok(number) => number.into(),
                Err(_) => value.into(),
            },
            _ => value.into(),
        };
        match args.entry(name) {
            Entry::Vacant(slot) => slot.insert(value),
            Entry::Occupied(slot) => {
                return Err(session_api::bad_name(slot.key(), "must be given only once"));
            }
        };
    }
    Ok(args)
}

impl From<QueryError> for ApiError {
    fn from(err: QueryError) -> Self {
        let message = session_api::error_message(&err);
        match err {
            QueryError::InvalidArgument { field, .. } => Self::InvalidArgument {
                field: Some(field),
                message,
            },
            QueryError::ForbiddenScope => Self::ForbiddenScope(message),
            QueryError::NotFound => Self::NotFound(message),
            QueryError::Unavailable(source) => RecordStoreError::Unavailable(source).into(),
            QueryError::SemanticUnavailable(reason) => {
                Self::SemanticUnavailable { reason, message }
            }
            QueryError::Internal(source) => RecordStoreError::Other(source).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;
    use http_body_util::BodyExt;
    use serde_json::json;

    use super::*;

    #[test]
    fn url_arguments_take_the_form_of_json_ones() {
        let args = |query: &str| url_args(Some(query.into()), Args::new());
        assert_eq!(
            Value::Object(args("status=idle,failed&limit=5&cursor=5&project_id=a%20b").unwrap()),
            json!({"status": ["idle", "failed"], "limit": 5, "cursor": "5", "project_id": "a b"})
        );
        assert_eq!(
            Value::Object(args("status=&limit=ten").unwrap()),
            json!({"status": [""], "limit": "ten"})
        );
        assert!(url_args(None, Args::new()).unwrap().is_empty());
        for twice in ["limit=1&limit=1", "status=idle&status=failed"] {
            assert!(args(twice).is_err(), "{twice}");
        }
    }

    #[tokio::test]
    async fn query_errors_keep_their_meaning_and_hide_their_source() {
        let source = || anyhow::anyhow!("secret");
        let cases = [
            (QueryError::invalid("limit", "is bad"), 400),
            (QueryError::ForbiddenScope, 403),
            (QueryError::NotFound, 404),
            (QueryError::Unavailable(source()), 503),
            (QueryError::SemanticUnavailable("deadline"), 503),
            (QueryError::Internal(source()), 500),
        ];
        for (err, status) in cases {
            let code = session_api::error_code(&err);
            let err = ApiError::from(err);
            assert_eq!((err.status().as_u16(), err.code()), (status, code));
            let body = err.into_response().into_body().collect().await.unwrap();
            let body = String::from_utf8(body.to_bytes().to_vec()).unwrap();
            assert!(body.contains(code) && !body.contains("secret"), "{body}");
        }
    }
}
