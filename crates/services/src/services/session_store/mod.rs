//! Client of session-store (spec 02, story 8a). Triggers fill a SQLite
//! outbox; a background worker sends it, serially per session, with the
//! local server's `sst_` token, and re-sends every session to a store
//! instance that has not had them (CAP-2).
//!
//! Story 8b-1 adds [`auth`]: the user's sign-in to session-store and the
//! read proxy of the Web UI, on with the same three variables.
//! [`readiness`] tells the Web UI which embedder the store runs.

pub mod auth;
pub mod client;
pub mod config;
pub mod events;
pub mod outbox;
pub mod readiness;
pub mod status;
pub mod worker;

#[cfg(test)]
mod tests;

use db::models::session_store::SessionStoreOutbox;
use sqlx::SqlitePool;
use tokio::task::JoinHandle;

pub use self::{
    auth::{AuthStatus, PendingHandoffs, SessionStoreAuth, SessionStoreAuthError},
    config::{ConfigError, SessionStoreConfig},
    worker::{Step, Timing, Worker},
};

/// Reads the config from the env and starts with it; see [`start_with`].
pub async fn start(pool: SqlitePool) -> Option<JoinHandle<()>> {
    start_with(pool, SessionStoreConfig::from_env()).await
}

/// Turns the outbox triggers on or off to match `config`, and spawns the
/// worker when configured. Without a valid config the app works as before.
pub async fn start_with(
    pool: SqlitePool,
    config: Result<Option<SessionStoreConfig>, ConfigError>,
) -> Option<JoinHandle<()>> {
    let config = match config {
        Ok(Some(config)) => config,
        Ok(None) => {
            tracing::info!("session-store not configured; sessions are not sent");
            disable(&pool).await;
            return None;
        }
        Err(err) => {
            tracing::warn!(error = %err, "session-store config invalid; sessions are not sent");
            disable(&pool).await;
            return None;
        }
    };
    if let Err(err) = SessionStoreOutbox::set_enabled(&pool, true).await {
        tracing::error!(error = %err, "failed to enable the session-store outbox");
        return None;
    }
    match Worker::new(pool.clone(), &config, Timing::default()).await {
        Ok(worker) => Some(tokio::spawn(worker.run())),
        Err(err) => {
            tracing::error!(error = %err, "failed to start the session-store client");
            // No reader: the outbox must not fill.
            disable(&pool).await;
            None
        }
    }
}

async fn disable(pool: &SqlitePool) {
    if let Err(err) = SessionStoreOutbox::set_enabled(pool, false).await {
        tracing::error!(error = %err, "failed to disable the session-store outbox");
    }
}
