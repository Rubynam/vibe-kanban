//! Delivery of the outbox, backfill after a new store instance, and the idle
//! probe. One request at a time, so a session's events go out in order.
//!
//! Logs carry session ids, counts and error codes only.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use db::models::session_store::{SessionCursor, SessionStoreOutbox, state_key};
use sqlx::SqlitePool;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{
    client::{Reply, StoreClient},
    config::SessionStoreConfig,
    events::{chunks, request_body},
    outbox::{FullSession, Plan, full_session, plan},
};

/// `507 storage_full` answers before an event is dropped.
pub const STORAGE_FULL_ATTEMPTS: i64 = 5;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How often an idle worker looks at the outbox.
    pub poll: Duration,
    /// How long the store may go unheard before an idle worker probes it.
    pub probe: Duration,
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(1),
            probe: Duration::from_secs(30),
            backoff_base: Duration::from_secs(1),
            backoff_cap: Duration::from_secs(60),
        }
    }
}

/// Doubling delays, capped.
#[derive(Debug, Clone)]
pub struct Backoff {
    base: Duration,
    cap: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(base: Duration, cap: Duration) -> Self {
        Self {
            base,
            cap,
            next: base,
        }
    }

    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next.min(self.cap);
        self.next = (delay * 2).min(self.cap);
        delay
    }

    pub fn reset(&mut self) {
        self.next = self.base;
    }
}

/// What one [`Worker::step`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing to send.
    Idle,
    /// Something was done; step again.
    Progress,
    /// The store could not take it; step again after the delay.
    Retry(Duration),
}

struct Backfill {
    /// The instance key it is for.
    target: String,
    /// Rows up to this id are covered by the backfill.
    max_row: Option<i64>,
    sessions: Vec<Uuid>,
    next: usize,
    /// Sessions given up on: rejected, or storage full too often.
    skip: HashSet<Uuid>,
    /// After a `507`: one session at a time, one event per request.
    single: bool,
    storage_full: HashMap<Uuid, i64>,
}

pub struct Worker {
    pool: SqlitePool,
    client: StoreClient,
    org_id: Uuid,
    epoch: Uuid,
    timing: Timing,
    backoff: Backoff,
    /// The last `X-Store-Instance` seen.
    instance: Option<String>,
    /// The instance key of the last complete backfill.
    backfilled: Option<String>,
    backfill: Option<Backfill>,
    /// Sessions sending one event per request after a `507`.
    single: HashSet<Uuid>,
    last_contact: Option<Instant>,
}

impl Worker {
    pub async fn new(
        pool: SqlitePool,
        config: &SessionStoreConfig,
        timing: Timing,
    ) -> anyhow::Result<Self> {
        let epoch = SessionStoreOutbox::stream_epoch(&pool).await?;
        let backfilled = SessionStoreOutbox::state(&pool, state_key::BACKFILLED_INSTANCE).await?;
        Ok(Self {
            client: StoreClient::new(config)?,
            org_id: config.org_id,
            epoch,
            backoff: Backoff::new(timing.backoff_base, timing.backoff_cap),
            timing,
            pool,
            instance: None,
            backfilled,
            backfill: None,
            single: HashSet::new(),
            last_contact: None,
        })
    }

    pub async fn run(mut self) {
        info!(org_id = %self.org_id, "session-store client started");
        loop {
            let delay = match self.step().await {
                Ok(Step::Progress) => continue,
                Ok(Step::Idle) => self.timing.poll,
                Ok(Step::Retry(delay)) => delay,
                Err(err) => {
                    warn!(error = %err, "session-store client database error");
                    self.backoff.next_delay()
                }
            };
            tokio::time::sleep(delay).await;
        }
    }

    pub async fn step(&mut self) -> sqlx::Result<Step> {
        let Some(instance) = self.instance.clone() else {
            return Ok(self.probe().await);
        };
        let key = self.key(&instance);
        if self.backfilled.as_deref() != Some(key.as_str()) {
            return self.backfill_step(key).await;
        }
        match SessionStoreOutbox::next_pending_session(&self.pool).await? {
            Some(session_id) => self.deliver(session_id).await,
            None if self
                .last_contact
                .is_none_or(|at| at.elapsed() >= self.timing.probe) =>
            {
                Ok(self.probe().await)
            }
            None => Ok(Step::Idle),
        }
    }

    /// The instance and org a backfill is for.
    fn key(&self, instance: &str) -> String {
        format!("{}/{}", self.org_id, instance)
    }

