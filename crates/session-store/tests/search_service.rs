//! `Search` over a record store, with data that came in through `Ingest` (spec
//! 02 CAP-2 and CAP-7). Runs on the store that `common` picks.

mod common;

use std::{collections::BTreeSet, sync::Arc};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use session_store::{
    auth::ProjectScope,
    domain::{CHUNK_CHAR_BUDGET, KeepAll, Payload, Retention, SessionStatus},
    services::{
        ingest::Ingest,
        query::{
            GetRequest, ListRequest, Lists, Page, Position, QueryError, QueryScope, RelatedRequest,
            SearchHit, SearchRequest, SessionQuery,
        },
        search::Search,
    },
};
use uuid::Uuid;

use self::common::Records;

const ORG_A: Uuid = Uuid::from_u128(0xA);
const ORG_B: Uuid = Uuid::from_u128(0xB);
/// Exists nowhere.
const X: Uuid = Uuid::from_u128(0xFFFF);

const fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn at(minute: i64) -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + TimeDelta::minutes(minute)
}

// --------------------------------------------------------------- events

fn session(n: u128, project: Option<Uuid>, minute: i64) -> Value {
    json!({
        "kind": "session_upserted", "session_id": id(n), "project_id": project,
        "name": format!("session {n}"), "executor": "CLAUDE_CODE",
        "created_at": at(minute), "updated_at": at(minute),
    })
}

fn turn(n: u128, session: u128, prompt: &str, summary: Option<&str>, minute: i64) -> Value {
    json!({
        "kind": "turn_upserted", "session_id": id(session), "turn_id": id(n),
        "content_hash": format!("{prompt}|{summary:?}"), "prompt": prompt, "summary": summary,
        "created_at": at(minute), "updated_at": at(minute),
    })
}

fn snapshot(n: u128, seq: u64, status: &str, minute: i64) -> Value {
    json!({
        "kind": "status_snapshot", "session_id": id(n), "stream_epoch": id(1), "seq": seq,
        "status": status, "active_subagent": null, "at": at(minute),
    })
}

// -------------------------------------------------------------- harness

/// Drops the listed sessions.
struct Drops(Vec<Uuid>);

impl Retention for Drops {
    fn keeps(&self, session: &Payload) -> bool {
        !self.0.contains(&session.session_id)
    }
}

struct Store {
    records: Arc<dyn Records>,
    ingest: Ingest,
    search: Search,
}

impl Store {
    async fn new() -> Self {
        Self::with_retention(KeepAll).await
    }

    async fn with_retention(retention: impl Retention + 'static) -> Self {
        let records = common::records().await;
        Self {
            ingest: Ingest::new(records.clone()),
            search: Search::new(records.clone(), Arc::new(retention)),
            records,
        }
    }

    /// The same data under another retention policy.
    fn dropping(&self, sessions: &[Uuid]) -> Search {
        Search::new(self.records.clone(), Arc::new(Drops(sessions.to_vec())))
    }

    async fn send_to(&self, org: Uuid, events: impl IntoIterator<Item = Value>) {
        let events = events.into_iter();
        let events = events.map(|e| Ok(serde_json::from_value(e).unwrap()));
        self.ingest
            .ingest(org, events.collect(), false)
            .await
            .unwrap();
    }

    async fn send(&self, events: impl IntoIterator<Item = Value>) {
        self.send_to(ORG_A, events).await;
    }

    async fn project(&self, org: Uuid, local: u128) -> Uuid {
        let event = json!({
            "kind": "project_upserted", "local_project_id": id(local),
            "name": format!("project {local}"), "updated_at": at(0),
        });
        let events = vec![Ok(serde_json::from_value(event).unwrap())];
        let done = self.ingest.ingest(org, events, false).await.unwrap();
        done.results[0].project_id.unwrap()
    }

    /// A session with one turn, whose id is the session's plus 1000.
    async fn add(&self, n: u128, project: Option<Uuid>, text: &str) {
        self.send([session(n, project, 0), turn(n + 1000, n, text, None, 0)])
            .await;
    }

    async fn find(&self, query: &str) -> Vec<SearchHit> {
        find(&self.search, &all(), query).await
    }
}

fn only(projects: &[Uuid]) -> ProjectScope {
    ProjectScope::Only(projects.iter().copied().collect::<BTreeSet<_>>())
}

