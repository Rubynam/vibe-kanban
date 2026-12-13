//! The indexer on a real Postgres and a real Qdrant. `README.md` describes the
//! scenarios. Does nothing without both test servers.

#[path = "../common/mod.rs"]
mod common;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use common::Proxy;
use qdrant_client::{
    Qdrant,
    qdrant::{ScrollPointsBuilder, point_id::PointIdOptions, value::Kind},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use session_store::{
    adapters::postgres::PostgresRecordStore,
    domain::{EmbedderType, ModelSpec},
    ports::{EmbedMode, Embedder, EmbedderError, IndexFeed, RecordStore, Target, VectorIndex},
    services::{
        index_health::IndexHealth,
        index_status::{IndexState, IndexStatus},
        indexer::{Indexer, Timing},
        ingest::{Event, Ingest, Outcome},
        metrics::Metrics,
    },
};
use sqlx::{Connection, PgConnection, Row};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::subscriber::DefaultGuard;
use url::Url;
use uuid::Uuid;

const ORG: Uuid = Uuid::from_u128(0xA);
const OTHER_ORG: Uuid = Uuid::from_u128(0xB);
const PATIENCE: Duration = Duration::from_secs(30);
/// Nothing more is logged if nothing was for this long.
const QUIET: Duration = Duration::from_millis(200);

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

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// For this thread, which is the only one a test has.
    fn start(filter: &str) -> (Self, DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = session_store::log_subscriber(move || writer.clone(), filter.into());
        (log, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The lines with an `event`: its fields, and the level.
    fn events(&self) -> Vec<Value> {
        let text = self.text();
        let lines = text.lines().filter_map(|line| {
            let mut line: Value = serde_json::from_str(line).unwrap();
            let level = line["level"].as_str().unwrap().to_lowercase();
            let Value::Object(fields) = line["fields"].take() else {
                return None;
            };
            fields.contains_key("event").then(|| {
                let mut out = Map::new();
                out.insert("level".into(), level.into());
                let mut fields: Vec<_> = fields.into_iter().collect();
                fields.retain(|(name, _)| !["message", "took_ms", "reason"].contains(&&**name));
                out.extend(fields);
                Value::Object(out)
            })
        });
        lines.collect()
    }
}

#[derive(Default)]
struct FakeEmbedder {
    away: bool,
    other_model: bool,
    refuses: Option<String>,
    /// Goes away after this many texts.
    away_after: Option<usize>,
    embedded: Vec<String>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<FakeEmbedder>>);

#[async_trait]
impl Embedder for Fake {
    fn spec(&self) -> ModelSpec {
        EmbedderType::default().spec()
    }

    async fn embed(&self, texts: &[String], _: &EmbedMode) -> Result<Vec<Vec<f32>>, EmbedderError> {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut this = self.0.lock().unwrap();
        if let Some(left) = this.away_after {
            if left < texts.len() {
                this.away = true;
                this.away_after = None;
            } else {
                this.away_after = Some(left - texts.len());
            }
        }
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
        this.embedded.extend_from_slice(texts);
        Ok(texts.iter().map(|text| vector(text)).collect())
    }
}

fn vector(text: &str) -> Vec<f32> {
    let mut vector = vec![0.01; 1024];
    for (i, byte) in text.bytes().enumerate() {
        vector[(i * 31 + usize::from(byte)) % 1024] += 1.0;
    }
    vector
}

struct Running {
    status: Arc<IndexStatus>,
    task: JoinHandle<()>,
    shutdown: CancellationToken,
}

struct World {
    database: String,
    records: Arc<PostgresRecordStore>,
    ingest: Arc<Ingest>,
    embedder: Fake,
    /// Between the indexer and Qdrant.
    proxy: Proxy,
    qdrant: Url,
    prefix: String,
    indexers: HashMap<String, Running>,
    log: Log,
    _guard: DefaultGuard,
}

impl World {
    async fn new(filter: &str) -> Option<Self> {
        let database = common::empty_database().await?;
        let qdrant = common::qdrant_url().await?;
        let (log, guard) = Log::start(filter);
        let host = qdrant.host_str().unwrap();
        let proxy = Proxy::new(format!("{host}:{}", qdrant.port().unwrap())).await;
        let records = Arc::new(common::postgres(&database).await);
        Some(Self {
            ingest: Arc::new(Ingest::new(records.clone())),
            records,
            database,
            embedder: Fake::default(),
            proxy,
            qdrant,
            prefix: format!("test_{}_", Uuid::new_v4().simple()),
            indexers: HashMap::new(),
            log,
            _guard: guard,
        })
    }

    async fn start_indexer(&mut self, name: &str) {
        let url: Url = format!("http://{}", self.proxy.addr).parse().unwrap();
        let index = Arc::new(common::qdrant(&url, &self.prefix));
        let feed: Arc<dyn IndexFeed> = self.records.clone();
        let shutdown = CancellationToken::new();
        let health = IndexHealth::watch(
            index.clone(),
            Some(feed.clone()),
            Duration::from_millis(50),
            shutdown.clone(),
        );
        let embedder = Arc::new(self.embedder.clone());
        let indexer = Indexer::new(feed, index, embedder, health.await, TIMING);
        let status = indexer.status();
        let task = tokio::spawn(indexer.run(shutdown.clone()));
        let running = Running {
            status,
            task,
            shutdown,
        };
        self.indexers.insert(name.into(), running);
    }

    async fn stop_indexer(&mut self, name: &str) {
        let running = self.indexers.remove(name).unwrap();
        running.shutdown.cancel();
        running.task.await.unwrap();
    }

    /// Applies a batch. Returns the ids of its projects.
    async fn send(&self, org: Uuid, events: Value) -> Vec<Uuid> {
        let events = events.as_array().unwrap().iter();
        let events = events.map(|e| Ok(Event::deserialize(e).unwrap())).collect();
        let done = self.ingest.ingest(org, events, false).await.unwrap();
        done.results.iter().filter_map(|r| r.project_id).collect()
    }

    /// Straight to Qdrant, whatever the proxy does.
    async fn points(&self) -> BTreeMap<Uuid, BTreeMap<String, Option<String>>> {
        let client = Qdrant::from_url(self.qdrant.as_str())
            .skip_compatibility_check()
            .build()
            .unwrap();
        let all = ScrollPointsBuilder::new(format!("{}chunks", self.prefix))
            .limit(10_000)
            .with_payload(true);
        let Ok(found) = client.scroll(all).await else {
            return BTreeMap::new();
        };
        let points = found.result.into_iter().map(|p| {
            let Some(PointIdOptions::Uuid(id)) = p.id.unwrap().point_id_options else {
                panic!("not a UUID");
            };
            let payload = p.payload.into_iter().map(|(name, value)| {
                let value = match value.kind.unwrap() {
                    Kind::NullValue(_) => None,
                    Kind::StringValue(s) => Some(s),
                    Kind::IntegerValue(n) => Some(n.to_string()),
                    other => panic!("{other:?}"),
                };
                (name, value)
            });
            (id.parse().unwrap(), payload.collect())
        });
        points.collect()
    }

    /// What the index should hold, from the rows in Postgres.
    async fn expected_points(&self) -> BTreeMap<Uuid, BTreeMap<String, Option<String>>> {
        let mut conn = PgConnection::connect(&self.database).await.unwrap();
        let rows = sqlx::query(
            "SELECT c.id, s.org_id, s.id AS session_id, s.project_id, s.status, s.executor,
                 s.active_subagent, s.status_since
             FROM chunk c JOIN turn t ON t.org_id = c.org_id AND t.id = c.turn_id
             JOIN session s ON s.org_id = t.org_id AND s.id = t.session_id",
        );
        let rows = rows.fetch_all(&mut conn).await.unwrap();
        let spec = EmbedderType::default().spec();
        let points = rows.iter().map(|r| {
            let uuid = |name| Some(r.get::<Uuid, _>(name).to_string());
            let since: chrono::DateTime<chrono::Utc> = r.get("status_since");
            let payload = [
                ("org_id", uuid("org_id")),
                ("kind", Some("chunk".into())),
                ("session_id", uuid("session_id")),
                ("project_id", uuid("project_id")),
                ("status", Some(r.get("status"))),
                ("executor", Some(r.get("executor"))),
                ("active_subagent", r.get("active_subagent")),
                (
                    "status_since",
                    Some(since.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
                ),
                ("card_template_version", None),
                ("model_id", Some(spec.model_id.into())),
                ("dim", Some(spec.dim.to_string())),
                (
                    "normalizer_version",
                    Some(session_store::domain::NORMALIZER_VERSION.to_string()),
                ),
            ];
            let payload = payload.map(|(name, value)| (name.to_owned(), value));
            (r.get("id"), payload.into_iter().collect())
        });
        points.collect()
    }

    async fn outbox(&self) -> BTreeMap<String, i64> {
        let mut conn = PgConnection::connect(&self.database).await.unwrap();
        let rows = sqlx::query("SELECT kind, count(*) AS n FROM outbox GROUP BY kind");
        let rows = rows.fetch_all(&mut conn).await.unwrap();
        rows.iter().map(|r| (r.get("kind"), r.get("n"))).collect()
    }

    async fn idle(&self) -> bool {
        let mut states = self.indexers.values().map(|i| i.status.state());
        states.any(|s| s == IndexState::Ready) && self.records.backlog().await.unwrap().waiting == 0
    }

    /// Waits until nothing waits, and compares the index with Postgres.
    async fn assert_in_sync(&self) {
        until("the index is idle", || self.idle()).await;
        let expected = self.expected_points().await;
        let points = self.points().await;
        let ids = |points: &BTreeMap<Uuid, _>| points.keys().copied().collect::<BTreeSet<_>>();
        assert_eq!(ids(&points), ids(&expected));
        assert_eq!(points, expected);
    }

    fn embedded(&self) -> usize {
        self.embedder.0.lock().unwrap().embedded.len()
    }
}

async fn until<F: Future<Output = bool>>(what: &str, mut done: impl FnMut() -> F) {
    let start = Instant::now();
    while !done().await {
        assert!(start.elapsed() < PATIENCE, "still waiting: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ---- Scenarios ----

fn folder(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/indexer")
        .join(name)
}

/// The file, with each `{{name}}` replaced.
fn read(folder_name: &str, scenario: &str) -> Vec<Value> {
    let path = folder(folder_name).join(format!("{scenario}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
}

fn fill_in(value: &Value, saved: &HashMap<String, String>) -> Value {
    let mut text = value.to_string();
    for (name, id) in saved {
        text = text.replace(&format!("{{{{{name}}}}}"), id);
    }
    assert!(!text.contains("{{"), "unknown name: {text}");
    serde_json::from_str(&text).unwrap()
}

/// Each part becomes exactly one chunk.
fn expand_parts(events: &mut Value) {
    for event in events.as_array_mut().unwrap() {
        if let Some(parts) = event.pointer("/prompt/parts") {
            let parts = parts.as_array().unwrap().iter();
            let parts = parts.map(|p| format!("{} ", p.as_str().unwrap()).repeat(1000));
            event["prompt"] = parts.collect::<String>().into();
        }
    }
}

fn turn(session: &str, n: u128, prompt: &str) -> Value {
    json!({"kind": "turn_upserted", "session_id": session, "turn_id": Uuid::from_u128(0x7000 + n),
        "content_hash": prompt, "prompt": prompt, "summary": null,
        "created_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:00:00Z"})
}

/// Whether `actual` is `expected`, which may have placeholders.
fn matches(actual: &Value, expected: &Value) -> bool {
    let is_uuid = |s: &str| Uuid::parse_str(s).is_ok();
    match (expected.as_str(), actual) {
        (Some("<uuid>"), Value::String(s)) => is_uuid(s),
        (Some("<uuids>"), Value::String(s)) => s.split(',').all(is_uuid),
        (Some("<number>"), actual) => actual.is_u64(),
        _ => match (expected, actual) {
            (Value::Object(expected), Value::Object(actual)) => {
                expected.len() == actual.len()
                    && expected
                        .iter()
                        .all(|(k, v)| actual.get(k).is_some_and(|a| matches(a, v)))
            }
            (Value::Array(expected), Value::Array(actual)) => {
                expected.len() == actual.len()
                    && expected.iter().zip(actual).all(|(e, a)| matches(a, e))
            }
            _ => expected == actual,
        },
    }
}

async fn perform(world: &mut World, step: &Value, saved: &mut HashMap<String, String>) {
    if let Some(events) = step.get("events") {
        let mut events = events.clone();
        expand_parts(&mut events);
        let ids = world.send(ORG, events).await;
        let names = step.get("save").and_then(Value::as_array);
        for (name, id) in names.into_iter().flatten().zip(ids) {
            saved.insert(name.as_str().unwrap().into(), id.to_string());
        }
    } else if let Some(count) = step.get("turns") {
        let session = step["session_id"].as_str().unwrap();
        let turns = 0..u128::from(count.as_u64().unwrap());
        let turns = turns.map(|n| turn(session, n, &format!("turn {n}")));
        world.send(ORG, turns.collect()).await;
    } else if let Some(what) = step.get("start") {
        match what.as_str().unwrap() {
            "qdrant" => world.proxy.start().await,
            indexer => world.start_indexer(indexer).await,
        }
    } else if let Some(what) = step.get("stop") {
        match what.as_str().unwrap() {
            "qdrant" => world.proxy.stop().await,
            indexer => world.stop_indexer(indexer).await,
        }
    } else if let Some(mode) = step.get("embedder") {
        let mut fake = world.embedder.0.lock().unwrap();
        let embedded = std::mem::take(&mut fake.embedded);
        *fake = FakeEmbedder {
            away: mode == "away",
            other_model: mode == "other_model",
            refuses: mode["refuses"].as_str().map(Into::into),
            away_after: mode["away_after"].as_u64().map(|n| n as usize),
            embedded,
        };
    } else if step.get("drop_collection").is_some() {
        let index = common::qdrant(&world.qdrant, &world.prefix);
        let active = index.active().await.unwrap().unwrap();
        index.drop_collection(&active).await.unwrap();
    } else {
        panic!("nothing to do: {step}");
    }
}

/// What can be compared with a step of the output, apart from the log.
async fn observe(world: &World, expected: &Value) -> Value {
    let mut out = Map::new();
    if expected.get("index").is_some() {
        let status = &world.indexers["indexer"].status;
        let waiting = world.records.backlog().await.unwrap().waiting;
        out.insert(
            "index".into(),
            json!({"state": status.state(), "waiting": waiting}),
        );
    }
    if expected.get("points").is_some() {
        out.insert("points".into(), world.points().await.len().into());
    }
    if expected.get("outbox").is_some() {
        out.insert("outbox".into(), json!(world.outbox().await));
    }
    Value::Object(out)
}

async fn run(scenario: &str) {
    let Some(mut world) = World::new("info").await else {
        return;
    };
    let (input, output) = (
        read("expected_input", scenario),
        read("expected_output", scenario),
    );
    assert_eq!(input.len(), output.len(), "{scenario}: number of steps");
    let mut saved = HashMap::new();
    let prefix = world.prefix.clone();
    for (step, expected) in input.iter().zip(&output) {
        let name = step["step"].as_str().unwrap();
        assert_eq!(step["step"], expected["step"], "{scenario}: order of steps");
        let before = world.log.events().len();
        let step = fill_in(step, &saved);
        perform(&mut world, &step, &mut saved).await;

        let expected = fill_in(expected, &saved);
        let log = expected.get("log").and_then(Value::as_array);
        let mut state = expected.clone();
        let state = state.as_object_mut().unwrap();
        state.retain(|key, _| !["step", "log"].contains(&key.as_str()));
        let state = Value::Object(state.clone());
        let lines = |world: &World| {
            let lines = world.log.events().split_off(before);
            let lines = Value::from(lines).to_string().replace(&prefix, "");
            serde_json::from_str::<Vec<Value>>(&lines).unwrap()
        };
        let start = Instant::now();
        loop {
            let logged = log.is_none_or(|log| lines(&world).len() >= log.len());
            let idle = log.is_some() || world.idle().await;
            if logged && idle && matches(&observe(&world, &state).await, &state) {
                break;
            }
            if start.elapsed() > PATIENCE {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(QUIET).await;

        let actual = lines(&world);
        println!("[{scenario}] {name}\n  input:  {step}");
        for line in &actual {
            println!("  output: {line}");
        }
        let now = observe(&world, &state).await;
        assert!(
            matches(&now, &state),
            "{scenario}, {name}: {now} is not {state}"
        );
        let Some(log) = log else { continue };
        for (i, line) in log.iter().enumerate() {
            let actual = actual.get(i).unwrap_or(&Value::Null);
            assert!(
                matches(actual, line),
                "{scenario}, {name}: line {i}\n  actual:   {actual}\n  expected: {line}"
            );
        }
        assert_eq!(actual.len(), log.len(), "{scenario}, {name}: more lines");
    }
    if !world.indexers.is_empty() {
        world.assert_in_sync().await;
    }
}

macro_rules! scenarios {
    ($($name:ident),* $(,)?) => {
        $(#[tokio::test]
        async fn $name() {
            run(stringify!($name)).await;
        })*

        #[test]
        fn every_file_is_a_scenario() {
            let expected = BTreeSet::from([$(concat!(stringify!($name), ".json").to_owned()),*]);
            for name in ["expected_input", "expected_output"] {
                let files = std::fs::read_dir(folder(name)).unwrap();
                let files = files.map(|f| f.unwrap().file_name().into_string().unwrap());
                assert_eq!(files.collect::<BTreeSet<_>>(), expected, "{name}");
            }
        }
    };
}

scenarios!(
    new_turn,
    turn_shrinks,
    turn_changes_partly,
    session_changes,
    session_deleted,
    project_deleted,
    moved_then_project_deleted,
    deleted_and_created_again,
    qdrant_away,
    embedder_away,
    embedder_serves_another_model,
    embedder_refuses_a_text,
    collection_deleted,
    restart_in_a_build,
    two_servers,
    no_index,
);

// ---- Beyond single scenarios ----

fn session(id: &str, project: Option<Uuid>) -> Value {
    json!({"kind": "session_upserted", "session_id": id, "project_id": project, "name": null,
        "executor": "CLAUDE_CODE", "created_at": "2026-12-13T10:00:00Z",
        "updated_at": "2026-12-13T10:00:00Z"})
}

/// Sends random events while Qdrant, the embedder and the indexer come and go.
#[tokio::test]
async fn the_index_ends_up_equal_to_postgres_whatever_happens() {
    for seed in 0..4 {
        let Some(mut world) = World::new("info").await else {
            return;
        };
        chaos(&mut world, seed).await;
    }
}

async fn chaos(world: &mut World, seed: u64) {
    use rand::{Rng, SeedableRng};
    println!("seed {seed}");
    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    let local = [1, 2, 3].map(|n| Uuid::from_u128(0x100 + n));
    let project = |n: usize| {
        json!([{"kind": "project_upserted", "local_project_id": local[n], "name": "p",
            "updated_at": "2026-12-13T10:00:00Z"}])
    };
    let mut projects = Vec::new();
    for n in 0..3 {
        projects.push(world.send(ORG, project(n)).await[0]);
        projects.push(world.send(OTHER_ORG, project(n)).await[0]);
    }
    world.start_indexer("indexer").await;
    let (mut qdrant_up, mut running, mut seq) = (true, true, 0);
    for round in 0_u32..250 {
        let org_nr = rng.random_range(0..2);
        let org = [ORG, OTHER_ORG][org_nr];
        // The same session and turn ids in both orgs.
        let sid = Uuid::from_u128(0x500 + rng.random_range(0..5_u128)).to_string();
        let nr = rng.random_range(0..3);
        let target = projects[nr * 2 + org_nr];
        let at = format!("2026-12-13T{:02}:{:02}:00Z", 11 + round / 60, round % 60);
        let known = {
            let id = sid.parse().unwrap();
            let tx = world.records.session(org, id).await.unwrap();
            tx.is_some()
        };
        match rng.random_range(0..12) {
            0..=3 if known => {
                let parts = rng.random_range(0..4);
                let word = ["ox", "elk", "bat"][rng.random_range(0..3)];
                let text = format!("{word} ").repeat(1400 * parts / 2 + 1);
                let mut event = turn(&sid, rng.random_range(0..4) + 10 * sid_nr(&sid), &text);
                event["content_hash"] = format!("{round}").into();
                event["updated_at"] = at.into();
                world.send(org, json!([event])).await;
            }
            4..=5 if known => {
                seq += 1;
                let status = ["todo", "running", "idle", "done"][rng.random_range(0..4)];
                let event = json!({"kind": "status_snapshot", "session_id": sid,
                    "stream_epoch": Uuid::from_u128(9), "seq": seq, "status": status,
                    "active_subagent": "explorer", "at": at});
                world.send(org, json!([event])).await;
            }
            6 if known => {
                let event = json!({"kind": "session_moved", "session_id": sid,
                    "project_id": target});
                world.send(org, json!([event])).await;
            }
            7 if known => {
                let gone = json!({"kind": "session_deleted", "session_id": sid});
                world.send(org, json!([gone])).await;
            }
            8 if round % 5 == 0 => {
                let gone = json!({"kind": "project_deleted", "project_id": target});
                world.send(org, json!([gone])).await;
                projects[nr * 2 + org_nr] = world.send(org, project(nr)).await[0];
            }
            8 if round % 5 == 1 => {
                let index = common::qdrant(&world.qdrant, &world.prefix);
                if let Some(active) = index.active().await.unwrap() {
                    index.drop_collection(&active).await.unwrap();
                }
            }
            9 => {
                qdrant_up = !qdrant_up;
                if qdrant_up {
                    world.proxy.start().await;
                } else {
                    world.proxy.stop().await;
                }
            }
            10 => {
                let mut fake = world.embedder.0.lock().unwrap();
                fake.away = !fake.away;
            }
            11 if round % 3 == 0 => {
                if running {
                    world.stop_indexer("indexer").await;
                } else {
                    world.start_indexer("indexer").await;
                }
                running = !running;
            }
            _ if !known => {
                world.send(org, json!([session(&sid, Some(target))])).await;
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(rng.random_range(0..60))).await;
    }
    if !qdrant_up {
        world.proxy.start().await;
    }
    if !running {
        world.start_indexer("indexer").await;
    }
    world.embedder.0.lock().unwrap().away = false;
    world.assert_in_sync().await;
    assert!(
        !world.points().await.is_empty(),
        "seed {seed} tests nothing"
    );
    world.stop_indexer("indexer").await;
}

fn sid_nr(sid: &str) -> u128 {
    Uuid::parse_str(sid).unwrap().as_u128()
}

const S1: &str = "00000000-0000-4000-8000-000000000051";

/// A purge that waits must not remove points that are newer than it.
#[tokio::test]
async fn new_chunks_of_a_session_wait_for_its_purge() {
    let Some(world) = World::new("info").await else {
        return;
    };
    let first = json!([session(S1, None), turn(S1, 1, "one")]);
    world.send(ORG, first.clone()).await;
    let gone = json!([{"kind": "session_deleted", "session_id": S1}]);
    world.send(ORG, gone).await;
    world.send(ORG, first).await;

    let mut lease = world.records.lease().await.unwrap().unwrap();
    assert!(
        lease
            .due_chunks(32)
            .await
            .unwrap()
            .iter()
            .all(|c| c.org_id == ORG)
    );
    let purge = lease.due(32).await.unwrap();
    assert_eq!(purge.len(), 1);
    // The chunk of the deleted session may come: it is gone anyway.
    let keys: Vec<_> = lease.due_chunks(32).await.unwrap();
    let keys: Vec<_> = keys.iter().map(|c| (c.org_id, c.id)).collect();
    assert!(lease.chunks(&keys).await.unwrap().is_empty());
    lease.done(&purge).await.unwrap();
    let keys: Vec<_> = lease.due_chunks(32).await.unwrap();
    let keys: Vec<_> = keys.iter().map(|c| (c.org_id, c.id)).collect();
    assert_eq!(lease.chunks(&keys).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_change_during_the_work_is_not_lost() {
    let Some(world) = World::new("info").await else {
        return;
    };
    let mut again = turn(S1, 1, "two");
    again["updated_at"] = "2026-12-13T11:00:00Z".into();
    world
        .send(ORG, json!([session(S1, None), turn(S1, 1, "one")]))
        .await;
    let mut lease = world.records.lease().await.unwrap().unwrap();
    let seen = lease.due_chunks(32).await.unwrap();
    world.send(ORG, json!([again])).await;
    lease.done(&seen).await.unwrap();
    let left = lease.due_chunks(32).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, seen[0].id);
    // The same for one that failed.
    lease
        .postpone(&seen[0], Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(lease.due_chunks(32).await.unwrap(), left);
    lease
        .postpone(&left[0], Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(lease.due_chunks(32).await.unwrap(), []);
}

/// Records from before there was an index are embedded once, although their
/// changes are in the outbox too.
#[tokio::test]
async fn old_records_are_embedded_once() {
    let Some(mut world) = World::new("info").await else {
        return;
    };
    world.send(ORG, json!([session(S1, None)])).await;
    let turns = (0..40).map(|n| turn(S1, n, &format!("turn {n}")));
    world.send(ORG, turns.collect()).await;
    world.start_indexer("indexer").await;
    world.assert_in_sync().await;
    assert_eq!(world.points().await.len(), 40);
    assert_eq!(world.embedded(), 40);
}

/// The index of a deleted or older database must not be used.
#[tokio::test]
async fn an_index_of_another_store_is_replaced() {
    let Some(mut world) = World::new("info").await else {
        return;
    };
    world
        .send(ORG, json!([session(S1, None), turn(S1, 1, "old")]))
        .await;
    world.start_indexer("indexer").await;
    world.assert_in_sync().await;
    world.stop_indexer("indexer").await;

    let old = std::mem::replace(&mut world.database, common::empty_database().await.unwrap());
    world.records = Arc::new(common::postgres(&world.database).await);
    world.ingest = Arc::new(Ingest::new(world.records.clone()));
    world
        .send(ORG, json!([session(S1, None), turn(S1, 2, "new")]))
        .await;
    world.start_indexer("indexer").await;
    world.assert_in_sync().await;
    world.stop_indexer("indexer").await;

    // A restored copy, given a new id as docker-compose.yml says.
    let mut conn = PgConnection::connect(&old).await.unwrap();
    let new_id = "UPDATE store_meta SET instance_id = new_uuid_v7()";
    sqlx::query(new_id).execute(&mut conn).await.unwrap();
    world.database = old;
    world.records = Arc::new(common::postgres(&world.database).await);
    world.start_indexer("indexer").await;
    world.assert_in_sync().await;
}

/// The collection is there, but `create` stopped before the alias.
#[tokio::test]
async fn a_collection_nobody_finished_is_dropped() {
    let Some(mut world) = World::new("info").await else {
        return;
    };
    let index = common::qdrant(&world.qdrant, &world.prefix);
    let left = index.collection_name(7);
    index.create(&left).await.unwrap();
    index
        .upsert(Target::Collection(&left), Vec::new())
        .await
        .unwrap();
    world.start_indexer("indexer").await;
    world.assert_in_sync().await;
    assert_eq!(
        index.collections().await.unwrap(),
        [index.collection_name(8)]
    );
}

#[tokio::test]
async fn session_text_stays_out_of_the_index_the_outbox_and_the_log() {
    const MARKER: &str = "walrusmarker";
    let Some(mut world) = World::new("trace").await else {
        return;
    };
    world.start_indexer("indexer").await;
    until("the empty build", || world.idle()).await;
    let text = |n| format!("{MARKER} {n}");
    let refused = turn(S1, 3, &format!("{MARKER} refused"));
    world.embedder.0.lock().unwrap().refuses = Some("refused".into());
    world
        .send(
            ORG,
            json!([session(S1, None), turn(S1, 1, &text(1)), refused]),
        )
        .await;
    until("a refusal", || async {
        world.log.text().contains("chunk_refused")
    })
    .await;
    world.proxy.stop().await;
    world.send(ORG, json!([turn(S1, 2, &text(2))])).await;
    until("an outage", || async {
        world.log.text().contains("vector_index_unavailable")
    })
    .await;
    world.embedder.0.lock().unwrap().away = true;
    world.proxy.start().await;
    until("another", || async {
        world.log.text().contains("embedder_unavailable")
    })
    .await;
    let mut conn = PgConnection::connect(&world.database).await.unwrap();
    let rows = sqlx::query_scalar("SELECT coalesce(string_agg(o::text, ' '), '') FROM outbox o");
    let rows: String = rows.fetch_one(&mut conn).await.unwrap();
    assert!(
        rows.contains("chunk_upsert") && !rows.contains(MARKER),
        "{rows}"
    );
    *world.embedder.0.lock().unwrap() = FakeEmbedder::default();
    // Also compares every payload with exactly the twelve fields.
    world.assert_in_sync().await;
    assert_eq!(world.points().await.len(), 3);

    let status = world.indexers["indexer"].status.clone();
    let metrics = Metrics::new(world.ingest.clone(), 1, Arc::default()).with_index(status);
    let metrics = metrics.render().await.unwrap();
    assert!(
        metrics.contains("session_store_index_waiting 0\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("session_store_index_chunks_embedded_total 3\n"),
        "{metrics}"
    );
    assert!(metrics.contains("session_store_index_embed_duration_seconds_count"));
    assert!(!metrics.contains(MARKER));
    let log = world.log.text();
    assert!(log.contains("chunks_indexed"));
    assert!(!log.contains(MARKER));
}

/// Ingest must not care about the index at all.
#[tokio::test]
async fn ingest_works_while_everything_is_away() {
    let Some(mut world) = World::new("info").await else {
        return;
    };
    world.start_indexer("indexer").await;
    world.proxy.stop().await;
    world.embedder.0.lock().unwrap().away = true;
    let events = json!([session(S1, None), turn(S1, 1, "one")]);
    let events = events.as_array().unwrap().iter();
    let events = events.map(|e| Ok(Event::deserialize(e).unwrap())).collect();
    let started = Instant::now();
    let done = world.ingest.ingest(ORG, events, false).await.unwrap();
    assert!(done.results.iter().all(|r| r.outcome == Outcome::Applied));
    assert!(started.elapsed() < Duration::from_secs(1));
}
