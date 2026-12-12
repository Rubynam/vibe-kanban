//! Tables of the session-store client (spec 02, story 8a): the outbox that
//! triggers fill, what was last sent per session, and a key/value state. Also
//! the read model of one session, as the client sends it.
//!
//! No `Debug` on rows that hold turn text: they must not reach logs.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, SqliteExecutor, SqlitePool};
use uuid::Uuid;

/// Keys of `session_store_state`.
pub mod state_key {
    /// `'1'` while session-store is configured; gates every trigger.
    pub const ENABLED: &str = "enabled";
    /// A UUID created once per local database.
    pub const STREAM_EPOCH: &str = "stream_epoch";
    /// The store instance (and org) that last received a complete backfill.
    pub const BACKFILLED_INSTANCE: &str = "backfilled_instance";
}

/// What an outbox row names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxKind {
    /// The session's name or executor, or the session itself.
    Session,
    /// One turn, by `turn_id`.
    Turn,
    /// A status step, to `status`.
    Status,
    /// The session was deleted.
    Deleted,
    /// Send the whole session again.
    Full,
}

impl OutboxKind {
    fn parse(kind: &str) -> Option<Self> {
        Some(match kind {
            "session" => Self::Session,
            "turn" => Self::Turn,
            "status" => Self::Status,
            "deleted" => Self::Deleted,
            "full" => Self::Full,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct OutboxRow {
    pub id: i64,
    pub session_id: Uuid,
    kind: String,
    pub turn_id: Option<Uuid>,
    /// The target of a `status` row, as its wire name.
    pub status: Option<String>,
    pub backfill: bool,
    pub at: DateTime<Utc>,
    pub attempts: i64,
}

impl OutboxRow {
    /// `None` only for a kind newer than this binary.
    pub fn kind(&self) -> Option<OutboxKind> {
        OutboxKind::parse(&self.kind)
    }
}

/// What session-store was last told about a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, FromRow)]
pub struct SessionCursor {
    pub last_status: Option<String>,
    pub seq: i64,
}

#[derive(Clone, FromRow)]
pub struct StoreSession {
    pub id: Uuid,
    pub name: Option<String>,
    pub executor: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived: bool,
    pub workspace_updated_at: DateTime<Utc>,
}

/// A turn of a non-dropped coding-agent process.
#[derive(Clone, FromRow)]
pub struct StoreTurn {
    pub id: Uuid,
    pub session_id: Uuid,
    pub prompt: Option<String>,
    pub summary: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The latest non-dropped coding-agent process of a session.
#[derive(Debug, Clone, FromRow)]
pub struct StoreProcess {
    /// `running`, `completed`, `failed` or `killed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

pub struct SessionStoreOutbox;

impl SessionStoreOutbox {
    pub async fn state<'e>(ex: impl SqliteExecutor<'e>, key: &str) -> sqlx::Result<Option<String>> {
        sqlx::query_scalar("SELECT value FROM session_store_state WHERE key = ?")
            .bind(key)
            .fetch_optional(ex)
            .await
    }

    pub async fn set_state<'e>(
        ex: impl SqliteExecutor<'e>,
        key: &str,
        value: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO session_store_state (key, value) VALUES (?, ?)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(ex)
        .await?;
        Ok(())
    }

    /// Turns the triggers on or off. Turning them off also forgets the last
    /// backfill, since changes made meanwhile are not in the outbox.
    pub async fn set_enabled(pool: &SqlitePool, enabled: bool) -> sqlx::Result<()> {
        if enabled {
            return Self::set_state(pool, state_key::ENABLED, "1").await;
        }
        sqlx::query("DELETE FROM session_store_state WHERE key IN (?, ?)")
            .bind(state_key::ENABLED)
            .bind(state_key::BACKFILLED_INSTANCE)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// The stream epoch of this database, created on first use.
    pub async fn stream_epoch(pool: &SqlitePool) -> sqlx::Result<Uuid> {
        sqlx::query("INSERT OR IGNORE INTO session_store_state (key, value) VALUES (?, ?)")
            .bind(state_key::STREAM_EPOCH)
            .bind(Uuid::new_v4().to_string())
            .execute(pool)
            .await?;
        let value = Self::state(pool, state_key::STREAM_EPOCH)
            .await?
            .unwrap_or_default();
        Uuid::parse_str(&value).map_err(|e| sqlx::Error::Decode(Box::new(e)))
    }

    /// The session of the oldest row still to send.
    pub async fn next_pending_session<'e>(
        ex: impl SqliteExecutor<'e>,
    ) -> sqlx::Result<Option<Uuid>> {
        sqlx::query_scalar(
            "SELECT session_id FROM session_store_outbox
             WHERE dead_at IS NULL ORDER BY id LIMIT 1",
        )
        .fetch_optional(ex)
        .await
    }

    /// The rows still to send for a session, oldest first.
    pub async fn pending_rows<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
    ) -> sqlx::Result<Vec<OutboxRow>> {
        sqlx::query_as(
            "SELECT id, session_id, kind, turn_id, status, backfill, at, attempts
             FROM session_store_outbox
             WHERE session_id = ? AND dead_at IS NULL
             ORDER BY id",
        )
        .bind(session_id)
        .fetch_all(ex)
        .await
    }

    /// The newest row still to send, of any session.
    pub async fn max_pending_id<'e>(ex: impl SqliteExecutor<'e>) -> sqlx::Result<Option<i64>> {
        sqlx::query_scalar("SELECT MAX(id) FROM session_store_outbox WHERE dead_at IS NULL")
            .fetch_one(ex)
            .await
    }

    pub async fn count_pending<'e>(ex: impl SqliteExecutor<'e>) -> sqlx::Result<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM session_store_outbox WHERE dead_at IS NULL")
            .fetch_one(ex)
            .await
    }

