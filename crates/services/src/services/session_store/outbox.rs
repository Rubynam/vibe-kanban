//! Turns outbox rows into events. Rows only name what changed; events are
//! built from the current SQLite state, in one read transaction.

use std::collections::HashSet;

use db::models::session_store::{
    OutboxKind, SessionCursor, SessionStoreOutbox, StoreSession, StoreTurn,
};
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::{
    events::{Event, MAX_EVENT_BYTES, StatusEvent, content_hash},
    status::{SessionStatus, can_transition, derive},
};

/// One encoded event, the outbox row it comes from, and the cursor of its
/// session once it is delivered.
pub struct Encoded {
    pub json: Vec<u8>,
    pub row: i64,
    pub cursor: SessionCursor,
}

/// A send of the whole session.
#[derive(Debug, Clone, Copy)]
pub struct FullSend {
    /// The `full` row that asked for it.
    pub row: i64,
    pub backfill: bool,
}

/// What to send for one session now.
pub struct Plan {
    pub session_id: Uuid,
    pub events: Vec<Encoded>,
    /// The rows read: all are delivered once `events` are.
    pub first_row: i64,
    pub last_row: i64,
    pub full: Option<FullSend>,
    /// The cursor once every event is delivered.
    pub cursor: SessionCursor,
    /// The session is deleted: its cursor goes once delivered.
    pub deleted: bool,
    /// Rows whose event cannot fit in a request.
    pub oversized: Vec<i64>,
    /// Turns left out of a full send because they cannot fit in a request.
    pub oversized_turns: usize,
}

/// Every event of a session: `session_upserted`, its turns oldest first and
/// `status_snapshot`; or `session_deleted` when it no longer exists.
pub struct FullSession {
    pub events: Vec<Vec<u8>>,
    pub cursor: SessionCursor,
    pub deleted: bool,
    /// Turns left out because they cannot fit in a request.
    pub oversized: usize,
}

pub async fn plan(pool: &SqlitePool, session_id: Uuid, epoch: Uuid) -> sqlx::Result<Option<Plan>> {
    let mut tx = pool.begin().await?;
    let rows = SessionStoreOutbox::pending_rows(&mut *tx, session_id).await?;
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return Ok(None);
    };
    let (first_row, last_row) = (first.id, last.id);
    let cursor = SessionStoreOutbox::cursor(&mut *tx, session_id).await?;

    let full_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.kind() == Some(OutboxKind::Full))
        .collect();
    if let Some(row) = full_rows.first() {
        let full = FullSend {
            row: row.id,
            backfill: full_rows.iter().any(|r| r.backfill),
        };
        let session = full_session(&mut tx, session_id, epoch, cursor).await?;
        return Ok(Some(Plan {
            session_id,
            events: session
                .events
                .into_iter()
                .map(|json| Encoded {
                    json,
                    row: full.row,
                    cursor: session.cursor.clone(),
                })
                .collect(),
            first_row,
            last_row,
            full: Some(full),
            cursor: session.cursor,
            deleted: session.deleted,
            oversized: Vec::new(),
            oversized_turns: session.oversized,
        }));
    }

    let session = SessionStoreOutbox::session(&mut *tx, session_id).await?;
    let mut builder = Builder {
        session_id,
        epoch,
        session: session.as_ref(),
        cursor,
        sent_session: false,
        turns: HashSet::new(),
        deleted: false,
        events: Vec::new(),
        oversized: Vec::new(),
    };
    for row in &rows {
        match row.kind() {
            Some(OutboxKind::Session) => builder.session_upserted(row.id),
            Some(OutboxKind::Turn) => {
                let turn = match row.turn_id {
                    Some(id) => SessionStoreOutbox::turn(&mut *tx, id).await?,
                    None => None,
                };
                if let Some(turn) = turn.filter(|t| t.session_id == session_id) {
                    builder.turn_upserted(row.id, &turn);
                }
            }
            Some(OutboxKind::Status) => {
                if let Some(target) = row.status.as_deref().and_then(SessionStatus::parse) {
                    builder.status(row.id, target, row.at);
                }
            }
            Some(OutboxKind::Deleted) => builder.session_deleted(row.id),
            Some(OutboxKind::Full) | None => {}
        }
    }
    Ok(Some(Plan {
        session_id,
        events: builder.events,
        first_row,
        last_row,
        full: None,
        cursor: builder.cursor,
        deleted: builder.deleted,
        oversized: builder.oversized,
        oversized_turns: 0,
    }))
}

struct Builder<'a> {
    session_id: Uuid,
    epoch: Uuid,
    session: Option<&'a StoreSession>,
    cursor: SessionCursor,
    sent_session: bool,
    turns: HashSet<Uuid>,
    deleted: bool,
    events: Vec<Encoded>,
    oversized: Vec<i64>,
}