fn scope(token: ProjectScope, projects: ProjectScope) -> QueryScope {
    QueryScope {
        org_id: ORG_A,
        projects,
        token_projects: token,
    }
}

fn all() -> QueryScope {
    scope(ProjectScope::All, ProjectScope::All)
}

/// A token that may see only `projects`.
fn limited(projects: &[Uuid]) -> QueryScope {
    scope(only(projects), only(projects))
}

fn page(limit: u8, cursor: Option<Position>) -> Page {
    Page { limit, cursor }
}

fn request(query: &str, status: Option<Vec<SessionStatus>>) -> SearchRequest {
    SearchRequest {
        query: query.into(),
        status,
        page: page(20, None),
        lists: Lists::ALL,
        semantic_depth: None,
        clarify_round: None,
    }
}

async fn find(search: &Search, scope: &QueryScope, query: &str) -> Vec<SearchHit> {
    let page = search.search(scope, request(query, None)).await.unwrap();
    page.hits
}

fn related(n: u128) -> RelatedRequest {
    RelatedRequest {
        session_id: id(n),
        status: None,
        limit: 20,
    }
}

fn get(n: u128) -> GetRequest {
    GetRequest {
        session_id: id(n),
        turns: page(20, None),
    }
}

fn list(limit: u8, cursor: Option<Position>) -> ListRequest {
    ListRequest {
        status: None,
        page: page(limit, cursor),
    }
}

fn ids(hits: &[SearchHit]) -> Vec<u128> {
    hits.iter()
        .map(|h| h.session.session_id.as_u128())
        .collect()
}

fn marked(hit: &SearchHit) -> Vec<&str> {
    let ranges = hit.match_offsets.iter();
    ranges.map(|r| &hit.best_chunk_text[r.clone()]).collect()
}

// --------------------------------------------------------------- search

#[tokio::test]
async fn vietnamese_is_found_with_and_without_diacritics() {
    let store = Store::new().await;
    store.add(1, None, "Form nhập địa chỉ").await;
    store.add(2, None, "Lỗi đăng nhập khi mở trang").await;
    store.add(3, None, "loi dang nhap tren dien thoai").await;
    store.add(4, None, "Đổi màu nút").await;

    let hits = store.find("lỗi đăng nhập").await;
    assert_eq!(ids(&hits), [2, 3, 1]);
    assert_eq!(hits[0].matched_keywords[..2], ["lỗi", "nhập"]);
    assert_eq!(marked(&hits[0]), ["Lỗi", "nhập"]);
    assert_eq!(hits[1].matched_keywords[..2], ["loi", "nhap"]);

    for same in ["loi dang nhap", "LỖI ĐĂNG NHẬP"] {
        assert_eq!(format!("{:?}", store.find(same).await), format!("{hits:?}"));
    }
}

#[tokio::test]
async fn english_is_found_in_another_word_form() {
    let store = Store::new().await;
    store.add(1, None, "Add search to the sidebar").await;
    store.add(2, None, "Rename the sidebar").await;
    let hits = store.find("searching").await;
    assert_eq!(ids(&hits), [1]);
    assert_eq!(hits[0].matched_keywords, ["search"]);
    assert_eq!(marked(&hits[0]), ["search"]);
}

#[tokio::test]
async fn a_query_without_usable_words_finds_nothing() {
    let store = Store::new().await;
    store.add(1, None, "the and of …").await;
    for query in ["the", "đang", "… !", ""] {
        let found = store.search.search(&all(), request(query, None)).await;
        let found = found.unwrap();
        assert!(found.hits.is_empty() && found.next.is_none(), "{query}");
    }
    assert!(store.find("walrus").await.is_empty());
}

#[tokio::test]
async fn rare_words_and_more_words_rank_higher() {
    let store = Store::new().await;
    for n in 1..=5 {
        store.add(n, None, "token").await;
    }
    store.add(6, None, "walrus").await;
    store.add(7, None, "walrus token").await;
    assert_eq!(ids(&store.find("token walrus").await)[..3], [7, 6, 1]);

    store.add(8, None, "token and token").await;
    assert_eq!(ids(&store.find("token").await)[..2], [8, 1]);
}

