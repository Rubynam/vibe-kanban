//! Ingest (AD-5): applies the local server's events to the record store. The
//! rules on ordering, idempotency and legality live here, not in an adapter.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Deserializer};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    domain::{
        Payload, SessionStatus, StateTransition, StatusError, TransitionKind, snapshot, transition,
    },
    ports::{
        ProjectRecord, Queued, RecordStore, RecordStoreError, RecordTx, SessionRecord, StoreStats,
        StreamPosition, TurnHead, TurnRecord,
    },
};

/// The name of the project for sessions without a task.
pub const UNASSIGNED: &str = "unassigned";
/// The executor of a session that has not run yet.
const UNKNOWN_EXECUTOR: &str = "unknown";

/// One change on the local server. Projects are named by the id this store
/// gave them. No `Debug`: events hold session text.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    ProjectUpserted {
        local_project_id: Uuid,
        name: String,
        updated_at: DateTime<Utc>,
    },
    /// The full current state, except status. A new session starts as `todo`.
    SessionUpserted {
        session_id: Uuid,
        /// `null`, for a session without a task, is the `unassigned` project.
        #[serde(deserialize_with = "required")]
        project_id: Option<Uuid>,
        name: Option<String>,
        executor: Option<String>,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
    },
    TurnUpserted {
        session_id: Uuid,
        turn_id: Uuid,
        /// Opaque. Equal hashes mean equal content.
        content_hash: String,
        prompt: Option<String>,
        summary: Option<String>,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
    },
    StatusChanged(StatusEvent),
    SessionMoved {
        session_id: Uuid,
        #[serde(deserialize_with = "required")]
        project_id: Option<Uuid>,
    },
    SessionDeleted {
        session_id: Uuid,
    },
    ProjectDeleted {
        project_id: Uuid,
    },
    /// Sets the status whatever it was. `at` is when the session entered it.
    StatusSnapshot(StatusEvent),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusEvent {
    session_id: Uuid,
    /// Changes when the local database is recreated.
    stream_epoch: Uuid,
    /// Grows with every status event of the session within one epoch.
    seq: u64,
    status: SessionStatus,
    active_subagent: Option<String>,
    at: DateTime<Utc>,
}

