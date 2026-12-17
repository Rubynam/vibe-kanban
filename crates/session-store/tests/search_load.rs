//! Measures search on a large store while events come in: in memory, at the
//! cap, so that every batch evicts; or with four times the sessions in Postgres,
//! if `SESSION_STORE_TEST_DATABASE_URL` is set. Run it with
//!
//! ```text
//! cargo test --release --test search_load -- --ignored --nocapture
//! ```

mod common;

use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};
use session_store::{
    adapters::in_memory::records::{InMemoryRecordStore, Limits},
    auth::ProjectScope,
    domain::{KeepAll, SessionStatus},
    ports::{
        ChunkLocation, KeywordLookup, ProjectRecord, RecordStore, RecordStoreError, RecordTx,
        SessionFilter, SessionView, StoreStats,
    },
    services::{
        ingest::{Ingest, Ingested},
        query::{ListRequest, Lists, Page, QueryScope, SearchRequest, SessionQuery},
        search::Search,
    },
};
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0xA);
/// The memory cap.
const TARGET_BYTES: u64 = 400 * 1024 * 1024;
/// More than four times what fits under the cap.
const SESSIONS_IN_POSTGRES: u64 = 10_000;
const PROJECTS: usize = 50;
const VOCABULARY: f64 = 60_000.0;
/// Per searcher.
const SEARCHES: usize = 50;
const SEARCHERS: usize = 4;
/// The DW-07 trigger.
const P95_LIMIT: Duration = Duration::from_millis(500);
/// A first step: it only catches searches that are out of all proportion.
const P95_LIMIT_IN_POSTGRES: Duration = Duration::from_secs(60);

type Result<T> = std::result::Result<T, RecordStoreError>;

/// Times the keyword lookups. In memory, they hold the read lock for nearly all
/// of their duration.
struct Timed {
    inner: Arc<dyn RecordStore>,
    lookups: Mutex<Vec<Duration>>,
}

#[async_trait]
impl RecordStore for Timed {
    async fn begin(&self, org: Uuid) -> Result<Box<dyn RecordTx>> {
        self.inner.begin(org).await
    }
    async fn check(&self) -> Result<()> {
        self.inner.check().await
    }
    async fn sessions(
        &self,
        org: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
    ) -> Result<HashMap<Uuid, Arc<SessionView>>> {
        self.inner.sessions(org, ids, filter).await
    }
    async fn locate_chunks(
        &self,
        org: Uuid,
        ids: &[Uuid],
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
    ) -> Result<Vec<ChunkLocation>> {
        self.inner.locate_chunks(org, ids, filter, status).await
    }
    async fn aliases(&self, org: Uuid, key: &str) -> Result<Vec<String>> {
        self.inner.aliases(org, key).await
    }
    async fn session(&self, org: Uuid, id: Uuid) -> Result<Option<Arc<SessionView>>> {
        self.inner.session(org, id).await
    }
    async fn project(&self, org: Uuid, id: Uuid) -> Result<Option<ProjectRecord>> {
        self.inner.project(org, id).await
    }
    async fn list_sessions(
        &self,
        org: Uuid,
        filter: &SessionFilter,
        status: Option<&[SessionStatus]>,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: usize,
    ) -> Result<Vec<Arc<SessionView>>> {
        self.inner
            .list_sessions(org, filter, status, after, limit)
            .await
    }
    async fn lookup_keywords(
        &self,
        org: Uuid,
        keys: &[String],
        filter: &SessionFilter,
        max_chunks: Option<usize>,
    ) -> Result<KeywordLookup> {
        let start = Instant::now();
        let found = self.inner.lookup_keywords(org, keys, filter, max_chunks);
        let found = found.await;
        self.lookups.lock().unwrap().push(start.elapsed());
        found
    }
    async fn visible_chunks(&self, org: Uuid, filter: &SessionFilter) -> Result<u64> {
        self.inner.visible_chunks(org, filter).await
    }
    async fn revision(&self, org: Uuid) -> Result<u64> {
        self.inner.revision(org).await
    }
    async fn memory_bytes(&self) -> Result<Option<u64>> {
        self.inner.memory_bytes().await
    }
    async fn stats(&self) -> Result<StoreStats> {
        self.inner.stats().await
    }
}

/// Word `n` is about `1/n` as frequent as word 1, as in natural text.
fn words(rng: &mut StdRng, count: usize) -> String {
    let word = |_| {
        let n = VOCABULARY.powf(rng.random::<f64>()) as u32;
        if n.is_multiple_of(2) {
            format!("word{n}x")
        } else {
            format!("từ{n}")
        }
    };
    (0..count).map(word).collect::<Vec<_>>().join(" ")
}

async fn send(ingest: &Ingest, events: Vec<Value>) -> Ingested {
    let events = events.into_iter();
    let events = events.map(|e| Ok(serde_json::from_value(e).unwrap()));
    ingest.ingest(ORG, events.collect(), false).await.unwrap()
}

/// One finished session with five turns, so that it can be evicted.
fn session(rng: &mut StdRng, projects: &[Uuid]) -> Vec<Value> {
    let id = Uuid::from_u128(rng.random());
    let now = Utc::now();
    let since = now - chrono::Duration::seconds(rng.random_range(0..86_400));
    let mut events = vec![json!({
        "kind": "session_upserted", "session_id": id,
        "project_id": projects[rng.random_range(0..projects.len())], "name": "n",
        "executor": "CLAUDE_CODE", "created_at": now, "updated_at": now,
    })];
    for _ in 0..5 {
        let turn = Uuid::from_u128(rng.random());
        events.push(json!({
            "kind": "turn_upserted", "session_id": id, "turn_id": turn,
            "content_hash": turn.to_string(), "prompt": words(rng, 60),
            "summary": words(rng, 160), "created_at": now, "updated_at": now,
        }));
    }
    events.push(json!({
        "kind": "status_snapshot", "session_id": id, "stream_epoch": id, "seq": 1,
        "status": "done", "active_subagent": null, "at": since,
    }));
    events
}