#[tokio::test]
async fn sharing_words_does_not_lift_a_weaker_direct_match() {
    let store = Store::new().await;
    store.add(99, None, "login login login").await;
    for n in 1..=30 {
        store.add(n, None, "login in the OAuth callback").await;
    }
    assert_eq!(ids(&store.find("login").await)[0], 99);
}

#[tokio::test]
async fn every_direct_match_is_above_every_linked_session() {
    let store = Store::new().await;
    // Linked sessions have the lowest ids; only five direct matches link to them.
    for n in 1..=30 {
        store.add(n, None, "Refresh the OAuth callback").await;
    }
    for n in 101..=105 {
        store
            .add(n, None, "login login in the OAuth callback")
            .await;
    }
    for n in 106..=190 {
        store.add(n, None, "login").await;
    }
    let (mut cursor, mut seen) = (None, Vec::new());
    loop {
        let mut req = request("login", None);
        req.page = page(20, cursor);
        let found = store.search.search(&all(), req).await.unwrap();
        seen.extend(ids(&found.hits));
        cursor = found.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, (101..=190).chain(1..=10).collect::<Vec<_>>());
}

#[tokio::test]
async fn links_are_limited() {
    let store = Store::new().await;
    store.add(500, None, "login test test").await;
    store.add(501, None, "test test walrus").await;
    // One shared word, however often it is repeated, is not a link.
    assert_eq!(ids(&store.find("login").await), [500]);

    store.add(502, None, "penguin in the OAuth callback").await;
    for n in 1..=199 {
        store.add(n, None, "the OAuth callback").await;
    }
    let linked = async || {
        let mut req = request("penguin", None);
        req.page = page(20, None);
        let first = store.search.search(&all(), req.clone()).await.unwrap();
        req.page.cursor = Some(Position::Offset(20));
        let rest = store.search.search(&all(), req).await.unwrap();
        [ids(&first.hits), ids(&rest.hits)].concat()
    };
    let expected: Vec<u128> = [502].into_iter().chain(1..=20).collect();
    assert_eq!(linked().await, expected, "at most 20 linked sessions");
    // Now 201 chunks have the words, which makes them too common.
    store.add(200, None, "the OAuth callback").await;
    assert_eq!(linked().await, [502]);
}

#[tokio::test]
async fn a_session_is_shown_by_its_best_chunk() {
    let store = Store::new().await;
    let long = format!(
        "{} the Penguin swims",
        "filler ".repeat(CHUNK_CHAR_BUDGET / 5)
    );
    store
        .send([
            session(1, None, 0),
            turn(10, 1, "walrus", None, 0),
            turn(11, 1, "Walrus and oauth, walrus", None, 0),
            turn(12, 1, "WALRUS Callback", None, 0),
            session(2, None, 0),
            turn(20, 2, &long, None, 0),
        ])
        .await;
    store.add(3, None, "callback").await;
    store.add(4, None, "callback").await;

    let hits = store.find("walrus oauth callback").await;
    assert_eq!(hits[0].session.session_id, id(1));
    assert_eq!(hits[0].best_chunk_text, "Walrus and oauth, walrus");
    assert_eq!(marked(&hits[0]), ["Walrus", "oauth", "walrus"]);
    let keywords: BTreeSet<_> = hits[0].matched_keywords.iter().collect();
    let expected = ["walrus", "oauth", "callback"].map(String::from);
    assert_eq!(keywords, expected.iter().collect());

    let hits = store.find("penguin").await;
    assert_eq!(ids(&hits), [2]);
    assert!(hits[0].best_chunk_text.len() < long.len());
    assert_eq!(marked(&hits[0]), ["Penguin"]);
    assert_eq!(hits[0].matched_keywords, ["penguin"]);
}

#[tokio::test]
async fn keywords_are_written_as_in_the_best_chunk() {
    let store = Store::new().await;
    store
        .send([
            session(1, None, 0),
            turn(10, 1, "loi", None, 0),
            turn(11, 1, "lỗi, lỗi", None, 0),
            turn(12, 1, "lôi", None, 0),
        ])
        .await;
    assert_eq!(store.find("lỗi").await[0].matched_keywords, ["lỗi"]);
}

