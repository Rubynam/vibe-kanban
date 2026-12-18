//! Search by meaning. `README.md` describes the scenarios, which need a real
//! Postgres and a real Qdrant and do nothing without them. The other tests run
//! on any record store.

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/scenarios.rs"]
mod scenarios;

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use common::{Proxy, Records, fakes::suggest};
use scenarios::{Log, fill_in, matches, read, scenarios, until};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use session_store::{
    auth::ProjectScope,
    domain::{EmbedderType, KeepAll, ModelSpec, Payload, Retention, SessionStatus},
    ports::{EmbedMode, Embedder, EmbedderError, IndexFeed, VectorIndex},
    services::{
        index_health::IndexHealth,
        index_status::IndexStatus,
        indexer::{Indexer, Timing},
        ingest::{Event, Ingest},
        metrics::Metrics,
        query::{
            Lists, Page, Position, QueryError, QueryScope, SearchPage, SearchRequest, SessionQuery,
        },
        search::Search,
        semantic::{SemanticSearch, SemanticSettings},
    },
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::subscriber::DefaultGuard;
use url::Url;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0xA);
const OTHER_ORG: Uuid = Uuid::from_u128(0xB);
const TIMING: Timing = Timing {
    tick: Duration::from_millis(20),
    flush_count: 5,
    flush_wait: Duration::from_millis(50),
    collection_check: Duration::from_millis(100),
    lease_retry: Duration::from_millis(100),
    embedder_retry: Duration::from_millis(100),
    refused_retry: Duration::from_secs(2),
    build_progress: Duration::from_secs(30),
};

const ALL: QueryScope = QueryScope {
    org_id: ORG,
    token_projects: ProjectScope::All,
    projects: ProjectScope::All,
};

/// What the embedder takes for the same thing.
const TOPICS: [&[&str]; 3] = [
    &["sign-in", "đăng nhập", "what is this about"],
    &["invoice", "hóa đơn"],
    &["soup", "phở"],
];

#[derive(Default)]
struct FakeEmbedder {
    away: bool,
    other_model: bool,
    slow: bool,
    refuses: Option<String>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<FakeEmbedder>>);

#[async_trait]
impl Embedder for Fake {
    fn spec(&self) -> ModelSpec {
        EmbedderType::default().spec()
    }

    async fn embed(&self, texts: &[String], _: &EmbedMode) -> Result<Vec<Vec<f32>>, EmbedderError> {
        if self.0.lock().unwrap().slow {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        let this = self.0.lock().unwrap();
        if this.away {
            return Err(EmbedderError::Unavailable("cannot connect"));
        }
        if this.other_model {
            let expected = self.spec().model_id;
            return Err(EmbedderError::WrongModel { expected });
        }
        if let Some(word) = &this.refuses
            && texts.iter().any(|t| t.contains(word))
        {
            return Err(EmbedderError::Rejected { status: 400 });
        }
        Ok(texts.iter().map(|text| vector(text)).collect())
    }
}

/// How often the text has words of each topic. Similarity is the cosine.
fn vector(text: &str) -> Vec<f32> {
    let text = text.to_lowercase();
    let mut vector = vec![0.0; 1024];
    for (i, words) in TOPICS.iter().enumerate() {
        vector[i] = words.iter().map(|w| text.matches(w).count()).sum::<usize>() as f32;
    }
    if vector.iter().all(|v| *v == 0.0) {
        vector[1023] = 1.0;
    }
    vector
}

struct Running {
    status: Arc<IndexStatus>,
    task: JoinHandle<()>,
    shutdown: CancellationToken,
}

struct World {
    records: Arc<dyn Records>,
    feed: Arc<dyn IndexFeed>,
    ingest: Ingest,
    search: Search,
    embedder: Fake,
    postgres: Proxy,
    qdrant_proxy: Proxy,
    qdrant: Url,
    prefix: String,
    indexer: Option<Running>,
    /// After the last page that was read.
    next: Option<Position>,
    log: Log,
    _guard: DefaultGuard,
}

fn address(url: &Url) -> String {
    format!("{}:{}", url.host_str().unwrap(), url.port().unwrap())
}

impl World {
    async fn new(filter: &str) -> Option<Self> {
        let mut database: Url = common::empty_database().await?.parse().unwrap();
        let qdrant = common::qdrant_url().await?;
        let (log, guard) = Log::start(filter);
        let postgres = Proxy::new(address(&database)).await;
        database.set_host(Some("127.0.0.1")).unwrap();
        database.set_port(Some(postgres.addr.port())).unwrap();
        let records = Arc::new(common::postgres(database.as_str()).await);
        Some(Self {
            ingest: Ingest::new(records.clone()),
            search: Search::new(records.clone(), Arc::new(KeepAll)),
            feed: records.clone(),
            records,
            embedder: Fake::default(),
            postgres,
            qdrant_proxy: Proxy::new(address(&qdrant)).await,
            qdrant,
            prefix: format!("test_{}_", Uuid::new_v4().simple()),
            indexer: None,
            next: None,
            log,
            _guard: guard,
        })
    }

