//! `QdrantIndex` and `IndexHealth` against a real Qdrant. Does nothing without
//! `SESSION_STORE_TEST_QDRANT_URL`.

mod common;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Write,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{TimeZone, Utc};
use qdrant_client::{
    Qdrant,
    qdrant::{
        PointId, ScrollPointsBuilder, point_id::PointIdOptions, value::Kind, vector_output::Vector,
        vectors_output::VectorsOptions,
    },
};
use session_store::{
    adapters::qdrant::QdrantIndex,
    auth::ProjectScope,
    domain::{EmbedderType, Payload, SessionStatus},
    ports::{Point, Target, VectorIndex, VectorIndexError, VectorQuery},
    services::index_health::IndexHealth,
};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const ORG_A: Uuid = Uuid::from_u128(0xA);
const ORG_B: Uuid = Uuid::from_u128(0xB);
const S1: Uuid = Uuid::from_u128(0x51);
const S2: Uuid = Uuid::from_u128(0x52);
const P1: Uuid = Uuid::from_u128(0x61);
const P2: Uuid = Uuid::from_u128(0x62);
const MARKER: &str = "walrusmarker";

/// An index with an active, empty collection.
struct Index {
    index: QdrantIndex,
    url: Url,
    prefix: String,
}

impl Index {
    async fn new() -> Option<Self> {
        let this = Self::empty().await?;
        let name = this.index.collection_name(1);
        this.index.create(&name).await.unwrap();
        this.index.activate(&name).await.unwrap();
        Some(this)
    }

    async fn empty() -> Option<Self> {
        let url = common::qdrant_url().await?;
        let prefix = format!("test_{}_", Uuid::new_v4().simple());
        Some(Self {
            index: common::qdrant(&url, &prefix),
            url,
            prefix,
        })
    }

    async fn add(&self, points: &[Point]) {
        let added = self.index.upsert(Target::Active, points.to_vec());
        added.await.unwrap();
    }

    /// What Qdrant itself holds, by point id: payload as JSON, and vector.
    async fn stored(&self) -> BTreeMap<Uuid, (BTreeMap<String, Option<String>>, Vec<f32>)> {
        let client = Qdrant::from_url(self.url.as_str())
            .skip_compatibility_check()
            .build()
            .unwrap();
        let all = ScrollPointsBuilder::new(format!("{}chunks", self.prefix))
            .limit(1000)
            .with_payload(true)
            .with_vectors(true);
        let points = client.scroll(all).await.unwrap().result;
        let points = points.into_iter().map(|p| {
            let payload = p.payload.into_iter();
            let payload = payload.map(|(name, value)| {
                let value = match value.kind.unwrap() {
                    Kind::NullValue(_) => None,
                    Kind::StringValue(s) => Some(s),
                    Kind::IntegerValue(n) => Some(n.to_string()),
                    other => panic!("{other:?}"),
                };
                (name, value)
            });
            let vector = match p.vectors.unwrap().vectors_options.unwrap() {
                VectorsOptions::Vector(v) => match v.into_vector() {
                    Vector::Dense(v) => v.data,
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            };
            (uuid(p.id.unwrap()), (payload.collect(), vector))
        });
        points.collect()
    }

    async fn ids(&self) -> BTreeSet<Uuid> {
        self.stored().await.into_keys().collect()
    }

    async fn search(&self, org: Uuid, query: VectorQuery<'_>) -> Vec<Uuid> {
        let hits = self.index.search(org, query).await.unwrap();
        hits.into_iter().map(|h| h.chunk_id).collect()
    }
}

fn uuid(id: PointId) -> Uuid {
    match id.point_id_options.unwrap() {
        PointIdOptions::Uuid(id) => id.parse().unwrap(),
        PointIdOptions::Num(n) => panic!("{n}"),
    }
}

fn payload(org: Uuid, session: Uuid, project: Uuid) -> Payload {
    let at = Utc.with_ymd_and_hms(2026, 12, 13, 10, 0, 0).unwrap();
    let executor = "CLAUDE_CODE";
    let subagent = Some("explorer".into());
    let status = SessionStatus::Running;
    Payload::chunk(org, session, project, status, executor, subagent, at)
}

/// Points towards `axis`, and a little away from all others.
fn vector(axis: usize) -> Vec<f32> {
    let mut vector = vec![0.01; 1024];
    vector[axis] = 1.0;
    vector
}

/// `found` is the one point `sent`. Collections compare by cosine, for which
/// Qdrant keeps each vector scaled to length 1: only the direction comes back.
fn assert_only(found: &[(Uuid, Vec<f32>)], sent: &Point) {
    let [(id, vector)] = found else {
        panic!("not one point: {found:?}");
    };
    assert_eq!(*id, sent.id);
    assert_eq!(vector.len(), sent.vector.len());
    let length = sent.vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    for (found, sent) in vector.iter().zip(&sent.vector) {
        let want = sent / length;
        assert!((found - want).abs() < 1e-5, "{found} is not {want}");
    }
}

fn point(axis: usize, payload: Payload) -> Point {
    Point {
        id: Uuid::now_v7(),
        vector: vector(axis),
        payload,
    }
}

fn query(axis: usize) -> VectorQuery<'static> {
    VectorQuery {
        collection: Target::Active,
        projects: &ProjectScope::All,
        statuses: None,
        vector: vector(axis),
        limit: 10,
        min_score: None,
    }
}