#[tokio::test]
async fn shared_words_lead_to_sessions_without_a_query_word() {
    let store = Store::new().await;
    store
        .add(9, None, "login fails in the OAuth callback")
        .await;
    store.add(8, None, "login page colours").await;
    // Shares `oauth`, `callback` and the pair.
    store
        .add(1, None, "Refresh tokens for the OAuth Callback")
        .await;
    // One shared word is not a link.
    store.add(2, None, "callback hell").await;
    store.add(3, None, "walrus").await;

    let hits = store.find("login").await;
    assert_eq!(ids(&hits), [8, 9, 1], "direct matches come first");
    assert!(hits.windows(2).all(|w| w[0].score > w[1].score));
    let graph = &hits[2];
    // Rarest first.
    assert_eq!(
        graph.matched_keywords,
        ["oauth", "oauth callback", "callback"]
    );
    assert_eq!(
        graph.best_chunk_text,
        "Refresh tokens for the OAuth Callback"
    );
    assert!(marked(graph).contains(&"OAuth Callback"));
    assert_eq!(hits[1].matched_keywords, ["login"]);
    assert_eq!(marked(&hits[1]), ["login"]);
}

#[tokio::test]
async fn equal_scores_order_by_id_whatever_the_ingest_order() {
    let texts = |n: u128| match n % 3 {
        0 => "walrus oauth callback token",
        1 => "walrus oauth callback",
        _ => "oauth callback token",
    };
    let mut seen = Vec::new();
    for order in [
        (1..=30).collect::<Vec<u128>>(),
        (1..=30).rev().collect(),
        (1..=30).map(|n| n * 7 % 31).collect(),
    ] {
        let store = Store::new().await;
        for n in order {
            store.add(n, None, texts(n)).await;
        }
        for _ in 0..2 {
            let hits = store.find("walrus").await;
            let hits = hits.into_iter().map(|h| {
                let id = h.session.session_id;
                (id, h.score, h.matched_keywords, h.best_chunk_text)
            });
            seen.push(hits.collect::<Vec<_>>());
        }
    }
    assert_eq!(seen[0].len(), 20);
    assert!(seen.iter().all(|s| *s == seen[0]));

    let store = Store::new().await;
    for n in [3, 1, 2] {
        store.add(n, None, "walrus").await;
    }
    assert_eq!(ids(&store.find("walrus").await), [1, 2, 3]);
}

#[tokio::test]
async fn search_pages_stop_at_the_depth_cap() {
    let store = Store::new().await;
    for n in 1..=130 {
        store.add(n, None, "walrus").await;
    }
    let (mut cursor, mut seen) = (None, Vec::new());
    loop {
        let mut req = request("walrus", None);
        req.page = page(7, cursor);
        let found = store.search.search(&all(), req).await.unwrap();
        assert!(!found.hits.is_empty());
        seen.extend(ids(&found.hits));
        cursor = found.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, (1..=100).collect::<Vec<_>>());

    // Results may shrink between pages.
    let mut req = request("walrus", None);
    req.page.cursor = Some(Position::Offset(500));
    let found = store.search.search(&all(), req).await.unwrap();
    assert!(found.hits.is_empty() && found.next.is_none());
}

#[tokio::test]
async fn the_status_filter_follows_the_live_status() {
    use SessionStatus::*;
    let store = Store::new().await;
    // More than the cap are `todo`, and they rank first.
    for n in 1..=120 {
        store.add(n, None, "walrus walrus").await;
    }
    store.add(200, None, "a walrus in the zoo").await;
    let with = async |status| {
        let req = request("walrus", Some(status));
        ids(&store.search.search(&all(), req).await.unwrap().hits)
    };
    assert!(with(vec![Running]).await.is_empty());
    store.send([snapshot(200, 1, "running", 1)]).await;
    assert_eq!(with(vec![Running]).await, [200]);
    assert_eq!(with(vec![Idle, Running]).await, [200]);
    store.send([snapshot(200, 2, "done", 2)]).await;
    assert!(with(vec![Running]).await.is_empty());
    assert_eq!(with(vec![Done]).await, [200]);
}

#[tokio::test]
async fn a_session_with_another_status_still_leads_to_others() {
    let store = Store::new().await;
    store
        .add(1, None, "login fails in the OAuth callback")
        .await;
    store
        .add(2, None, "Refresh tokens for the OAuth callback")
        .await;
    store.send([snapshot(2, 1, "failed", 1)]).await;
    let req = request("login", Some(vec![SessionStatus::Failed]));
    let hits = store.search.search(&all(), req).await.unwrap().hits;
    assert_eq!(ids(&hits), [2]);
}

