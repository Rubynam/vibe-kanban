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

use crate::{
    ports::RecordStoreError,
    services::{index_status::IndexStatus, ingest::Ingest},
};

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

#[derive(Clone)]
pub struct Metrics {
    ingest: Arc<Ingest>,
    max_bytes: u64,
    search: Arc<LatencyHistogram>,
    index: Option<Arc<IndexStatus>>,
}

impl Metrics {
    pub fn new(ingest: Arc<Ingest>, max_bytes: u64, search: Arc<LatencyHistogram>) -> Self {
        Self {
            ingest,
            max_bytes,
            search,
            index: None,
        }
    }

    pub fn with_index(mut self, index: Arc<IndexStatus>) -> Self {
        self.index = Some(index);
        self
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
        if let Some(index) = &self.index {
            render_index(&mut out, index).await?;
        }
        Ok(out)
    }
}

async fn render_index(out: &mut String, index: &IndexStatus) -> Result<(), RecordStoreError> {
    let backlog = index.backlog().await?;
    let (embedded, refused) = index.chunks();
    for (name, kind, help, value) in [
        (
            "session_store_index_waiting",
            "gauge",
            "Changes the vector index does not have yet.",
            backlog.waiting,
        ),
        (
            "session_store_index_oldest_waiting_seconds",
            "gauge",
            "How long the oldest of them waits.",
            backlog.oldest.as_secs(),
        ),
        (
            "session_store_index_chunks_embedded_total",
            "counter",
            "Chunks embedded.",
            embedded,
        ),
        (
            "session_store_index_chunks_refused_total",
            "counter",
            "Chunks the embedder refused, each try counted.",
            refused,
        ),
    ] {
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} {kind}");
        let _ = writeln!(out, "{name} {value}");
    }
    index.embed_time.render(
        out,
        "session_store_index_embed_duration_seconds",
        "Time taken to embed one batch of chunks.",
    );
    index.flush_time.render(
        out,
        "session_store_index_flush_duration_seconds",
        "Time taken to write one batch of changes to the vector index.",
    );
    index.search_time.render(
        out,
        "session_store_search_semantic_duration_seconds",
        "Time that searches spent on the embedder and the vector index.",
    );
    let name = "session_store_search_mode_total";
    let _ = writeln!(
        out,
        "# HELP {name} Searches by mode, and why by keywords only."
    );
    let _ = writeln!(out, "# TYPE {name} counter");
    for (fallback, count) in index.searches() {
        let mode = if fallback.is_none() {
            "hybrid"
        } else {
            "keywords"
        };
        let code = fallback.unwrap_or_default();
        let _ = writeln!(out, "{name}{{mode=\"{mode}\",code=\"{code}\"}} {count}");
    }
    Ok(())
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