impl Builder<'_> {
    fn push(&mut self, row: i64, event: Event<'_>) {
        let json = event.encode();
        if json.len() > MAX_EVENT_BYTES {
            self.oversized.push(row);
            return;
        }
        self.events.push(Encoded {
            json,
            row,
            cursor: self.cursor.clone(),
        });
    }

    /// Sent once per plan: it is built from the current row anyway. A session
    /// the store has not heard of is created as `todo` by it.
    fn session_upserted(&mut self, row: i64) {
        let Some(session) = self.session.filter(|_| !self.sent_session) else {
            return;
        };
        self.sent_session = true;
        if self.cursor.last_status.is_none() {
            self.cursor.last_status = Some(SessionStatus::Todo.as_str().into());
        }
        self.push(row, session_event(session));
    }

    /// Events about a session the store never heard of start with it.
    fn ensure_session(&mut self, row: i64) {
        if self.cursor.last_status.is_none() {
            self.session_upserted(row);
        }
    }

    fn turn_upserted(&mut self, row: i64, turn: &StoreTurn) {
        if self.session.is_none() || !self.turns.insert(turn.id) {
            return;
        }
        self.ensure_session(row);
        self.push(row, turn_event(turn));
    }

    fn status(&mut self, row: i64, target: SessionStatus, at: chrono::DateTime<chrono::Utc>) {
        if self.session.is_none() {
            return;
        }
        self.ensure_session(row);
        let last = self
            .cursor
            .last_status
            .as_deref()
            .and_then(SessionStatus::parse);
        if last == Some(target) && target != SessionStatus::Running {
            return;
        }
        self.cursor.seq += 1;
        self.cursor.last_status = Some(target.as_str().into());
        let status = StatusEvent {
            session_id: self.session_id,
            stream_epoch: self.epoch,
            seq: self.cursor.seq as u64,
            status: target,
            active_subagent: None,
            at,
        };
        let event = if can_transition(last, target) {
            Event::StatusChanged(status)
        } else {
            Event::StatusSnapshot(status)
        };
        self.push(row, event);
    }

    fn session_deleted(&mut self, row: i64) {
        self.deleted = true;
        self.cursor = SessionCursor::default();
        self.push(
            row,
            Event::SessionDeleted {
                session_id: self.session_id,
            },
        );
    }
}

fn session_event(session: &StoreSession) -> Event<'_> {
    Event::SessionUpserted {
        session_id: session.id,
        project_id: None,
        name: session.name.as_deref(),
        executor: session.executor.as_deref(),
        created_at: session.created_at,
        updated_at: session.updated_at,
    }
}

fn turn_event(turn: &StoreTurn) -> Event<'_> {
    let (prompt, summary) = (turn.prompt.as_deref(), turn.summary.as_deref());
    Event::TurnUpserted {
        session_id: turn.session_id,
        turn_id: turn.id,
        content_hash: content_hash(prompt, summary),
        prompt,
        summary,
        created_at: turn.created_at,
        updated_at: turn.updated_at,
    }
}

/// Reads the session, its turns and its latest process with `conn`; call it
/// in a transaction.
pub async fn full_session(
    conn: &mut SqliteConnection,
    session_id: Uuid,
    epoch: Uuid,
    mut cursor: SessionCursor,
) -> sqlx::Result<FullSession> {
    let Some(session) = SessionStoreOutbox::session(&mut *conn, session_id).await? else {
        return Ok(FullSession {
            events: vec![Event::SessionDeleted { session_id }.encode()],
            cursor: SessionCursor::default(),
            deleted: true,
            oversized: 0,
        });
    };
    let turns = SessionStoreOutbox::turns(&mut *conn, session_id).await?;
    let latest = SessionStoreOutbox::latest_process(&mut *conn, session_id).await?;

    let mut events = Vec::with_capacity(turns.len() + 2);
    events.push(session_event(&session).encode());
    let mut oversized = 0;
    for turn in &turns {
        let json = turn_event(turn).encode();
        if json.len() > MAX_EVENT_BYTES {
            oversized += 1;
        } else {
            events.push(json);
        }
    }
    let (status, at) = derive(&session, latest.as_ref());
    cursor.seq += 1;
    cursor.last_status = Some(status.as_str().into());
    events.push(
        Event::StatusSnapshot(StatusEvent {
            session_id,
            stream_epoch: epoch,
            seq: cursor.seq as u64,
            status,
            active_subagent: None,
            at,
        })
        .encode(),
    );
    Ok(FullSession {
        events,
        cursor,
        deleted: false,
        oversized,
    })
}