// ----------------------------------------------------------- visibility

/// Hidden sessions that match the query, link visible ones together, are
/// common enough to change weights, and write the words in their own way.
#[tokio::test]
async fn hidden_sessions_change_nothing() {
    let store = Store::new().await;
    let p1 = store.project(ORG_A, 1).await;
    let p2 = store.project(ORG_A, 2).await;
    for (n, text) in [
        (901, "Lỗi đăng nhập OAuth callback"),
        (902, "nhập dữ liệu nhập kho"),
        (903, "Refresh token cho OAuth callback"),
        (904, "walrus penguin secret"),
    ] {
        store.add(n, Some(p1), text).await;
    }
    let narrowed = scope(ProjectScope::All, only(&[p1]));
    let look = async |search: &Search, scope: &QueryScope| {
        let mut seen = String::new();
        for query in ["lỗi đăng nhập", "oauth", "penguin", "kho"] {
            seen += &format!("{:?}\n", find(search, scope, query).await);
        }
        for n in [901, 904] {
            let page = search.related(scope, related(n)).await.unwrap();
            seen += &format!("{page:?}\n");
        }
        let page = search.list(scope, list(20, None)).await.unwrap();
        seen + &format!("{page:?}")
    };
    let before = look(&store.search, &limited(&[p1])).await;

    let mut hidden = Vec::new();
    for n in 1..=400 {
        let text = match n % 3 {
            0 => "LÔI nhap OAUTH callbacks token nhập",
            1 => "oauth callback walrus penguin secret lỗi",
            _ => "penguin secret kho refresh",
        };
        store.add(n, Some(p2), text).await;
        hidden.push(id(n));
    }
    store
        .send_to(
            ORG_B,
            [
                session(5001, None, 0),
                turn(5002, 5001, "lỗi nhập oauth callback penguin", None, 0),
            ],
        )
        .await;

    assert_eq!(look(&store.search, &limited(&[p1])).await, before);
    assert_eq!(look(&store.search, &narrowed).await, before);
    let expired = store.dropping(&hidden);
    assert_eq!(look(&expired, &all()).await, before);
    assert_ne!(look(&store.search, &all()).await, before);

    let nothing = limited(&[]);
    assert!(find(&store.search, &nothing, "oauth").await.is_empty());
    let page = store.search.list(&nothing, list(20, None)).await.unwrap();
    assert!(page.sessions.is_empty());
}

#[tokio::test]
async fn deletes_and_moves_show_in_the_next_read() {
    let store = Store::new().await;
    let p1 = store.project(ORG_A, 1).await;
    let p2 = store.project(ORG_A, 2).await;
    store.add(1, Some(p1), "walrus").await;
    store.add(2, Some(p1), "walrus").await;
    let seen = async |project| {
        let scope = limited(&[project]);
        let found = ids(&find(&store.search, &scope, "walrus").await);
        let listed = store.search.list(&scope, list(20, None)).await.unwrap();
        let listed = listed.sessions.iter().map(|s| s.session_id.as_u128());
        assert_eq!(found, listed.collect::<Vec<_>>());
        for n in [1, 2] {
            let got = store.search.get(&scope, get(n)).await;
            assert_eq!(got.is_ok(), found.contains(&n));
        }
        found
    };
    assert_eq!(seen(p1).await, [1, 2]);
    store
        .send([json!({"kind": "session_moved", "session_id": id(1), "project_id": p2})])
        .await;
    assert_eq!((seen(p1).await, seen(p2).await), (vec![2], vec![1]));
    store
        .send([json!({"kind": "session_deleted", "session_id": id(1)})])
        .await;
    assert_eq!((seen(p1).await, seen(p2).await), (vec![2], vec![]));
    store
        .send([json!({"kind": "project_deleted", "project_id": p1})])
        .await;
    assert!(seen(p1).await.is_empty());
    assert!(store.find("walrus").await.is_empty());
}