    async fn start_indexer(&mut self) {
        let url: Url = format!("http://{}", self.qdrant_proxy.addr)
            .parse()
            .unwrap();
        let index = Arc::new(common::qdrant(&url, &self.prefix));
        let shutdown = CancellationToken::new();
        let health = IndexHealth::watch(
            index.clone(),
            Some(self.feed.clone()),
            Duration::from_millis(50),
            shutdown.clone(),
        );
        let embedder = Arc::new(self.embedder.clone());
        let indexer = Indexer::new(
            self.feed.clone(),
            index.clone(),
            embedder.clone(),
            health.await,
            TIMING,
        );
        let status = indexer.status();
        let settings = SemanticSettings::default();
        let semantic = SemanticSearch::new(embedder, index, status.clone(), settings);
        self.search =
            Search::new(self.records.clone(), Arc::new(KeepAll)).with_semantic(Some(semantic));
        let task = tokio::spawn(indexer.run(shutdown.clone()));
        self.indexer = Some(Running {
            status,
            task,
            shutdown,
        });
    }

    /// Its changes and the health check stop. Search goes on.
    async fn stop_indexer(&mut self) {
        let running = self.indexer.take().unwrap();
        running.shutdown.cancel();
        running.task.await.unwrap();
    }

    async fn reach(&self, state: &str) {
        let Some(running) = &self.indexer else { return };
        until(state, || async {
            running.status.state().as_str() == state
                && (state != "ready" || self.feed.backlog().await.unwrap().waiting == 0)
        })
        .await;
    }
}

/// Applies a batch. Returns the ids of its projects.
async fn send(ingest: &Ingest, org: Uuid, events: &Value) -> Vec<Uuid> {
    let events = events.as_array().unwrap().iter();
    let events = events.map(|e| Ok(Event::deserialize(e).unwrap())).collect();
    let done = ingest.ingest(org, events, false).await.unwrap();
    done.results.iter().filter_map(|r| r.project_id).collect()
}

fn org(step: &Value) -> Uuid {
    match step.get("org") {
        None => ORG,
        Some(name) if name == "other" => OTHER_ORG,
        Some(name) => panic!("no such org: {name}"),
    }
}

fn scope(org_id: Uuid, projects: ProjectScope) -> QueryScope {
    QueryScope {
        org_id,
        token_projects: projects.clone(),
        projects,
    }
}

fn request(query: &str, limit: u8, cursor: Option<Position>) -> SearchRequest {
    SearchRequest {
        query: query.into(),
        status: None,
        page: Page { limit, cursor },
        lists: Lists::ALL,
        semantic_depth: None,
        clarify_round: None,
    }
}

fn answer(found: &Result<SearchPage, QueryError>) -> Value {
    let found = match found {
        Ok(found) => found,
        Err(QueryError::Unavailable(_)) => return json!("unavailable"),
        Err(err) => panic!("{err:?}"),
    };
    let hits = found.hits.iter().map(|hit| {
        json!({"session_id": hit.session.session_id, "text": hit.best_chunk_text,
            "matched_keywords": hit.matched_keywords})
    });
    json!({"hits": hits.collect::<Vec<_>>(), "more": found.next.is_some()})
}

async fn perform(world: &mut World, step: &Value, saved: &mut HashMap<String, String>) -> Value {
    if let Some(events) = step.get("events") {
        let ids = send(&world.ingest, org(step), events).await;
        let names = step.get("save").and_then(Value::as_array);
        for (name, id) in names.into_iter().flatten().zip(ids) {
            saved.insert(name.as_str().unwrap().into(), id.to_string());
        }
    } else if let Some(what) = step.get("start") {
        match what.as_str().unwrap() {
            "postgres" => world.postgres.start().await,
            "qdrant" => world.qdrant_proxy.start().await,
            "indexer" => world.start_indexer().await,
            other => panic!("cannot start {other}"),
        }
    } else if let Some(what) = step.get("stop") {
        match what.as_str().unwrap() {
            "postgres" => world.postgres.stop().await,
            "qdrant" => world.qdrant_proxy.stop().await,
            "indexer" => world.stop_indexer().await,
            other => panic!("cannot stop {other}"),
        }
    } else if let Some(mode) = step.get("embedder") {
        *world.embedder.0.lock().unwrap() = FakeEmbedder {
            away: mode == "away",
            other_model: mode == "other_model",
            slow: mode == "slow",
            refuses: mode["refuses"].as_str().map(Into::into),
        };
    } else if step.get("drop_collection").is_some() {
        let index = common::qdrant(&world.qdrant, &world.prefix);
        let active = index.active().await.unwrap().unwrap();
        index.drop_collection(&active).await.unwrap();
    } else if let Some(search) = step.get("search") {
        let projects = match search.get("projects") {
            None => ProjectScope::All,
            Some(ids) => ProjectScope::Only(serde_json::from_value(ids.clone()).unwrap()),
        };
        let cursor = match search.get("page") {
            None => None,
            Some(_) => Some(world.next.take().expect("a page before this one")),
        };
        let limit = search.get("limit").map_or(10, |n| n.as_u64().unwrap());
        let mut req = request(search["query"].as_str().unwrap(), limit as u8, cursor);
        req.status = search
            .get("statuses")
            .map(|s| serde_json::from_value(s.clone()).unwrap());
        let found = world.search.search(&scope(org(step), projects), req).await;
        world.next = found.as_ref().ok().and_then(|page| page.next.clone());
        return json!({"answer": answer(&found)});
    } else {
        panic!("nothing to do: {step}");
    }
    let state = step.get("until").and_then(Value::as_str);
    world.reach(state.unwrap_or("ready")).await;
    json!({})
}

async fn run(scenario: &str) {
    let Some(mut world) = World::new("info").await else {
        return;
    };
    let input = read("semantic_search", "expected_input", scenario);
    let output = read("semantic_search", "expected_output", scenario);
    assert_eq!(input.len(), output.len(), "{scenario}: number of steps");
    let mut saved = HashMap::new();
    for (step, expected) in input.iter().zip(&output) {
        let name = step["step"].as_str().unwrap();
        assert_eq!(step["step"], expected["step"], "{scenario}: order of steps");
        let before = world.log.events().len();
        let step = fill_in(step, &saved);
        let mut actual = perform(&mut world, &step, &mut saved).await;

        // The indexer has scenarios of its own.
        let mut lines = world.log.events().split_off(before);
        lines.retain(|line| line["event"].as_str().unwrap().contains("search_"));
        println!("[{scenario}] {name}\n  input:  {step}");
        if let Some(answer) = actual.get("answer") {
            println!("  output: {answer}");
        }
        for line in &lines {
            println!("  log:    {line}");
        }
        let actual = actual.as_object_mut().unwrap();
        if !lines.is_empty() {
            actual.insert("log".into(), lines.into());
        }
        let actual = Value::Object(std::mem::take(actual));
        let mut expected: Map<_, _> = fill_in(expected, &saved).as_object().unwrap().clone();
        expected.remove("step");
        let expected = Value::Object(expected);
        assert!(
            matches(&actual, &expected),
            "{scenario}, {name}\n  actual:   {actual}\n  expected: {expected}"
        );
    }
}

scenarios!("semantic_search":
    meaning_only,
    words_and_meaning,
    several_chunks_of_a_session,
    nothing_similar,
    only_stop_words,
    other_org_and_project,
    old_status,
    deleted_session,
    next_page,
    no_index_settings,
    index_is_built,
    index_lacks_changes,
    qdrant_away,
    collection_deleted,
    embedder_away,
    embedder_serves_another_model,
    embedder_refuses_the_query,
    embedder_too_slow,
    postgres_away,
);

// ---- Beyond single scenarios ----

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// Session `n` with one turn.
fn session(n: u128, project: Option<Uuid>, prompt: &str) -> Value {
    json!([
        {"kind": "session_upserted", "session_id": id(n), "project_id": project, "name": null,
            "executor": "CLAUDE_CODE", "created_at": "2026-12-13T10:00:00Z",
            "updated_at": "2026-12-13T10:00:00Z"},
        {"kind": "turn_upserted", "session_id": id(n), "turn_id": id(n + 0x1000),
            "content_hash": prompt, "prompt": prompt, "summary": null,
            "created_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:00:00Z"},
    ])
}

/// The first chunk of session `n`.
async fn chunk(records: &Arc<dyn Records>, org: Uuid, n: u128) -> Uuid {
    let session = records.session(org, id(n)).await.unwrap().unwrap();
    let turn = session.turns.values().next().unwrap();
    turn.chunks()[0].id
}

fn sessions(page: &SearchPage) -> Vec<u128> {
    let hits = page.hits.iter();
    hits.map(|hit| hit.session.session_id.as_u128()).collect()
}

struct Drops(Uuid);

impl Retention for Drops {
    fn keeps(&self, session: &Payload) -> bool {
        session.session_id != self.0
    }
}

/// The index is behind, or wrong. Only the record store decides.
#[tokio::test]
async fn what_the_store_does_not_admit_is_never_shown() {
    let records = common::records().await;
    let ingest = Ingest::new(records.clone());
    let project = |n: u128| {
        json!([{"kind": "project_upserted", "local_project_id": id(n), "name": "p",
            "updated_at": "2026-12-13T10:00:00Z"}])
    };
    let mine = send(&ingest, ORG, &project(1)).await[0];
    let hidden = send(&ingest, ORG, &project(2)).await[0];
    for (org, n, project) in [
        (ORG, 1, Some(mine)),
        (ORG, 2, Some(hidden)),
        (ORG, 3, Some(mine)),
        (ORG, 4, Some(mine)),
        (OTHER_ORG, 5, None),
    ] {
        send(&ingest, org, &session(n, project, &format!("text {n}"))).await;
    }
    let running = json!([{"kind": "status_snapshot", "session_id": id(4), "stream_epoch": id(9),
        "seq": 1, "status": "running", "active_subagent": null, "at": "2026-12-13T11:00:00Z"}]);
    send(&ingest, ORG, &running).await;

    let mut chunks = vec![id(0xDEAD)];
    for (org, n) in [(OTHER_ORG, 5), (ORG, 4), (ORG, 3), (ORG, 2), (ORG, 1)] {
        chunks.push(chunk(&records, org, n).await);
    }
    let (semantic, _) = suggest(chunks, SemanticSettings::default()).await;
    let search = Search::new(records, Arc::new(Drops(id(3)))).with_semantic(Some(semantic));
    let mut req = request("đăng nhập", 20, None);
    let all = search.search(&ALL, req.clone());
    assert_eq!(sessions(&all.await.unwrap()), [4, 2, 1]);
    let only = scope(ORG, ProjectScope::Only([mine].into()));
    let found = search.search(&only, req.clone()).await.unwrap();
    assert_eq!(sessions(&found), [4, 1]);
    req.status = Some(vec![SessionStatus::Todo]);
    let found = search.search(&only, req.clone()).await.unwrap();
    assert_eq!(sessions(&found), [1]);
    assert_eq!(found.hits[0].best_chunk_text, "text 1");
    let other_org = scope(OTHER_ORG, ProjectScope::All);
    let other = search.search(&other_org, req);
    assert_eq!(sessions(&other.await.unwrap()), [5]);
}

#[tokio::test]
async fn the_lists_are_fused_as_configured() {
    let records = common::records().await;
    let ingest = Ingest::new(records.clone());
    for (n, text) in [
        (1, "walrus"),
        (2, "a walrus in another text"),
        (3, "nothing"),
    ] {
        send(&ingest, ORG, &session(n, None, text)).await;
    }
    let chunks = [chunk(&records, ORG, 2).await, chunk(&records, ORG, 3).await];
    for (k, weight) in [(60, 1.0), (60, 0.5), (1, 1.0), (1, 5.0), (1000, 0.01)] {
        let settings = SemanticSettings {
            weight,
            ..Default::default()
        };
        let (semantic, _) = suggest(chunks, settings).await;
        let search = Search::new(records.clone(), Arc::new(KeepAll))
            .with_rrf_k(k)
            .with_semantic(Some(semantic));
        let req = request("walrus", 20, None);
        let found = search.search(&ALL, req).await;
        let found = found.unwrap();
        let k = f64::from(k);
        let mut expected = [
            (1, 1.0 / (k + 1.0)),
            (2, 1.0 / (k + 2.0) + weight / (k + 1.0)),
            (3, weight / (k + 2.0)),
        ];
        expected.sort_by(|a, b| b.1.total_cmp(&a.1));
        assert_eq!(sessions(&found), expected.map(|(n, _)| n), "{k} {weight}");
        for (hit, (n, score)) in found.hits.iter().zip(expected) {
            assert!((f64::from(hit.score) - score).abs() < 1e-6, "{k} {weight}");
            let words: &[&str] = if n == 3 { &[] } else { &["walrus"] };
            assert_eq!(hit.matched_keywords, words);
        }
    }
}

#[tokio::test]
async fn the_limits_are_as_configured() {
    let records = common::records().await;
    let ingest = Ingest::new(records.clone());
    let mut chunks = Vec::new();
    for n in 1..=12 {
        send(&ingest, ORG, &session(n, None, &format!("text {n}"))).await;
        chunks.push(chunk(&records, ORG, n).await);
    }
    for (max_sessions, min_score) in [(10, 0.5), (2, 0.25)] {
        let settings = SemanticSettings {
            max_sessions,
            min_score,
            ..Default::default()
        };
        let (semantic, index) = suggest(chunks.clone(), settings).await;
        let search = Search::new(records.clone(), Arc::new(KeepAll)).with_semantic(Some(semantic));
        let req = request("đăng nhập", 20, None);
        let found = search.search(&ALL, req).await;
        let expected: Vec<u128> = (1..=max_sessions as u128).collect();
        assert_eq!(sessions(&found.unwrap()), expected);
        let asked = (max_sessions as u64 * 10, Some(min_score as f32));
        assert_eq!(*index.asked.lock().unwrap(), [asked]);
    }
}

#[tokio::test]
async fn a_slow_embedder_costs_no_more_than_the_deadline() {
    let Some(mut world) = World::new("info").await else {
        return;
    };
    world.start_indexer().await;
    world.reach("ready").await;
    world.embedder.0.lock().unwrap().slow = true;
    let started = Instant::now();
    let req = request("đăng nhập", 10, None);
    let found = world.search.search(&ALL, req);
    assert!(found.await.unwrap().hits.is_empty());
    let took = started.elapsed();
    let deadline = SemanticSettings::default().deadline;
    assert!(took >= deadline && took < deadline * 3, "{took:?}");
    assert!(world.log.text().contains(r#""took_ms":5"#));
    world.stop_indexer().await;
}

#[tokio::test]
async fn query_and_session_text_stay_out_of_the_log_and_the_metrics() {
    const MARKER: &str = "walrusmarker";
    let Some(mut world) = World::new("trace").await else {
        return;
    };
    world.start_indexer().await;
    let text = format!("{MARKER} sign-in");
    send(&world.ingest, ORG, &session(1, None, &text)).await;
    world.reach("ready").await;
    let status = world.indexer.as_ref().unwrap().status.clone();
    let query = format!("{MARKER} đăng nhập");
    let found = world.search.search(&ALL, request(&query, 10, None)).await;
    assert_eq!(sessions(&found.unwrap()), [1]);
    world.embedder.0.lock().unwrap().refuses = Some(MARKER.into());
    world
        .search
        .search(&ALL, request(&query, 10, None))
        .await
        .unwrap();
    *world.embedder.0.lock().unwrap() = FakeEmbedder::default();
    world.stop_indexer().await;
    // The health check has stopped too, so the search itself finds out.
    world.qdrant_proxy.stop().await;
    world
        .search
        .search(&ALL, request(&query, 10, None))
        .await
        .unwrap();
    let ingest = Arc::new(Ingest::new(world.records.clone()));
    let metrics = Metrics::new(ingest, 1, Arc::default()).with_index(status);
    let metrics = metrics.render().await.unwrap();
    for (code, mode) in [
        ("", "hybrid"),
        ("query_refused", "keywords"),
        ("vector_index_unavailable", "keywords"),
    ] {
        let line =
            format!("session_store_search_mode_total{{mode=\"{mode}\",code=\"{code}\"}} 1\n");
        assert!(metrics.contains(&line), "{metrics}");
    }
    assert!(metrics.contains("session_store_search_semantic_duration_seconds_count 3\n"));

    world.postgres.stop().await;
    let failed = world.search.search(&ALL, request(&query, 10, None)).await;
    let failed = failed.unwrap_err();
    assert!(!format!("{failed:?} {failed}").contains(MARKER));

    let log = world.log.text();
    for event in [
        "search_finished",
        "search_failed",
        "semantic_search_unavailable",
    ] {
        assert!(log.contains(event), "{event}");
    }
    assert!(!log.contains(MARKER) && !metrics.contains(MARKER));
}