#[tokio::test]
async fn a_point_has_exactly_the_indexed_fields() {
    let Some(t) = Index::new().await else { return };
    let point = point(0, payload(ORG_A, S1, P1));
    t.add(std::slice::from_ref(&point)).await;
    let stored = t.stored().await;
    let (fields, _) = &stored[&point.id];
    let want = [
        ("org_id", Some(ORG_A.to_string())),
        ("kind", Some("chunk".into())),
        ("session_id", Some(S1.to_string())),
        ("project_id", Some(P1.to_string())),
        ("status", Some("running".into())),
        ("executor", Some("CLAUDE_CODE".into())),
        ("active_subagent", Some("explorer".into())),
        ("status_since", Some("2026-12-13T10:00:00Z".into())),
        ("card_template_version", None),
        ("model_id", Some("qwen3-embedding-0.6b".into())),
        ("dim", Some("1024".into())),
        ("normalizer_version", Some("1".into())),
    ];
    let want: BTreeMap<String, Option<String>> =
        want.into_iter().map(|(k, v)| (k.into(), v)).collect();
    assert_eq!(fields, &want);

    let client = Qdrant::from_url(t.url.as_str())
        .skip_compatibility_check()
        .build()
        .unwrap();
    let name = t.index.collection_name(1);
    assert!(name.ends_with("chunk__qwen3-embedding-0-6b__d1024__v1"));
    let info = client.collection_info(name).await.unwrap().result.unwrap();
    let schema: HashMap<_, _> = info.payload_schema;
    let indexed: BTreeSet<_> = schema.keys().cloned().collect();
    assert_eq!(indexed, want.into_keys().collect());
    let params = format!("{:?}", schema["org_id"].params);
    assert!(params.contains("is_tenant: Some(true)"), "{params}");
}

#[tokio::test]
async fn search_keeps_to_org_projects_and_status() {
    let Some(t) = Index::new().await else { return };
    let near = point(0, payload(ORG_A, S1, P1));
    let far = point(1, payload(ORG_A, S1, P1));
    let mut idle = payload(ORG_A, S2, P2);
    idle.status = SessionStatus::Idle;
    let other_project = point(0, idle);
    let other_org = point(0, payload(ORG_B, S1, P1));
    let all = [&near, &far, &other_project, &other_org].map(Clone::clone);
    t.add(&all).await;

    assert_eq!(t.search(ORG_A, query(0)).await.len(), 3);
    assert_eq!(t.search(ORG_B, query(0)).await, [other_org.id]);
    let only = |ids: &[Uuid]| ProjectScope::Only(ids.iter().copied().collect());
    let (p1, none) = (only(&[P1]), only(&[]));
    let in_projects = |projects| VectorQuery {
        projects,
        ..query(0)
    };
    assert_eq!(t.search(ORG_A, in_projects(&p1)).await, [near.id, far.id]);
    assert!(t.search(ORG_A, in_projects(&none)).await.is_empty());
    let with_status = |statuses| VectorQuery {
        statuses: Some(statuses),
        ..query(0)
    };
    let found = t.search(ORG_A, with_status(&[SessionStatus::Idle])).await;
    assert_eq!(found, [other_project.id]);
    assert!(t.search(ORG_A, with_status(&[])).await.is_empty());

    let best = VectorQuery {
        min_score: Some(0.9),
        projects: &p1,
        ..query(0)
    };
    let hits = t.index.search(ORG_A, best).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert!((hits[0].score - 1.0).abs() < 1e-3, "{hits:?}");
    let first = VectorQuery {
        limit: 1,
        projects: &p1,
        ..query(1)
    };
    assert_eq!(t.search(ORG_A, first).await, [far.id]);
}