#[tokio::test]
async fn every_unreadable_session_is_not_found() {
    let store = Store::with_retention(Drops(vec![id(3)])).await;
    let p1 = store.project(ORG_A, 1).await;
    let p2 = store.project(ORG_A, 2).await;
    store.add(1, Some(p1), "walrus").await;
    store.add(2, Some(p2), "walrus").await;
    store.add(3, Some(p1), "walrus").await;
    store.send_to(ORG_B, [session(4, None, 0)]).await;
    let scope = limited(&[p1]);
    assert!(store.search.get(&scope, get(1)).await.is_ok());
    for n in [2, 3, 4, X.as_u128()] {
        let got = store.search.get(&scope, get(n)).await.unwrap_err();
        assert!(matches!(got, QueryError::NotFound), "{n}: {got:?}");
        let got = store.search.related(&scope, related(n)).await.unwrap_err();
        assert!(matches!(got, QueryError::NotFound), "{n}: {got:?}");
    }
}

#[tokio::test]
async fn a_project_outside_the_org_is_forbidden() {
    let store = Store::new().await;
    let p1 = store.project(ORG_A, 1).await;
    let other = store.project(ORG_B, 1).await;
    store.add(1, Some(p1), "walrus").await;
    for project in [other, X] {
        let scope = scope(ProjectScope::All, only(&[project]));
        let search = &store.search;
        for got in [
            search.search(&scope, request("walrus", None)).await.err(),
            search.search(&scope, request("the", None)).await.err(),
            search.related(&scope, related(1)).await.err(),
            search.get(&scope, get(1)).await.err(),
            search.list(&scope, list(20, None)).await.err(),
        ] {
            assert!(matches!(got, Some(QueryError::ForbiddenScope)), "{got:?}");
        }
        // In a token's own list, it matches nothing.
        assert!(
            find(search, &limited(&[project]), "walrus")
                .await
                .is_empty()
        );
    }
}

// -------------------------------------------------------------- related

#[tokio::test]
async fn related_finds_sessions_that_share_words() {
    let store = Store::new().await;
    let p1 = store.project(ORG_A, 1).await;
    let p2 = store.project(ORG_A, 2).await;
    store
        .add(1, Some(p1), "login fails in the OAuth callback")
        .await;
    store
        .add(2, Some(p2), "Refresh tokens for the OAuth callback")
        .await;
    store.add(3, Some(p1), "OAuth callback login").await;
    store.add(4, Some(p2), "callback hell").await;

    let found = store.search.related(&all(), related(1)).await.unwrap();
    assert_eq!(found.source_session_id, id(1));
    assert_eq!(ids(&found.hits), [3, 2]);

    // The source is outside `project_id`, and only one result is in it.
    let in_p2 = scope(ProjectScope::All, only(&[p2]));
    let found = store.search.related(&in_p2, related(1)).await.unwrap();
    assert_eq!(ids(&found.hits), [2]);
    assert!(marked(&found.hits[0]).contains(&"OAuth callback"));

    store.send([snapshot(2, 1, "idle", 1)]).await;
    let mut req = related(1);
    req.status = Some(vec![SessionStatus::Idle]);
    let found = store.search.related(&all(), req).await.unwrap();
    assert_eq!(ids(&found.hits), [2]);

    let mut req = related(1);
    req.limit = 1;
    let found = store.search.related(&all(), req).await.unwrap();
    assert_eq!(ids(&found.hits), [3]);

    // Only the newest turns of a long session count.
    store.send([session(6, None, 0)]).await;
    for n in 0..6 {
        let text = ["walrus penguin", "a", "b", "c", "d", "kernel module"][n];
        let turn = turn(60 + n as u128, 6, text, None, n as i64);
        store.send([turn]).await;
    }
    store.add(7, None, "walrus penguin").await;
    store.add(8, None, "kernel module").await;
    let found = store.search.related(&all(), related(6)).await.unwrap();
    assert_eq!(ids(&found.hits), [8]);

    store.send([session(5, None, 0)]).await;
    let found = store.search.related(&all(), related(5)).await.unwrap();
    assert!(found.hits.is_empty(), "a session without turns");
}

// -------------------------------------------------------- get and list

