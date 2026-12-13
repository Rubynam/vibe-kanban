//! Watches whether the vector index answers, so that inserts stop while it is
//! away and go on when it is back.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{sync::watch, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::ports::{IndexFeed, VectorIndex};

/// A check that takes longer has failed.
const CHECK_TIMEOUT: Duration = Duration::from_secs(1);

pub struct IndexHealth {
    up: watch::Sender<bool>,
    down_since: Mutex<Option<Instant>>,
    /// Says how much waits, for the log.
    feed: Option<Arc<dyn IndexFeed>>,
}

impl IndexHealth {
    /// Checks once, then every `interval` until `shutdown` is cancelled. Logs
    /// an error when the index goes away, not at every failed check.
    pub async fn watch(
        index: Arc<dyn VectorIndex>,
        feed: Option<Arc<dyn IndexFeed>>,
        interval: Duration,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        let health = Arc::new(Self {
            up: watch::Sender::new(true),
            down_since: Mutex::default(),
            feed,
        });
        health.check(&*index).await;
        let watched = health.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            // The first tick is at once, and that check is done.
            ticks.tick().await;
            let checks = async {
                loop {
                    ticks.tick().await;
                    watched.check(&*index).await;
                }
            };
            shutdown.run_until_cancelled(checks).await;
        });
        health
    }

    pub fn is_up(&self) -> bool {
        *self.up.borrow()
    }

    /// Returns at once if the index is up, else when it is back. Call it
    /// before each insert. An insert can still fail with `Unavailable`: then
    /// call [`report_down`](Self::report_down), and repeat that insert.
    pub async fn wait_until_up(&self) {
        let mut up = self.up.subscribe();
        // `self` holds the sender, so it cannot be closed.
        let _ = up.wait_for(|up| *up).await;
    }

    /// Stops inserts until the next check that succeeds.
    pub async fn report_down(&self) {
        self.set(false, "a request failed").await;
    }

    async fn check(&self, index: &dyn VectorIndex) {
        match tokio::time::timeout(CHECK_TIMEOUT, index.check()).await {
            Ok(Ok(())) => self.set(true, "").await,
            Ok(Err(err)) => self.set(false, &err.to_string()).await,
            Err(_) => self.set(false, "no answer in time").await,
        }
    }

    async fn set(&self, up: bool, reason: &str) {
        let changed = self
            .up
            .send_if_modified(|old| std::mem::replace(old, up) != up);
        if !changed {
            return;
        }
        let since = {
            let mut since = self.down_since.lock().unwrap();
            std::mem::replace(&mut *since, (!up).then(Instant::now))
        };
        // Left out of the log if the store does not answer either.
        let backlog = match &self.feed {
            Some(feed) => tokio::time::timeout(CHECK_TIMEOUT, feed.backlog()).await,
            None => return self.log(up, reason, since, None, None),
        };
        let backlog = backlog.ok().and_then(Result::ok);
        let waiting = backlog.map(|b| b.waiting);
        self.log(
            up,
            reason,
            since,
            waiting,
            backlog.map(|b| b.oldest.as_secs()),
        );
    }

    fn log(
        &self,
        up: bool,
        reason: &str,
        since: Option<Instant>,
        waiting: Option<u64>,
        oldest_s: Option<u64>,
    ) {
        if up {
            tracing::info!(
                event = "vector_index_available",
                input.waiting = waiting,
                input.oldest_s = oldest_s,
                output.down_ms = since.map(|at| at.elapsed().as_millis() as u64),
                output.inserts = "resumed",
                "vector index is back: inserts go on"
            );
        } else {
            tracing::error!(
                event = "vector_index_unavailable",
                input.waiting = waiting,
                input.oldest_s = oldest_s,
                output.inserts = "stopped",
                code = "vector_index_unavailable",
                reason,
                "vector index is away: inserts stop until it is back"
            );
        }
    }
}