    /// Deletes the rows of a session up to `id`, once they are delivered.
    pub async fn delete_delivered<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
        up_to: i64,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "DELETE FROM session_store_outbox
             WHERE session_id = ? AND id <= ? AND dead_at IS NULL",
        )
        .bind(session_id)
        .bind(up_to)
        .execute(ex)
        .await?;
        Ok(())
    }

    /// Deletes the rows of every session up to `id`, after a backfill.
    pub async fn delete_all_delivered<'e>(
        ex: impl SqliteExecutor<'e>,
        up_to: i64,
    ) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM session_store_outbox WHERE id <= ? AND dead_at IS NULL")
            .bind(up_to)
            .execute(ex)
            .await?;
        Ok(())
    }

    /// Dead-letters the rows of a session from `from` to `to`: they are kept,
    /// and never sent.
    pub async fn dead_letter<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
        from: i64,
        to: i64,
        error_code: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE session_store_outbox
             SET dead_at = datetime('now', 'subsec'), error_code = ?
             WHERE session_id = ? AND id BETWEEN ? AND ? AND dead_at IS NULL",
        )
        .bind(error_code)
        .bind(session_id)
        .bind(from)
        .bind(to)
        .execute(ex)
        .await?;
        Ok(())
    }

    /// Counts one more `storage_full` answer for a row; returns the count.
    pub async fn bump_attempts<'e>(ex: impl SqliteExecutor<'e>, id: i64) -> sqlx::Result<i64> {
        sqlx::query_scalar(
            "UPDATE session_store_outbox SET attempts = attempts + 1
             WHERE id = ? RETURNING attempts",
        )
        .bind(id)
        .fetch_one(ex)
        .await
    }

    /// Queues a send of the whole session.
    pub async fn queue_full<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
        backfill: bool,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO session_store_outbox (session_id, kind, backfill) VALUES (?, 'full', ?)",
        )
        .bind(session_id)
        .bind(backfill)
        .execute(ex)
        .await?;
        Ok(())
    }

    pub async fn cursor<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
    ) -> sqlx::Result<SessionCursor> {
        let cursor = sqlx::query_as(
            "SELECT last_status, seq FROM session_store_session WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_optional(ex)
        .await?;
        Ok(cursor.unwrap_or_default())
    }

    pub async fn save_cursor<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
        cursor: &SessionCursor,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO session_store_session (session_id, last_status, seq) VALUES (?, ?, ?)
             ON CONFLICT (session_id) DO UPDATE
             SET last_status = excluded.last_status, seq = excluded.seq",
        )
        .bind(session_id)
        .bind(&cursor.last_status)
        .bind(cursor.seq)
        .execute(ex)
        .await?;
        Ok(())
    }

    pub async fn delete_cursor<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
    ) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM session_store_session WHERE session_id = ?")
            .bind(session_id)
            .execute(ex)
            .await?;
        Ok(())
    }

    /// Forgets what was sent about sessions that no longer exist.
    pub async fn prune_cursors<'e>(ex: impl SqliteExecutor<'e>) -> sqlx::Result<()> {
        sqlx::query(
            "DELETE FROM session_store_session
             WHERE session_id NOT IN (SELECT id FROM sessions)",
        )
        .execute(ex)
        .await?;
        Ok(())
    }

    /// Every local session, oldest first.
    pub async fn session_ids<'e>(ex: impl SqliteExecutor<'e>) -> sqlx::Result<Vec<Uuid>> {
        sqlx::query_scalar("SELECT id FROM sessions ORDER BY created_at, rowid")
            .fetch_all(ex)
            .await
    }

    pub async fn session<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
    ) -> sqlx::Result<Option<StoreSession>> {
        sqlx::query_as(
            "SELECT s.id, s.name, s.executor, s.created_at, s.updated_at,
                    w.archived, w.updated_at AS workspace_updated_at
             FROM sessions s JOIN workspaces w ON w.id = s.workspace_id
             WHERE s.id = ?",
        )
        .bind(session_id)
        .fetch_optional(ex)
        .await
    }

    /// The turns of a session, oldest first.
    pub async fn turns<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
    ) -> sqlx::Result<Vec<StoreTurn>> {
        sqlx::query_as(
            "SELECT cat.id, ep.session_id, cat.prompt, cat.summary,
                    cat.created_at, cat.updated_at
             FROM coding_agent_turns cat
             JOIN execution_processes ep ON ep.id = cat.execution_process_id
             WHERE ep.session_id = ? AND ep.run_reason = 'codingagent' AND ep.dropped = 0
             ORDER BY cat.created_at, cat.rowid",
        )
        .bind(session_id)
        .fetch_all(ex)
        .await
    }

    pub async fn turn<'e>(
        ex: impl SqliteExecutor<'e>,
        turn_id: Uuid,
    ) -> sqlx::Result<Option<StoreTurn>> {
        sqlx::query_as(
            "SELECT cat.id, ep.session_id, cat.prompt, cat.summary,
                    cat.created_at, cat.updated_at
             FROM coding_agent_turns cat
             JOIN execution_processes ep ON ep.id = cat.execution_process_id
             WHERE cat.id = ? AND ep.run_reason = 'codingagent' AND ep.dropped = 0",
        )
        .bind(turn_id)
        .fetch_optional(ex)
        .await
    }

    pub async fn latest_process<'e>(
        ex: impl SqliteExecutor<'e>,
        session_id: Uuid,
    ) -> sqlx::Result<Option<StoreProcess>> {
        sqlx::query_as(
            "SELECT status, created_at, completed_at, updated_at
             FROM execution_processes
             WHERE session_id = ? AND run_reason = 'codingagent' AND dropped = 0
             ORDER BY created_at DESC, rowid DESC
             LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(ex)
        .await
    }
}