/// Makes `null` explicit: a missing field is an error, not `None`.
fn required<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Uuid>, D::Error> {
    Option::deserialize(d)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    /// A repeated or outdated event, which changed nothing.
    Ignored,
    /// An event about a session evicted for lack of memory, which changed
    /// nothing. Only a backfill brings the session back.
    Evicted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventResult {
    pub outcome: Outcome,
    /// The store's project id, for `project_upserted`.
    pub project_id: Option<Uuid>,
}

impl From<Outcome> for EventResult {
    fn from(outcome: Outcome) -> Self {
        Self {
            outcome,
            project_id: None,
        }
    }
}

#[derive(Debug)]
pub struct Ingested {
    pub revision: u64,
    /// One per event, in order.
    pub results: Vec<EventResult>,
}

/// Why an event cannot be applied. Never quotes the event.
#[derive(Debug, Error)]
pub enum EventError {
    #[error("the event has an unknown kind, or a missing, unknown or invalid field")]
    Malformed,
    #[error("{field} {reason}")]
    Invalid {
        field: &'static str,
        reason: &'static str,
    },
    #[error("session not found")]
    UnknownSession,
    #[error("project not found")]
    UnknownProject,
    #[error(transparent)]
    Status(#[from] StatusError),
    #[error(transparent)]
    Store(#[from] RecordStoreError),
}

/// The first event that failed. No event of its batch was applied.
#[derive(Debug, Error)]
#[error("event {index}: {source}")]
pub struct BatchError {
    pub index: usize,
    pub source: EventError,
}

#[derive(Debug, Error)]
pub enum IngestError {
    #[error(transparent)]
    Batch(#[from] BatchError),
    #[error(transparent)]
    Store(#[from] RecordStoreError),
}

pub struct Ingest {
    store: Arc<dyn RecordStore>,
    backfill_seen: AtomicBool,
}

impl Ingest {
    pub fn new(store: Arc<dyn RecordStore>) -> Self {
        Self {
            store,
            backfill_seen: AtomicBool::new(false),
        }
    }

    /// Applies all events in order, or none. An event that could not be read
    /// comes in as an error, so that the first bad event is the one reported.
    pub async fn ingest(
        &self,
        org_id: Uuid,
        events: Vec<Result<Event, EventError>>,
        backfill: bool,
    ) -> Result<Ingested, IngestError> {
        let started = Instant::now();
        let mut tx = self.store.begin(org_id).await?;
        let mut results = Vec::with_capacity(events.len());
        for (index, event) in events.into_iter().enumerate() {
            let result = match event {
                Ok(event) => match event.clean() {
                    Ok(event) => apply(tx.as_mut(), org_id, event, backfill).await,
                    Err(err) => Err(err),
                },
                Err(err) => Err(err),
            };
            results.push(result.map_err(|source| BatchError { index, source })?);
        }
        let changed = results.iter().any(|r| r.outcome == Outcome::Applied);
        let queued = tx.queued();
        let revision = if changed {
            tx.commit().await?
        } else {
            tx.revision().await?
        };
        if queued != Queued::default() {
            tracing::info!(
                event = "outbox_queued",
                input.org_id = %org_id,
                input.events = results.len(),
                input.backfill = backfill,
                output.revision = revision,
                output.session_state = queued.session_state,
                output.chunk_upsert = queued.chunk_upsert,
                output.chunk_delete = queued.chunk_delete,
                output.session_purge = queued.session_purge,
                took_ms = started.elapsed().as_millis() as u64,
                "changes queued for the vector index"
            );
        }
        if backfill {
            self.backfill_seen.store(true, Ordering::Relaxed);
        }
        Ok(Ingested { revision, results })
    }

    pub async fn revision(&self, org_id: Uuid) -> Result<u64, RecordStoreError> {
        self.store.revision(org_id).await
    }

    /// Fails if the store cannot answer now.
    pub async fn check(&self) -> Result<(), RecordStoreError> {
        self.store.check().await
    }

    pub async fn memory_bytes(&self) -> Result<Option<u64>, RecordStoreError> {
        self.store.memory_bytes().await
    }

    pub async fn stats(&self) -> Result<StoreStats, RecordStoreError> {
        self.store.stats().await
    }

    /// Whether a request marked as backfill has succeeded since boot. It does
    /// not mean the backfill is complete.
    pub fn backfill_seen(&self) -> bool {
        self.backfill_seen.load(Ordering::Relaxed)
    }
}

/// `backfill`: the event is part of a backfill request.
async fn apply(
    tx: &mut dyn RecordTx,
    org_id: Uuid,
    event: Event,
    backfill: bool,
) -> Result<EventResult, EventError> {
    if let Some(session_id) = event.session_id()
        && is_evicted(tx, session_id).await?
    {
        match &event {
            // A backfill sends the whole session again: it comes back, as a
            // new session, which its next events complete.
            Event::SessionUpserted { .. } if backfill => tx.forget_evicted(session_id).await?,
            Event::SessionDeleted { .. } => {
                tx.forget_evicted(session_id).await?;
                return Ok(Outcome::Applied.into());
            }
            _ => return Ok(Outcome::Evicted.into()),
        }
    }
    let outcome = match event {
        Event::ProjectUpserted {
            local_project_id,
            name,
            updated_at,
        } => return upsert_project(tx, local_project_id, name, updated_at).await,
        Event::SessionUpserted {
            session_id,
            project_id,
            name,
            executor,
            created_at,
            updated_at,
        } => {
            let executor = executor
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| UNKNOWN_EXECUTOR.into());
            let old = tx.session(session_id).await?;
            if old.as_ref().is_some_and(|s| updated_at < s.updated_at) {
                return Ok(Outcome::Ignored.into());
            }
            let project_id = resolve_project(tx, project_id).await?;
            match old {
                Some(old) => {
                    let mut new = old.clone();
                    new.payload.project_id = project_id;
                    new.payload.executor = executor;
                    new.name = name;
                    new.updated_at = updated_at;
                    put_if_changed(tx, &old, new).await?
                }
                None => {
                    let created = transition(None, SessionStatus::Todo, created_at)?;
                    tx.put_session(SessionRecord {
                        payload: Payload::chunk(
                            org_id, session_id, project_id, created.to, executor, None, created.at,
                        ),
                        name,
                        position: None,
                        created_at,
                        updated_at,
                    })
                    .await?;
                    tx.append_transition(session_id, created).await?;
                    Outcome::Applied
                }
            }
        }
        Event::TurnUpserted {
            session_id,
            turn_id,
            content_hash,
            prompt,
            summary,
            created_at,
            updated_at,
        } => {
            if content_hash.trim().is_empty() {
                return Err(EventError::Invalid {
                    field: "content_hash",
                    reason: "must not be blank",
                });
            }
            let head = TurnHead {
                session_id,
                content_hash,
                updated_at,
            };
            if is_new_turn(tx, turn_id, &head).await? {
                let (prompt, summary) = (prompt.as_deref(), summary.as_deref());
                let turn = TurnRecord::new(turn_id, head, created_at, prompt, summary);
                tx.put_turn(turn).await?;
                Outcome::Applied
            } else {
                Outcome::Ignored
            }
        }
        Event::StatusChanged(event) => {
            change_status(tx, event, |from, to, at| Ok(transition(from, to, at)?)).await?
        }
        Event::StatusSnapshot(event) => {
            change_status(tx, event, |from, to, at| Ok(snapshot(from, to, at))).await?
        }
        Event::SessionMoved {
            session_id,
            project_id,
        } => {
            let old = session(tx, session_id).await?;
            let mut new = old.clone();
            new.payload.project_id = resolve_project(tx, project_id).await?;
            put_if_changed(tx, &old, new).await?
        }
        // Delivery is at least once, so a delete may come again.
        Event::SessionDeleted { session_id } => match tx.session(session_id).await? {
            Some(_) => {
                tx.delete_session(session_id).await?;
                Outcome::Applied
            }
            None => Outcome::Ignored,
        },
        Event::ProjectDeleted { project_id } => match tx.project(project_id).await? {
            Some(project) if project.local_id.is_none() => {
                return Err(EventError::Invalid {
                    field: "project_id",
                    reason: "must not be the unassigned project",
                });
            }
            Some(_) => {
                tx.delete_project(project_id).await?;
                Outcome::Applied
            }
            None => Outcome::Ignored,
        },
    };
    Ok(outcome.into())
}

impl Event {
    /// The event as every store can keep it: texts without U+0000, which
    /// Postgres cannot hold, and times in whole microseconds. Done before
    /// anything is compared, so that a repeated event equals the stored one.
    fn clean(mut self) -> Result<Self, EventError> {
        match &mut self {
            Self::ProjectUpserted {
                name, updated_at, ..
            } => {
                clean_text(name);
                clean_time("updated_at", updated_at)?;
            }
            Self::SessionUpserted {
                name,
                executor,
                created_at,
                updated_at,
                ..
            } => {
                name.iter_mut().chain(executor).for_each(clean_text);
                clean_time("created_at", created_at)?;
                clean_time("updated_at", updated_at)?;
            }
            Self::TurnUpserted {
                content_hash,
                prompt,
                summary,
                created_at,
                updated_at,
                ..
            } => {
                clean_text(content_hash);
                prompt.iter_mut().chain(summary).for_each(clean_text);
                clean_time("created_at", created_at)?;
                clean_time("updated_at", updated_at)?;
            }
            Self::StatusChanged(event) | Self::StatusSnapshot(event) => {
                if i64::try_from(event.seq).is_err() {
                    return Err(EventError::Invalid {
                        field: "seq",
                        reason: "is too large",
                    });
                }
                event.active_subagent.iter_mut().for_each(clean_text);
                clean_time("at", &mut event.at)?;
            }
            Self::SessionMoved { .. }
            | Self::SessionDeleted { .. }
            | Self::ProjectDeleted { .. } => {}
        }
        Ok(self)
    }

    /// The session the event is about, if it is about one.
    fn session_id(&self) -> Option<Uuid> {
        match self {
            Self::SessionUpserted { session_id, .. }
            | Self::TurnUpserted { session_id, .. }
            | Self::SessionMoved { session_id, .. }
            | Self::SessionDeleted { session_id } => Some(*session_id),
            Self::StatusChanged(e) | Self::StatusSnapshot(e) => Some(e.session_id),
            Self::ProjectUpserted { .. } | Self::ProjectDeleted { .. } => None,
        }
    }
}

fn clean_text(text: &mut String) {
    text.retain(|c| c != '\0');
}

/// Postgres has no time before 4713 BC, and no session is that old.
fn clean_time(field: &'static str, time: &mut DateTime<Utc>) -> Result<(), EventError> {
    if time.year() < 0 {
        return Err(EventError::Invalid {
            field,
            reason: "is too long ago",
        });
    }
    if let Some(whole) = DateTime::from_timestamp_micros(time.timestamp_micros()) {
        *time = whole;
    }
    Ok(())
}

/// Whether the session is absent because it was evicted.
async fn is_evicted(tx: &mut dyn RecordTx, session_id: Uuid) -> Result<bool, EventError> {
    Ok(tx.session(session_id).await?.is_none() && tx.evicted(session_id).await?)
}

async fn upsert_project(
    tx: &mut dyn RecordTx,
    local_id: Uuid,
    name: String,
    updated_at: DateTime<Utc>,
) -> Result<EventResult, EventError> {
    if name.trim().is_empty() {
        return Err(EventError::Invalid {
            field: "name",
            reason: "must not be blank",
        });
    }
    let old = tx.project_by_local_id(Some(local_id)).await?;
    let new = ProjectRecord {
        id: old.as_ref().map_or_else(Uuid::now_v7, |p| p.id),
        local_id: Some(local_id),
        name,
        updated_at,
    };
    let project_id = Some(new.id);
    let outcome = match old {
        Some(old) if updated_at < old.updated_at || old == new => Outcome::Ignored,
        _ => {
            tx.put_project(new).await?;
            Outcome::Applied
        }
    };
    Ok(EventResult {
        outcome,
        project_id,
    })
}

async fn session(tx: &mut dyn RecordTx, id: Uuid) -> Result<SessionRecord, EventError> {
    tx.session(id).await?.ok_or(EventError::UnknownSession)
}

async fn put_if_changed(
    tx: &mut dyn RecordTx,
    old: &SessionRecord,
    new: SessionRecord,
) -> Result<Outcome, EventError> {
    if *old == new {
        return Ok(Outcome::Ignored);
    }
    tx.put_session(new).await?;
    Ok(Outcome::Applied)
}

/// The project a session goes to. The `unassigned` project is created when the
/// first session needs it.
async fn resolve_project(tx: &mut dyn RecordTx, id: Option<Uuid>) -> Result<Uuid, EventError> {
    if let Some(id) = id {
        let project = tx.project(id).await?;
        return project.map(|p| p.id).ok_or(EventError::UnknownProject);
    }
    if let Some(project) = tx.project_by_local_id(None).await? {
        return Ok(project.id);
    }
    let id = Uuid::now_v7();
    tx.put_project(ProjectRecord {
        id,
        local_id: None,
        name: UNASSIGNED.into(),
        updated_at: DateTime::UNIX_EPOCH,
    })
    .await?;
    Ok(id)
}

/// `false` for a repeated or outdated turn.
async fn is_new_turn(
    tx: &mut dyn RecordTx,
    turn_id: Uuid,
    new: &TurnHead,
) -> Result<bool, EventError> {
    session(tx, new.session_id).await?;
    let Some(old) = tx.turn(turn_id).await? else {
        return Ok(true);
    };
    if old.session_id != new.session_id {
        return Err(EventError::Invalid {
            field: "turn_id",
            reason: "belongs to another session",
        });
    }
    Ok(old.content_hash != new.content_hash && new.updated_at >= old.updated_at)
}

async fn change_status(
    tx: &mut dyn RecordTx,
    event: StatusEvent,
    step: impl FnOnce(
        Option<SessionStatus>,
        SessionStatus,
        DateTime<Utc>,
    ) -> Result<StateTransition, EventError>,
) -> Result<Outcome, EventError> {
    let mut session = session(tx, event.session_id).await?;
    // Before legality: a repeated event is usually no longer legal.
    if session
        .position
        .is_some_and(|p| p.epoch == event.stream_epoch && event.seq <= p.seq)
    {
        return Ok(Outcome::Ignored);
    }
    let payload = &mut session.payload;
    let applied = step(Some(payload.status), event.status, event.at)?;
    let subagent_change =
        applied.kind == TransitionKind::Normal && applied.from == Some(applied.to);
    if !subagent_change {
        payload.status_since = applied.at;
    }
    payload.status = applied.to;
    payload.active_subagent = event
        .active_subagent
        .filter(|_| applied.to == SessionStatus::Running);
    session.position = Some(StreamPosition {
        epoch: event.stream_epoch,
        seq: event.seq,
    });
    tx.put_session(session).await?;
    tx.append_transition(event.session_id, applied).await?;
    Ok(Outcome::Applied)
}