#[tokio::test]
async fn deletes_keep_to_the_org() {
    let Some(t) = Index::new().await else { return };
    let a = [S1, S1, S2].map(|s| point(0, payload(ORG_A, s, if s == S1 { P1 } else { P2 })));
    let b = [S1, S2].map(|s| point(0, payload(ORG_B, s, P2)));
    t.add(&a).await;
    t.add(&b).await;
    let ids = |points: &[&Point]| points.iter().map(|p| p.id).collect::<BTreeSet<_>>();

    // The ids of another org are left alone.
    let mixed = [a[0].id, b[0].id];
    assert_eq!(t.index.delete_points(ORG_A, &mixed).await, Ok(1));
    assert_eq!(t.ids().await, ids(&[&a[1], &a[2], &b[0], &b[1]]));
    assert_eq!(t.index.delete_points(ORG_A, &[]).await, Ok(0));
    assert_eq!(t.index.delete_session(ORG_A, S1).await, Ok(1));
    assert_eq!(t.ids().await, ids(&[&a[2], &b[0], &b[1]]));
    assert_eq!(t.index.delete_session(ORG_A, S2).await, Ok(1));
    assert_eq!(t.ids().await, ids(&[&b[0], &b[1]]));
    // Again, with nothing left.
    assert_eq!(t.index.delete_session(ORG_A, S2).await, Ok(0));
}

#[tokio::test]
async fn vectors_are_read_back_for_their_org_only() {
    let Some(t) = Index::new().await else { return };
    let ours = point(0, payload(ORG_A, S1, P1));
    let theirs = point(1, payload(ORG_B, S1, P1));
    t.add(&[ours.clone(), theirs.clone()]).await;
    let asked = [ours.id, theirs.id, Uuid::now_v7()];
    let found = t
        .index
        .vectors(Target::Active, ORG_A, &asked)
        .await
        .unwrap();
    assert_only(&found, &ours);
    assert_eq!(
        t.index.vectors(Target::Active, ORG_A, &[]).await,
        Ok(Vec::new())
    );
}

#[tokio::test]
async fn a_pinned_collection_is_read_whatever_the_alias_says() {
    let Some(t) = Index::new().await else { return };
    let v1 = t.index.collection_name(1);
    let ours = point(0, payload(ORG_A, S1, P1));
    let theirs = point(0, payload(ORG_B, S1, P1));
    t.add(&[ours.clone(), theirs.clone()]).await;
    // The alias moves on to an empty v2; v1 stays readable by name.
    let v2 = t.index.collection_name(2);
    t.index.create(&v2).await.unwrap();
    t.index.activate(&v2).await.unwrap();
    assert!(t.search(ORG_A, query(0)).await.is_empty());
    let pinned = VectorQuery {
        collection: Target::Collection(&v1),
        ..query(0)
    };
    assert_eq!(t.search(ORG_A, pinned.clone()).await, [ours.id]);
    assert_eq!(t.search(ORG_B, pinned).await, [theirs.id]);
    let asked = [ours.id, theirs.id];
    let found = t.index.vectors(Target::Collection(&v1), ORG_A, &asked);
    assert_only(&found.await.unwrap(), &ours);
    let gone = VectorQuery {
        collection: Target::Collection("no_such_collection"),
        ..query(0)
    };
    assert_eq!(
        t.index.search(ORG_A, gone).await,
        Err(VectorIndexError::NotFound)
    );
}

#[tokio::test]
async fn a_build_can_go_on_with_what_is_there() {
    let Some(t) = Index::new().await else { return };
    let name = t.index.collection_name(1);
    let points = [0, 1].map(|axis| point(axis, payload(ORG_A, S1, P1)));
    t.add(&points).await;
    t.index.create(&name).await.unwrap();
    assert_eq!(t.index.count(&name).await, Ok(2));
    let asked = [points[0].id, Uuid::now_v7()];
    let there = t.index.existing(&name, &asked).await.unwrap();
    assert_eq!(Vec::from_iter(there), [points[0].id]);
    assert_eq!(t.index.existing(&name, &[]).await, Ok(Default::default()));
    let absent = t.index.count("no_such_collection").await;
    assert_eq!(absent, Err(VectorIndexError::NotFound));
}