    /// Whether the store answering is not the one the outbox was synced to.
    fn instance_moved(&self, target: Option<&str>) -> bool {
        let current = self.instance.as_deref().map(|i| self.key(i));
        current.as_deref() != target
    }

    async fn exchange<'a>(
        &mut self,
        events: impl IntoIterator<Item = &'a [u8]>,
        backfill: bool,
    ) -> Reply {
        let exchange = self
            .client
            .post_events(request_body(events, backfill))
            .await;
        if let Some(instance) = exchange.instance {
            if self.instance.as_ref() != Some(&instance) {
                info!(org_id = %self.org_id, "session-store instance seen");
            }
            self.instance = Some(instance);
            self.last_contact = Some(Instant::now());
        }
        match &exchange.reply {
            Reply::Transient { code } => warn!(code = %code, "session-store unavailable"),
            _ => self.backoff.reset(),
        }
        exchange.reply
    }

    fn retry(&mut self) -> Step {
        Step::Retry(self.backoff.next_delay())
    }

    /// An empty batch: learns the instance and checks the token.
    async fn probe(&mut self) -> Step {
        match self.exchange([], false).await {
            Reply::Transient { .. } => self.retry(),
            Reply::Accepted { .. } => Step::Progress,
            Reply::Rejected { code, .. } => {
                warn!(code = %code, "session-store probe rejected");
                self.retry()
            }
            Reply::StorageFull => Step::Progress,
        }
    }

    async fn deliver(&mut self, session_id: Uuid) -> sqlx::Result<Step> {
        let synced = self.backfilled.clone();
        let Some(plan) = plan(&self.pool, session_id, self.epoch).await? else {
            return Ok(Step::Progress);
        };
        for &row in &plan.oversized {
            warn!(%session_id, row, "session-store event too large, dead-lettered");
            SessionStoreOutbox::dead_letter(&self.pool, session_id, row, row, "too_large").await?;
        }
        if plan.oversized_turns > 0 {
            warn!(%session_id, turns = plan.oversized_turns, "turns too large to send, skipped");
        }
        if plan.events.is_empty() {
            self.finish(&plan).await?;
            return Ok(Step::Progress);
        }

        let single = self.single.contains(&session_id);
        let ranges = if single {
            (0..plan.events.len()).map(|i| i..i + 1).collect()
        } else {
            chunks(plan.events.iter().map(|e| e.json.len()))
        };
        let backfill = plan.full.is_some_and(|f| f.backfill);
        let mut evicted = 0;
        for range in ranges {
            let batch = &plan.events[range.clone()];
            let reply = self
                .exchange(batch.iter().map(|e| e.json.as_slice()), backfill)
                .await;
            if self.instance_moved(synced.as_deref()) {
                // The new instance gets a backfill first, which covers this.
                // What it applied still raised its seq: the backfill's
                // snapshot must come after it.
                if let Reply::Accepted { .. } = reply {
                    let last = batch.last().expect("ranges are not empty");
                    self.save_cursor(&plan, &last.cursor).await?;
                }
                return Ok(Step::Progress);
            }
            match reply {
                Reply::Transient { .. } => return Ok(self.retry()),
                Reply::Accepted { outcomes } => {
                    evicted += outcomes.iter().filter(|o| *o == "evicted").count();
                    if plan.full.is_none() {
                        let last = batch.last().expect("ranges are not empty");
                        // A row may yield two events (the session first): it
                        // is delivered only once both are.
                        let split = plan
                            .events
                            .get(range.end)
                            .is_some_and(|next| next.row == last.row);
                        let delivered = if split { last.row - 1 } else { last.row };
                        SessionStoreOutbox::delete_delivered(&self.pool, session_id, delivered)
                            .await?;
                        self.save_cursor(&plan, &last.cursor).await?;
                    }
                }
                Reply::Rejected {
                    status,
                    code,
                    index,
                } => {
                    let event = &batch[index.min(batch.len() - 1)];
                    return self.rejected(&plan, event.row, status, &code).await;
                }
                Reply::StorageFull => {
                    return self.storage_full(&plan, batch[0].row).await;
                }
            }
        }

        self.single.remove(&session_id);
        self.finish(&plan).await?;
        if evicted > 0 {
            if backfill {
                warn!(%session_id, evicted, "session evicted again during its resend");
            } else {
                info!(%session_id, evicted, "session evicted from session-store, resending");
                SessionStoreOutbox::queue_full(&self.pool, session_id, true).await?;
            }
        }
        Ok(Step::Progress)
    }

    /// Every event of the plan is delivered.
    async fn finish(&self, plan: &Plan) -> sqlx::Result<()> {
        SessionStoreOutbox::delete_delivered(&self.pool, plan.session_id, plan.last_row).await?;
        self.save_cursor(plan, &plan.cursor).await
    }

    async fn save_cursor(&self, plan: &Plan, cursor: &SessionCursor) -> sqlx::Result<()> {
        if plan.deleted && *cursor == SessionCursor::default() {
            SessionStoreOutbox::delete_cursor(&self.pool, plan.session_id).await
        } else {
            SessionStoreOutbox::save_cursor(&self.pool, plan.session_id, cursor).await
        }
    }

    /// A 4xx about one event: dead-letter it and send the session once more.
    /// A 4xx on that resend dead-letters it, with no further resync.
    async fn rejected(
        &mut self,
        plan: &Plan,
        row: i64,
        status: u16,
        code: &str,
    ) -> sqlx::Result<Step> {
        let session_id = plan.session_id;
        self.single.remove(&session_id);
        match plan.full {
            Some(_) => {
                warn!(%session_id, status, code, "session resend rejected, dead-lettered");
                SessionStoreOutbox::dead_letter(
                    &self.pool,
                    session_id,
                    plan.first_row,
                    plan.last_row,
                    code,
                )
                .await?;
            }
            None => {
                warn!(%session_id, row, status, code, "session-store event rejected, dead-lettered");
                SessionStoreOutbox::dead_letter(&self.pool, session_id, row, row, code).await?;
                SessionStoreOutbox::queue_full(&self.pool, session_id, false).await?;
            }
        }
        Ok(Step::Progress)
    }

    /// `507`: retry one event per request; drop the event after
    /// [`STORAGE_FULL_ATTEMPTS`], with no resync.
    async fn storage_full(&mut self, plan: &Plan, row: i64) -> sqlx::Result<Step> {
        let session_id = plan.session_id;
        if self.single.insert(session_id) {
            warn!(%session_id, "session-store storage full, sending one event at a time");
            return Ok(self.retry());
        }
        let row = plan.full.map_or(row, |f| f.row);
        let attempts = SessionStoreOutbox::bump_attempts(&self.pool, row).await?;
        if attempts >= STORAGE_FULL_ATTEMPTS {
            warn!(%session_id, row, attempts, "session-store storage full, event dead-lettered");
            let (from, to) = match plan.full {
                Some(_) => (plan.first_row, plan.last_row),
                None => (row, row),
            };
            SessionStoreOutbox::dead_letter(&self.pool, session_id, from, to, "storage_full")
                .await?;
            self.single.remove(&session_id);
        }
        Ok(self.retry())
    }

    /// Sends every local session to a store instance that has not had them,
    /// a request at a time, then forgets the rows it covered.
    ///
    /// The backfill names no project: every `session_upserted` carries
    /// `project_id: null` and no `project_*` event is sent. By the store's
    /// contract, a `null` project goes to the org's `unassigned` project,
    /// which the new instance creates itself (`resolve_project` in
    /// `crates/session-store/src/services/ingest.rs`, proved by
    /// `sessions_without_a_task_go_to_the_unassigned_project` in
    /// `crates/session-store/tests/ingest_contract.rs`; not tested here).
    /// That is why a wiped store needs no local mapping reset here. Whoever
    /// starts sending projects must clear their local project mapping when
    /// the instance key changes, before this backfill runs, or it will name
    /// projects the new instance has never seen.
    async fn backfill_step(&mut self, target: String) -> sqlx::Result<Step> {
        if self.backfill.as_ref().is_none_or(|b| b.target != target) {
            // The max row first: a row added after it is sent after the backfill.
            let max_row = SessionStoreOutbox::max_pending_id(&self.pool).await?;
            let sessions = SessionStoreOutbox::session_ids(&self.pool).await?;
            info!(sessions = sessions.len(), "session-store backfill started");
            self.backfill = Some(Backfill {
                target: target.clone(),
                max_row,
                sessions,
                next: 0,
                skip: HashSet::new(),
                single: false,
                storage_full: HashMap::new(),
            });
        }
        let progress = self.backfill.as_ref().expect("set above");
        if progress.next >= progress.sessions.len() {
            return self.finish_backfill().await;
        }

        let (group, next) = self.backfill_group().await?;
        let progress = self.backfill.as_mut().expect("set above");
        if group.is_empty() {
            progress.next = next;
            return Ok(Step::Progress);
        }
        let single = progress.single;
        let events: Vec<(&[u8], Uuid)> = group
            .iter()
            .flat_map(|(id, s)| s.events.iter().map(move |e| (e.as_slice(), *id)))
            .collect();
        let ranges = if single {
            (0..events.len()).map(|i| i..i + 1).collect()
        } else {
            chunks(events.iter().map(|(e, _)| e.len()))
        };
        for range in ranges {
            let batch = &events[range];
            let reply = self.exchange(batch.iter().map(|(e, _)| *e), true).await;
            if self.instance_moved(Some(&target)) {
                info!("session-store instance changed during backfill, restarting it");
                self.backfill = None;
                return Ok(Step::Progress);
            }
            let progress = self.backfill.as_mut().expect("set above");
            match reply {
                Reply::Transient { .. } => return Ok(self.retry()),
                Reply::Accepted { .. } => {}
                Reply::Rejected {
                    status,
                    code,
                    index,
                } => {
                    let session_id = batch[index.min(batch.len() - 1)].1;
                    warn!(%session_id, status, code = %code, "backfill of session rejected, skipped");
                    progress.skip.insert(session_id);
                    return Ok(Step::Progress);
                }
                Reply::StorageFull => {
                    if !progress.single {
                        progress.single = true;
                        warn!("session-store storage full during backfill, one event at a time");
                        return Ok(self.retry());
                    }
                    let session_id = batch[0].1;
                    let attempts = progress.storage_full.entry(session_id).or_default();
                    *attempts += 1;
                    if *attempts >= STORAGE_FULL_ATTEMPTS {
                        warn!(%session_id, "session-store storage full, backfill of session dropped");
                        progress.skip.insert(session_id);
                        progress.single = false;
                    }
                    return Ok(self.retry());
                }
            }
        }
        for (session_id, session) in &group {
            if session.oversized > 0 {
                warn!(%session_id, turns = session.oversized, "turns too large to send, skipped");
            }
            SessionStoreOutbox::save_cursor(&self.pool, *session_id, &session.cursor).await?;
        }
        let progress = self.backfill.as_mut().expect("set above");
        progress.single = false;
        progress.next = next;
        Ok(Step::Progress)
    }

    /// The next sessions of the backfill that fit in one request, whole and
    /// in order (a session too big for one request goes alone), and the
    /// index after them.
    async fn backfill_group(&self) -> sqlx::Result<(Vec<(Uuid, FullSession)>, usize)> {
        let progress = self.backfill.as_ref().expect("backfill in progress");
        let mut tx = self.pool.begin().await?;
        let mut group = Vec::new();
        let mut bytes = 0;
        let mut index = progress.next;
        while let Some(&session_id) = progress.sessions.get(index) {
            if progress.skip.contains(&session_id) {
                index += 1;
                continue;
            }
            let cursor = SessionStoreOutbox::cursor(&mut *tx, session_id).await?;
            let session = full_session(&mut tx, session_id, self.epoch, cursor).await?;
            if session.deleted {
                // Deleted since the list was read: nothing to send.
                index += 1;
                continue;
            }
            let size: usize = session.events.iter().map(|e| e.len() + 1).sum();
            if !group.is_empty() && bytes + size > super::events::MAX_EVENT_BYTES {
                break;
            }
            bytes += size;
            group.push((session_id, session));
            index += 1;
            if progress.single {
                break;
            }
        }
        Ok((group, index))
    }

    async fn finish_backfill(&mut self) -> sqlx::Result<Step> {
        let progress = self.backfill.take().expect("backfill in progress");
        if let Some(max_row) = progress.max_row {
            // The store does not have a skipped session: keep its rows.
            for &session_id in &progress.skip {
                SessionStoreOutbox::dead_letter(
                    &self.pool,
                    session_id,
                    0,
                    max_row,
                    "backfill_skipped",
                )
                .await?;
            }
            SessionStoreOutbox::delete_all_delivered(&self.pool, max_row).await?;
        }
        SessionStoreOutbox::prune_cursors(&self.pool).await?;
        SessionStoreOutbox::set_state(&self.pool, state_key::BACKFILLED_INSTANCE, &progress.target)
            .await?;
        info!(
            sessions = progress.sessions.len(),
            skipped = progress.skip.len(),
            "session-store backfill complete"
        );
        self.backfilled = Some(progress.target);
        self.single.clear();
        debug!("session-store outbox synced");
        Ok(Step::Progress)
    }
}