#[tokio::test]
async fn get_returns_live_fields_turns_and_transitions() {
    let store = Store::new().await;
    let p1 = store.project(ORG_A, 1).await;
    let mut created = session(1, Some(p1), 0);
    created["updated_at"] = json!(at(9));
    store.send([created]).await;
    store
        .send([
            turn(13, 1, "first", Some("did the first"), 1),
            turn(12, 1, "tied b", Some("did b"), 2),
            turn(11, 1, "tied a", None, 2),
            turn(10, 1, "newest", None, 3),
        ])
        .await;
    let steps = ["pending", "running", "idle"];
    for seq in 1..=12 {
        let status = steps[(seq as usize - 1) % 3];
        store.send([snapshot(1, seq, status, seq as i64)]).await;
    }

    let mut req = get(1);
    req.turns.limit = 2;
    let got = store.search.get(&all(), req.clone()).await.unwrap();
    assert_eq!(got.project_name, "project 1");
    assert_eq!((got.created_at, got.updated_at), (at(0), at(9)));
    assert_eq!(got.session.name.as_deref(), Some("session 1"));
    assert_eq!(got.session.status, SessionStatus::Idle);
    assert_eq!(got.session.status_since, at(12));
    assert_eq!(got.session.last_summary.as_deref(), Some("did b"));
    let times: Vec<_> = got.transitions.iter().map(|t| t.at).collect();
    assert_eq!(times, (3..=12).rev().map(at).collect::<Vec<_>>());
    let turns = |got: &session_store::services::query::SessionDetail| {
        let turns = got.turns.iter();
        turns.map(|t| t.turn_id.as_u128()).collect::<Vec<_>>()
    };
    assert_eq!(turns(&got), [10, 11]);

    // A newer turn does not shift the next page.
    store.send([turn(14, 1, "later", None, 4)]).await;
    req.turns.cursor = got.turns_next;
    assert!(req.turns.cursor.is_some());
    let got = store.search.get(&all(), req).await.unwrap();
    assert_eq!(turns(&got), [12, 13]);
    assert_eq!(got.turns_next, None);
    assert_eq!(got.turns[0].prompt.as_deref(), Some("tied b"));
    assert_eq!(got.turns[1].summary.as_deref(), Some("did the first"));

    let mut running = snapshot(1, 13, "running", 13);
    running["active_subagent"] = json!("explorer");
    store.send([running]).await;
    let got = store.search.get(&all(), get(1)).await.unwrap();
    assert_eq!(got.session.active_subagent.as_deref(), Some("explorer"));
}

#[tokio::test]
async fn list_pages_survive_new_sessions() {
    let store = Store::new().await;
    // Three sessions per minute, so that pages end inside ties.
    for n in 1..=20_u128 {
        store.send([session(n, None, n as i64 / 3)]).await;
    }
    let mut expected: Vec<u128> = (1..=20).collect();
    expected.sort_by_key(|n| (std::cmp::Reverse(n / 3), *n));

    let (mut cursor, mut seen, mut new) = (None, Vec::new(), 100);
    loop {
        let found = store.search.list(&all(), list(4, cursor)).await.unwrap();
        seen.extend(found.sessions.iter().map(|s| s.session_id.as_u128()));
        cursor = found.next;
        if cursor.is_none() {
            break;
        }
        store.send([session(new, None, new as i64)]).await;
        new += 1;
    }
    assert_eq!(seen, expected);

    store.send([snapshot(5, 1, "failed", 500)]).await;
    let found = store.search.list(&all(), list(1, None)).await.unwrap();
    assert_eq!(found.sessions[0].session_id, id(5));
    let mut req = list(20, None);
    req.status = Some(vec![SessionStatus::Failed]);
    let found = store.search.list(&all(), req).await.unwrap();
    assert_eq!((found.sessions.len(), found.next), (1, None));
}

#[tokio::test]
async fn a_cursor_of_another_call_is_invalid() {
    let store = Store::new().await;
    store.add(1, None, "walrus").await;
    let keyset = Some(Position::Keyset { at: at(0), id: X });
    let offset = Some(Position::Offset(1));
    let mut search = request("walrus", None);
    search.page.cursor = keyset;
    let mut detail = get(1);
    detail.turns.cursor = offset.clone();
    for got in [
        store.search.search(&all(), search).await.err(),
        store.search.get(&all(), detail).await.err(),
        store.search.list(&all(), list(1, offset)).await.err(),
    ] {
        let Some(QueryError::InvalidArgument { field, .. }) = got else {
            panic!("{got:?}");
        };
        assert!(field.contains("cursor"));
    }
}