#[tokio::test]
async fn a_session_change_reaches_its_points_but_not_their_vectors() {
    let Some(t) = Index::new().await else { return };
    let of_session = [0, 1].map(|axis| point(axis, payload(ORG_A, S1, P1)));
    let others = [
        point(2, payload(ORG_A, S2, P1)),
        point(3, payload(ORG_B, S1, P1)),
    ];
    t.add(&of_session).await;
    t.add(&others).await;
    let before = t.stored().await;

    let mut changed = payload(ORG_A, S1, P2);
    changed.status = SessionStatus::Done;
    changed.active_subagent = None;
    changed.executor = "CODEX".into();
    changed.status_since = Utc.timestamp_millis_opt(1_797_163_983_250).unwrap();
    t.index.set_session(&changed).await.unwrap();

    let after = t.stored().await;
    for other in &others {
        assert_eq!(before[&other.id], after[&other.id]);
    }
    for point in &of_session {
        let ((old, old_vector), (new, vector)) = (&before[&point.id], &after[&point.id]);
        assert_eq!(vector, old_vector);
        let mut want = old.clone();
        for (name, value) in [
            ("project_id", Some(P2.to_string())),
            ("status", Some("done".into())),
            ("executor", Some("CODEX".into())),
            ("active_subagent", None),
            ("status_since", Some("2026-12-13T12:13:03.250Z".into())),
        ] {
            want.insert(name.into(), value);
        }
        assert_eq!(new, &want);
    }
    // The new project is what filters see.
    let p2 = ProjectScope::Only([P2].into());
    let in_p2 = VectorQuery {
        projects: &p2,
        ..query(0)
    };
    assert_eq!(t.search(ORG_A, in_p2).await.len(), 2);
}

#[tokio::test]
async fn upserts_replace_points_with_the_same_id() {
    let Some(t) = Index::new().await else { return };
    let mut point = point(0, payload(ORG_A, S1, P1));
    t.add(std::slice::from_ref(&point)).await;
    point.vector = vector(5);
    t.add(std::slice::from_ref(&point)).await;
    assert_eq!(t.ids().await, [point.id].into());
    let hits = t.index.search(ORG_A, query(5)).await.unwrap();
    assert!(hits[0].score > 0.99);
    t.add(&[]).await;
}

#[tokio::test]
async fn a_new_collection_takes_over_in_one_step() {
    let Some(t) = Index::empty().await else {
        return;
    };
    let index = &t.index;
    assert_eq!(index.active().await.unwrap(), None);
    assert_eq!(index.collections().await.unwrap(), [""; 0]);
    let [v1, v2] = [1, 2].map(|v| index.collection_name(v));
    for name in [&v1, &v2] {
        index.create(name).await.unwrap();
    }
    assert_eq!(index.collections().await.unwrap(), [v1.clone(), v2.clone()]);
    index.activate(&v1).await.unwrap();
    assert_eq!(index.active().await.unwrap().as_ref(), Some(&v1));

    let new = point(0, payload(ORG_A, S1, P1));
    let added = index.upsert(Target::Collection(&v2), vec![new.clone()]);
    added.await.unwrap();
    assert!(t.search(ORG_A, query(0)).await.is_empty());
    index.activate(&v2).await.unwrap();
    assert_eq!(index.active().await.unwrap().as_ref(), Some(&v2));
    assert_eq!(t.search(ORG_A, query(0)).await, [new.id]);

    index.drop_collection(&v1).await.unwrap();
    index.drop_collection(&v1).await.unwrap();
    assert_eq!(index.collections().await.unwrap(), [v2.as_str()]);

    // As an operator might do by hand.
    index.drop_collection(&v2).await.unwrap();
    assert_eq!(index.active().await.unwrap(), None);
    let gone = Some(VectorIndexError::NotFound);
    assert_eq!(index.search(ORG_A, query(0)).await.err(), gone);
    assert_eq!(index.delete_session(ORG_A, S1).await.err(), gone);
    let session = payload(ORG_A, S1, P1);
    assert_eq!(index.set_session(&session).await.err(), gone);
    let added = index.upsert(Target::Active, vec![new]).await;
    assert_eq!(added.err(), gone);
}

