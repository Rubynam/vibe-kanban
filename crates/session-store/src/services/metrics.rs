//! Metrics (CAP-6): memory, sessions, evictions and search latency, as
//! Prometheus text. Aggregates over all orgs only: no ids, names or text.

use std::{
    fmt::Write,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::{ports::RecordStoreError, services::ingest::Ingest};

/// Upper bounds of the latency buckets, in seconds.
const BUCKETS: [f64; 13] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];

/// A Prometheus histogram of durations. Lock-free, so recording never waits.
#[derive(Default)]
pub struct LatencyHistogram {
    /// Per bucket, not cumulative; the last one is `+Inf`.
    counts: [AtomicU64; BUCKETS.len() + 1],
    sum_micros: AtomicU64,
}

impl LatencyHistogram {
    pub fn observe(&self, took: Duration) {
        let secs = took.as_secs_f64();
        let bucket = BUCKETS.iter().position(|le| secs <= *le);
        self.counts[bucket.unwrap_or(BUCKETS.len())].fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
    }

    fn render(&self, out: &mut String, name: &str, help: &str) {
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} histogram");
        let mut total = 0;
        for (i, count) in self.counts.iter().enumerate() {
            total += count.load(Ordering::Relaxed);
            let le = BUCKETS.get(i).map_or("+Inf".into(), |le| le.to_string());
            let _ = writeln!(out, "{name}_bucket{{le=\"{le}\"}} {total}");
        }
        let sum = self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6;
        let _ = writeln!(out, "{name}_sum {sum}");
        let _ = writeln!(out, "{name}_count {total}");
    }
}

pub struct Metrics {
    ingest: Arc<Ingest>,
    max_bytes: u64,
    search: Arc<LatencyHistogram>,
}

impl Metrics {
    pub fn new(ingest: Arc<Ingest>, max_bytes: u64, search: Arc<LatencyHistogram>) -> Self {
        Self {
            ingest,
            max_bytes,
            search,
        }
    }

    /// The text exposition format, version 0.0.4.
    pub async fn render(&self) -> Result<String, RecordStoreError> {
        let stats = self.ingest.stats().await?;
        let mut out = String::new();
        let mut one = |name: &str, kind: &str, help: &str, value: u64| {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {value}");
        };
        if let Some(memory_bytes) = stats.memory_bytes {
            one(
                "session_store_memory_bytes",
                "gauge",
                "Estimated bytes of stored data, evicted ids included.",
                memory_bytes,
            );
            one(
                "session_store_memory_max_bytes",
                "gauge",
                "The cap on session_store_memory_bytes.",
                self.max_bytes,
            );
        }
        one(
            "session_store_sessions",
            "gauge",
            "Sessions stored.",
            stats.sessions,
        );
        one(
            "session_store_storage_full_total",
            "counter",
            "Batches refused with storage_full.",
            stats.storage_full,
        );
        let name = "session_store_evicted_sessions_total";
        let _ = writeln!(out, "# HELP {name} Sessions evicted to stay under the cap.");
        let _ = writeln!(out, "# TYPE {name} counter");
        let evicted = stats.evicted;
        for (status, count) in [
            ("done", evicted.done),
            ("idle", evicted.idle),
            ("failed", evicted.failed),
        ] {
            let _ = writeln!(out, "{name}{{status=\"{status}\"}} {count}");
        }
        self.search.render(
            &mut out,
            "session_store_search_duration_seconds",
            "Time taken by searches, over REST and MCP.",
        );
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_cumulative() {
        let h = LatencyHistogram::default();
        h.observe(Duration::from_millis(3));
        h.observe(Duration::from_millis(300));
        h.observe(Duration::from_secs(90));
        let mut out = String::new();
        h.render(&mut out, "x", "help");
        assert!(out.contains("x_bucket{le=\"0.005\"} 1\n"), "{out}");
        assert!(out.contains("x_bucket{le=\"0.25\"} 1\n"), "{out}");
        assert!(out.contains("x_bucket{le=\"0.5\"} 2\n"), "{out}");
        assert!(out.contains("x_bucket{le=\"10\"} 2\n"), "{out}");
        assert!(out.contains("x_bucket{le=\"+Inf\"} 3\n"), "{out}");
        assert!(out.contains("x_sum 90.303\n"), "{out}");
        assert!(out.contains("x_count 3\n"), "{out}");
    }
}
