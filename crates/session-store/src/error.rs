//! The single error vocabulary of session-store and its JSON envelope.
//!
//! Every error response has the shape
//! `{"error":{"code":"snake_case","message":"…"}}`.

use std::borrow::Cow;

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("{0}")]
    IllegalTransition(String),
    #[error("{0}")]
    EmbedderUnsupported(String),
    #[error("{0}")]
    ForbiddenScope(String),
    #[error("request body exceeds the size limit")]
    PayloadTooLarge,
    #[error("rate limit exceeded")]
    RateLimited { retry_after_secs: u64 },
    #[error("storage is full and nothing can be evicted")]
    StorageFull,
    #[error("{message}")]
    InvalidArgument {
        /// Owned only for argument names the caller made up.
        field: Option<Cow<'static, str>>,
        message: String,
    },
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("a required backend is unavailable, retry later")]
    Unavailable,
    /// Only search by meaning was asked for and it cannot run; `reason` is
    /// a code such as `embedder_unavailable`.
    #[error("{message}")]
    SemanticUnavailable {
        reason: &'static str,
        message: String,
    },
    /// `error`, about one item of a batch. `index` counts from 0.
    #[error("{error}")]
    InBatch { index: usize, error: Box<ApiError> },
    /// The inner message is logged, never returned to the caller.
    #[error("internal error: {0}")]
    Internal(String),
}

impl ApiError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::IllegalTransition(_) => StatusCode::CONFLICT,
            Self::EmbedderUnsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::ForbiddenScope(_) => StatusCode::FORBIDDEN,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::StorageFull => StatusCode::INSUFFICIENT_STORAGE,
            Self::InvalidArgument { .. } => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Unavailable | Self::SemanticUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::InBatch { error, .. } => error.status(),
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::IllegalTransition(_) => "illegal_transition",
            Self::EmbedderUnsupported(_) => "embedder_unsupported",
            Self::ForbiddenScope(_) => "forbidden_scope",
            Self::PayloadTooLarge => "payload_too_large",
            Self::RateLimited { .. } => "rate_limited",
            Self::StorageFull => "storage_full",
            Self::InvalidArgument { .. } => "invalid_argument",
            Self::NotFound(_) => "not_found",
            Self::Unauthorized(_) => "unauthorized",
            Self::Unavailable => "unavailable",
            Self::SemanticUnavailable { .. } => "semantic_unavailable",
            Self::InBatch { error, .. } => error.code(),
            Self::Internal(_) => "internal",
        }
    }

    fn field(&self) -> Option<&str> {
        match self {
            Self::InvalidArgument { field, .. } => field.as_deref(),
            Self::InBatch { error, .. } => error.field(),
            _ => None,
        }
    }

    fn public_message(&self) -> String {
        match self {
            Self::Internal(_) => "internal server error".to_string(),
            Self::InBatch { error, .. } => error.public_message(),
            other => other.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
struct Envelope<'a> {
    error: EnvelopeBody<'a>,
}

#[derive(Debug, Serialize)]
struct EnvelopeBody<'a> {
    code: &'a str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Self::Internal(detail) = &self {
            tracing::error!(code = "internal", detail = %detail, "internal error");
        }
        let body = Envelope {
            error: EnvelopeBody {
                code: self.code(),
                message: self.public_message(),
                field: self.field(),
                index: match &self {
                    Self::InBatch { index, .. } => Some(*index),
                    _ => None,
                },
                reason: match &self {
                    Self::SemanticUnavailable { reason, .. } => Some(reason),
                    _ => None,
                },
            },
        };
        let mut res = (self.status(), Json(body)).into_response();
        if let Self::RateLimited { retry_after_secs } = self {
            res.headers_mut()
                .insert(header::RETRY_AFTER, retry_after_secs.into());
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_statuses_match_the_spine() {
        let cases = [
            (
                ApiError::IllegalTransition("x".into()),
                409,
                "illegal_transition",
            ),
            (
                ApiError::EmbedderUnsupported("x".into()),
                422,
                "embedder_unsupported",
            ),
            (ApiError::ForbiddenScope("x".into()), 403, "forbidden_scope"),
            (ApiError::PayloadTooLarge, 413, "payload_too_large"),
            (
                ApiError::RateLimited {
                    retry_after_secs: 1,
                },
                429,
                "rate_limited",
            ),
            (
                ApiError::InvalidArgument {
                    field: None,
                    message: "x".into(),
                },
                400,
                "invalid_argument",
            ),
            (ApiError::StorageFull, 507, "storage_full"),
            (ApiError::NotFound("x".into()), 404, "not_found"),
            (ApiError::Unauthorized("x".into()), 401, "unauthorized"),
            (ApiError::Unavailable, 503, "unavailable"),
            (ApiError::Internal("x".into()), 500, "internal"),
        ];
        for (err, status, code) in cases {
            assert_eq!(err.status().as_u16(), status);
            assert_eq!(err.code(), code);
        }
    }

    #[test]
    fn internal_detail_is_not_exposed() {
        let err = ApiError::Internal("secret detail".into());
        assert_eq!(err.public_message(), "internal server error");
    }
}