/// The insert loop that the indexer will have: it stops while Qdrant is away,
/// and then goes on with the insert that failed.
#[tokio::test]
async fn inserts_stop_while_qdrant_is_away_and_then_go_on() {
    let Some(t) = Index::new().await else { return };
    let target = format!("{}:{}", t.url.host_str().unwrap(), t.url.port().unwrap());
    let mut proxy = common::Proxy::new(target).await;
    let proxied = Url::parse(&format!("http://{}", proxy.addr)).unwrap();
    let index: Arc<dyn VectorIndex> = Arc::new(common::qdrant(&proxied, &t.prefix));
    let shutdown = CancellationToken::new();
    let interval = Duration::from_millis(500);
    let health = IndexHealth::watch(index.clone(), None, interval, shutdown.clone()).await;
    assert!(health.is_up());

    let points: Vec<Point> = (0..200).map(|n| point(n, payload(ORG_A, S1, P1))).collect();
    let want: BTreeSet<Uuid> = points.iter().map(|p| p.id).collect();
    let failures = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(Mutex::new(0));
    let inserts = tokio::spawn({
        let (index, health) = (index.clone(), health.clone());
        let (failures, done) = (failures.clone(), done.clone());
        async move {
            for point in points {
                loop {
                    health.wait_until_up().await;
                    let insert = index.upsert(Target::Active, vec![point.clone()]);
                    match insert.await {
                        Ok(()) => break,
                        Err(err) => {
                            failures.lock().unwrap().push(err);
                            health.report_down().await;
                        }
                    }
                }
                *done.lock().unwrap() += 1;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    });
    let done = || *done.lock().unwrap();
    while done() < 20 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    proxy.stop().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!health.is_up());
    let (stopped_at, errors) = (done(), failures.lock().unwrap().clone());
    assert!(stopped_at < 200);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(done(), stopped_at);
    // It waits, and does not try again and again.
    assert_eq!(*failures.lock().unwrap(), errors);
    assert!(errors.len() <= 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|e| matches!(e, VectorIndexError::Unavailable(_))),
        "{errors:?}"
    );

    proxy.start().await;
    let back = tokio::time::timeout(Duration::from_secs(3), health.wait_until_up());
    back.await.expect("did not notice that Qdrant is back");
    let finished = tokio::time::timeout(Duration::from_secs(20), inserts);
    finished.await.expect("inserts did not go on").unwrap();
    assert_eq!(t.ids().await, want);
    shutdown.cancel();
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Qdrant quotes the name of a collection that does not exist, and the client
/// puts that into its errors.
#[tokio::test]
async fn what_qdrant_says_is_neither_logged_nor_returned() {
    let Some(t) = Index::new().await else { return };
    let logs = Logs::default();
    let writer = logs.clone();
    let filter = tracing_subscriber::EnvFilter::new("trace");
    // Global: the client logs from other tasks.
    tracing::subscriber::set_global_default(session_store::log_subscriber(
        move || writer.clone(),
        filter,
    ))
    .unwrap();
    tracing::trace!("the log works");

    let client = Qdrant::from_url(t.url.as_str())
        .skip_compatibility_check()
        .build()
        .unwrap();
    let said = client.collection_info(MARKER).await.unwrap_err();
    assert!(said.to_string().contains(MARKER));

    let index = QdrantIndex::with_prefix(&t.url, EmbedderType::default().spec(), &t.prefix);
    let index = index.unwrap();
    let one = || vec![point(0, payload(ORG_A, S1, P1))];
    index.upsert(Target::Active, one()).await.unwrap();
    let err = index.upsert(Target::Collection(MARKER), one()).await;
    let err = err.unwrap_err();
    assert!(!format!("{err} {err:?}").contains(MARKER));
    // A vector of the wrong size.
    let mut short = one();
    short[0].vector.truncate(3);
    let err = index.upsert(Target::Active, short).await.unwrap_err();
    assert_eq!(err, VectorIndexError::Other("InvalidArgument".into()));

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("the log works"), "{logs}");
    assert!(!logs.contains(MARKER), "{logs}");
    assert!(!logs.contains(&S1.to_string()), "{logs}");
}
