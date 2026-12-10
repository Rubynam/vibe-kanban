//! A cap on the number of legacy MCP sessions.
//!
//! rmcp answers any `create_session` error with a plain-text 500, so the cap
//! also marks the request it refuses; [`refuse_over_cap`] turns that request's
//! answer into `503 unavailable`.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    extract::Request,
    http::header,
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures::Stream;
use rmcp::{
    model::{ClientJsonRpcMessage, ServerJsonRpcMessage},
    transport::streamable_http_server::{
        SessionId, SessionManager,
        session::{EventStore, ServerSseMessage},
    },
};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::error::ApiError;

/// `Retry-After` on a refused `initialize`.
const RETRY_AFTER_SECS: &str = "60";

tokio::task_local! {
    /// Set by [`CappedSessions::create_session`] when it refuses a session.
    static OVER_CAP: Arc<AtomicBool>;
}

#[derive(Debug, Error)]
pub enum CappedError<E> {
    #[error("the legacy session cap is reached")]
    CapReached,
    #[error(transparent)]
    Inner(#[from] E),
}

/// Wraps a session manager; refuses new sessions once `cap` are open. A
/// session frees its slot when rmcp closes it: on `DELETE`, when its worker
/// ends (idle keep-alive, client gone) or on shutdown.
///
/// Sessions are never restored from elsewhere, so an unknown session id is a
/// `404`, as the legacy protocol expects.
pub struct CappedSessions<M> {
    inner: M,
    cap: usize,
    live: Mutex<HashSet<SessionId>>,
}

impl<M> CappedSessions<M> {
    pub fn new(inner: M, cap: usize) -> Self {
        Self {
            inner,
            cap,
            live: Mutex::default(),
        }
    }
}

impl<M: SessionManager> SessionManager for CappedSessions<M> {
    type Error = CappedError<M::Error>;
    type Transport = M::Transport;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        // Held across the inner call, so two racing handshakes cannot both
        // take the last slot.
        let mut live = self.live.lock().await;
        if live.len() >= self.cap {
            let _ = OVER_CAP.try_with(|flag| flag.store(true, Ordering::SeqCst));
            return Err(CappedError::CapReached);
        }
        let (id, transport) = self.inner.create_session().await?;
        live.insert(id.clone());
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        Ok(self.inner.initialize_session(id, message).await?)
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        Ok(self.inner.has_session(id).await?)
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        let result = self.inner.close_session(id).await;
        self.live.lock().await.remove(id);
        Ok(result?)
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        Ok(self.inner.create_stream(id, message).await?)
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        Ok(self.inner.accept_message(id, message).await?)
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        Ok(self.inner.create_standalone_stream(id).await?)
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        Ok(self.inner.resume(id, last_event_id).await?)
    }

    fn event_store(&self) -> Option<Arc<dyn EventStore>> {
        self.inner.event_store()
    }
}

/// Answers `503 unavailable` when [`CappedSessions`] refused this request's
/// `initialize`. Existing sessions are not affected.
pub async fn refuse_over_cap(req: Request, next: Next) -> Response {
    let flag = Arc::new(AtomicBool::new(false));
    let res = OVER_CAP.scope(flag.clone(), next.run(req)).await;
    if flag.load(Ordering::SeqCst) {
        // Idle sessions close after minutes, not milliseconds.
        let retry_after = [(header::RETRY_AFTER, RETRY_AFTER_SECS)];
        return (retry_after, ApiError::Unavailable).into_response();
    }
    res
}
