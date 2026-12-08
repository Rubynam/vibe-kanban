//! JSON request bodies, with errors in the envelope.

use axum::{
    body::Bytes,
    extract::{FromRequest, Request},
    http::StatusCode,
    response::IntoResponse,
};
use serde::de::DeserializeOwned;

use crate::error::ApiError;

/// Like `axum::Json`, but every failure is an [`ApiError`] with a fixed
/// message: serde's own would quote the body, which can hold a secret.
pub struct ApiJson<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for ApiJson<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        let invalid = || ApiError::InvalidArgument {
            field: None,
            message: "the request body is not the JSON object this endpoint expects".into(),
        };
        let body = Bytes::from_request(req, state).await.map_err(|err| {
            match err.into_response().status() {
                StatusCode::PAYLOAD_TOO_LARGE => ApiError::PayloadTooLarge,
                _ => invalid(),
            }
        })?;
        serde_json::from_slice(&body)
            .map(Self)
            .map_err(|_| invalid())
    }
}