/// Prints the distribution and returns the 95th percentile.
fn report(name: &str, mut times: Vec<Duration>) -> Duration {
    times.sort_unstable();
    let at = |q: f64| times[((times.len() - 1) as f64 * q) as usize];
    println!(
        "{name:<34} p50 {:>9.2?}  p95 {:>9.2?}  max {:>9.2?}",
        at(0.5),
        at(0.95),
        at(1.0)
    );
    at(0.95)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "slow: stores about 400 MB"]
async fn search_is_fast_on_a_large_store_during_ingest() {
    let records: Arc<dyn RecordStore> = match common::empty_database().await {
        Some(url) => Arc::new(common::postgres(&url).await),
        None => Arc::new(InMemoryRecordStore::new(Limits {
            max_bytes: TARGET_BYTES,
        })),
    };
    let in_memory = records.memory_bytes().await.unwrap().is_some();
    let ingest = Arc::new(Ingest::new(records.clone()));
    let timed = Arc::new(Timed {
        inner: records.clone(),
        lookups: Mutex::default(),
    });
    let search = Arc::new(Search::new(timed.clone(), Arc::new(KeepAll)));
    let mut rng = StdRng::seed_from_u64(5);

    let mut projects = Vec::new();
    for n in 0..PROJECTS {
        let event = json!({
            "kind": "project_upserted", "local_project_id": Uuid::from_u128(n as u128),
            "name": "p", "updated_at": Utc::now(),
        });
        let done = send(&ingest, vec![event]).await;
        projects.push(done.results[0].project_id.unwrap());
    }
    let mut sessions = 0;
    let is_full = async |sessions| {
        if in_memory {
            records.stats().await.unwrap().evicted.total() > 0
        } else {
            sessions >= SESSIONS_IN_POSTGRES
        }
    };
    while !is_full(sessions).await {
        let events = (0..20).flat_map(|_| session(&mut rng, &projects));
        send(&ingest, events.collect()).await;
        sessions += 20;
    }
    let stats = records.stats().await.unwrap();
    let mb = stats.memory_bytes.unwrap_or_default() >> 20;
    println!("{sessions} sessions sent, {} kept, {mb} MB", stats.sessions);

    let done = Arc::new(AtomicBool::new(false));
    let writer = tokio::spawn({
        let (ingest, projects, done) = (ingest.clone(), projects.clone(), done.clone());
        let mut rng = StdRng::seed_from_u64(6);
        async move {
            let mut times = Vec::new();
            while !done.load(Ordering::Relaxed) {
                let events = session(&mut rng, &projects);
                let start = Instant::now();
                send(&ingest, events).await;
                times.push(start.elapsed());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            times
        }
    });

    let some =
        |n: usize| ProjectScope::Only(projects[..n].iter().copied().collect::<BTreeSet<_>>());
    let scopes = [
        ("all projects", ProjectScope::All),
        ("1 of 50 projects", some(1)),
        ("25 of 50 projects", some(25)),
    ];
    let mut slowest = Duration::ZERO;
    for (scope_name, projects) in scopes {
        let scope = QueryScope {
            org_id: ORG,
            projects: projects.clone(),
            token_projects: projects,
        };
        // The last is about the longest query the API takes: 500 characters.
        for (query_name, count) in [("3 words", 3), ("50 words", 50)] {
            let searchers = (0..SEARCHERS).map(|_| {
                let queries: Vec<_> = (0..SEARCHES).map(|_| words(&mut rng, count)).collect();
                let (search, scope) = (search.clone(), scope.clone());
                tokio::spawn(async move {
                    let mut times = Vec::new();
                    for query in queries {
                        let req = SearchRequest {
                            query,
                            status: None,
                            page: Page {
                                limit: 20,
                                cursor: None,
                            },
                            lists: Lists::ALL,
                            semantic_depth: None,
                            clarify_round: None,
                        };
                        let start = Instant::now();
                        search.search(&scope, req).await.unwrap();
                        times.push(start.elapsed());
                    }
                    times
                })
            });
            let mut times = Vec::new();
            for searcher in searchers.collect::<Vec<_>>() {
                times.extend(searcher.await.unwrap());
            }
            let name = format!("{scope_name}, {query_name}");
            slowest = slowest.max(report(&name, times));
            let lookups = std::mem::take(&mut *timed.lookups.lock().unwrap());
            report("  of which a keyword lookup", lookups);
        }
        let mut times = Vec::new();
        for _ in 0..SEARCHES {
            let req = ListRequest {
                status: None,
                page: Page {
                    limit: 20,
                    cursor: None,
                },
            };
            let start = Instant::now();
            search.list(&scope, req).await.unwrap();
            times.push(start.elapsed());
        }
        report(&format!("{scope_name}, list"), times);
    }
    done.store(true, Ordering::Relaxed);
    report("ingest of 1 session, 5 turns", writer.await.unwrap());
    let after = records.stats().await.unwrap();
    let evicted = after.evicted.total() - stats.evicted.total();
    println!("{evicted} sessions evicted while searching");
    if in_memory {
        assert!(evicted > 0, "nothing was evicted while searching");
        assert!(after.memory_bytes.unwrap() <= TARGET_BYTES);
    }
    let limit = if in_memory {
        P95_LIMIT
    } else {
        P95_LIMIT_IN_POSTGRES
    };
    assert!(slowest < limit, "p95 is {slowest:?}, the limit {limit:?}");
}
