use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, Uri},
    response::IntoResponse,
};
use base64::Engine;
use serde_json::{Value, json};
use services::services::session_store::{PendingHandoffs, SessionStoreAuth, SessionStoreConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;
use url::Url;
use uuid::Uuid;

use super::router;

fn org() -> Uuid {
    Uuid::parse_str("0193a7a4-0000-7000-8000-0000000000bb").unwrap()
}

fn jwt(exp: i64) -> String {
    let enc = |v: Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string().as_bytes())
    };
    format!(
        "{}.{}.c2ln",
        enc(json!({"alg": "HS256", "typ": "JWT"})),
        enc(json!({"sub": Uuid::nil(), "exp": exp}))
    )
}

fn tokens() -> Value {
    let exp = chrono::Utc::now().timestamp() + 3600;
    json!({
        "access_token": jwt(exp),
        "refresh_token": format!("r-{}", Uuid::new_v4()),
    })
}

/// Sign-in, refresh, `/v1/me` (a member of `member_of`) and logout always
/// work; org reads answer with both store headers.
async fn fake_store_for(paths: Arc<Mutex<Vec<String>>>, member_of: Uuid) -> String {
    let app = Router::new().fallback(move |uri: Uri| {
        let paths = paths.clone();
        async move {
            paths.lock().unwrap().push(uri.path().to_string());
            match uri.path() {
                "/v1/tokens/refresh" => axum::Json(tokens()).into_response(),
                "/v1/oauth/web/init" => axum::Json(json!({
                    "handoff_id": Uuid::new_v4(),
                    "authorize_url": "http://store/v1/oauth/github/start",
                    "expires_at": chrono::Utc::now() + chrono::Duration::seconds(600),
                }))
                .into_response(),
                "/v1/oauth/web/redeem" => {
                    let mut body = tokens();
                    body["user_id"] = json!(Uuid::nil());
                    body["email"] = json!("user@example.com");
                    axum::Json(body).into_response()
                }
                "/v1/me" => axum::Json(json!({
                    "user": {"id": Uuid::nil(), "email": "user@example.com", "username": "u"},
                    "memberships": [{"org_id": member_of, "org_name": "o", "role": "member"}],
                }))
                .into_response(),
                "/v1/oauth/logout" => StatusCode::NO_CONTENT.into_response(),
                _ => (
                    StatusCode::OK,
                    [
                        ("x-store-instance", "inst-1"),
                        ("x-store-revision", "7"),
                        ("set-cookie", "a=b"),
                    ],
                    axum::Json(json!({"sessions": []})),
                )
                    .into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn fake_store(paths: Arc<Mutex<Vec<String>>>) -> String {
    fake_store_for(paths, org()).await
}

async fn auth(url: &str, dir: &tempfile::TempDir, signed_in: bool) -> Arc<SessionStoreAuth> {
    let path = dir.path().join("session_store_credentials.json");
    if signed_in {
        std::fs::write(&path, r#"{"refresh_token":"r-0"}"#).unwrap();
    }
    let config = SessionStoreConfig {
        url: Url::parse(url).unwrap(),
        token: "sst_local".into(),
        org_id: org(),
    };
    Arc::new(
        SessionStoreAuth::new(&config, path, Arc::new(PendingHandoffs::new()))
            .await
            .unwrap(),
    )
}

async fn call(app: Router, method: &str, uri: &str, body: Body) -> axum::response::Response {
    app.oneshot(
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer browser-token")
            .header("cookie", "session=browser")
            .header("content-type", "application/json")
            .body(body)
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn code(res: axum::response::Response) -> String {
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    value["error"]["code"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn every_route_answers_503_when_not_configured() {
    let app: Router = router(None);
    for (method, uri) in [
        ("POST", "/session-store/auth/init"),
        (
            "GET",
            "/session-store/auth/complete?handoff_id=x&app_code=y",
        ),
        ("GET", "/session-store/auth/status"),
        ("POST", "/session-store/auth/logout"),
        ("POST", "/session-store/v1/orgs/x/sessions/search"),
        ("GET", "/session-store/v1/me"),
        ("GET", "/session-store/status"),
    ] {
        let body = Body::from("not json");
        let res = call(app.clone(), method, uri, body).await;
        assert_eq!(
            res.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {uri}"
        );
        assert_eq!(code(res).await, "session_store_not_configured");
    }
}

#[tokio::test]
async fn the_proxy_forwards_store_headers_and_sets_no_store() {
    let paths = Arc::new(Mutex::new(Vec::new()));
    let url = fake_store(paths.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let app: Router = router(Some(auth(&url, &dir, true).await));

    let res = call(
        app.clone(),
        "GET",
        &format!("/session-store/v1/orgs/{}/sessions?limit=5", org()),
        Body::empty(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let headers = res.headers();
    assert_eq!(headers["x-store-instance"], "inst-1");
    assert_eq!(headers["x-store-revision"], "7");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["content-type"], "application/json");
    assert!(headers.get("set-cookie").is_none());

    // Off the allowlist, another org, too large: nothing sent upstream.
    let sent = paths.lock().unwrap().len();
    let res = call(
        app.clone(),
        "POST",
        &format!("/session-store/v1/orgs/{}/tokens/agent", org()),
        Body::from("{}"),
    )
    .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(res.headers()["cache-control"], "no-store");
    assert_eq!(code(res).await, "route_not_proxied");
    let res = call(
        app.clone(),
        "POST",
        &format!("/session-store/v1/orgs/{}/sessions/search", Uuid::new_v4()),
        Body::from("{}"),
    )
    .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(code(res).await, "forbidden_scope");
    let big = vec![b' '; 64 * 1024 + 1];
    let res = call(
        app.clone(),
        "POST",
        &format!("/session-store/v1/orgs/{}/sessions/search", org()),
        Body::from(big),
    )
    .await;
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(paths.lock().unwrap().len(), sent);

    // Status never holds a token.
    let res = call(
        app.clone(),
        "GET",
        "/session-store/auth/status",
        Body::empty(),
    )
    .await;
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let status: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status["signed_in"], true);
    assert_eq!(status["org_id"], org().to_string());
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("r-") && !text.contains("eyJ"));
}

#[tokio::test]
async fn signed_out_reads_answer_401_and_stale_handoffs_expire() {
    let url = fake_store(Arc::new(Mutex::new(Vec::new()))).await;
    let dir = tempfile::tempdir().unwrap();
    let app: Router = router(Some(auth(&url, &dir, false).await));
    let res = call(
        app.clone(),
        "POST",
        &format!("/session-store/v1/orgs/{}/sessions/search", org()),
        Body::from("{}"),
    )
    .await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(code(res).await, "session_store_signed_out");

    let res = call(
        app,
        "GET",
        &format!(
            "/session-store/auth/complete?handoff_id={}&app_code=x",
            Uuid::new_v4()
        ),
        Body::empty(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("sign-in expired"));
}

async fn text(res: axum::response::Response) -> String {
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&body).into_owned()
}

const INIT_BODY: &str =
    r#"{"provider":"github","return_to":"http://127.0.0.1:1/api/session-store/auth/complete"}"#;

/// Starts a sign-in through the route; returns the handoff id.
async fn start_sign_in(app: &Router) -> String {
    let res = call(
        app.clone(),
        "POST",
        "/session-store/auth/init",
        Body::from(INIT_BODY),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["cache-control"], "no-store");
    let body: Value = serde_json::from_str(&text(res).await).unwrap();
    assert!(body["authorize_url"].is_string());
    body["handoff_id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn init_and_logout_routes() {
    let url = fake_store(Arc::new(Mutex::new(Vec::new()))).await;
    let dir = tempfile::tempdir().unwrap();
    let app: Router = router(Some(auth(&url, &dir, true).await));

    let res = call(
        app.clone(),
        "POST",
        "/session-store/auth/init",
        Body::from("not json"),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(code(res).await, "invalid_argument");

    start_sign_in(&app).await;

    let res = call(app, "POST", "/session-store/auth/logout", Body::empty()).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(!dir.path().join("session_store_credentials.json").exists());
}

#[tokio::test]
async fn the_complete_page_per_outcome() {
    let url = fake_store(Arc::new(Mutex::new(Vec::new()))).await;
    let dir = tempfile::tempdir().unwrap();
    let app: Router = router(Some(auth(&url, &dir, false).await));

    // Success closes the tab, unless opened from the desktop app.
    let id = start_sign_in(&app).await;
    let uri = format!("/session-store/auth/complete?handoff_id={id}&app_code=x");
    let res = call(app.clone(), "GET", &uri, Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(text(res).await.contains("window.close"));

    let id = start_sign_in(&app).await;
    let uri = format!("/session-store/auth/complete?handoff_id={id}&app_code=x&source=desktop");
    let res = call(app.clone(), "GET", &uri, Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    let page = text(res).await;
    assert!(page.contains("Signed in") && !page.contains("window.close"));

    // An error from the store is not echoed as markup.
    let res = call(
        app,
        "GET",
        "/session-store/auth/complete?error=%3Cscript%3Ex",
        Body::empty(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(!text(res).await.contains("<script"));

    // An account outside the org: 403, naming the org.
    let url = fake_store_for(Arc::new(Mutex::new(Vec::new())), Uuid::new_v4()).await;
    let dir = tempfile::tempdir().unwrap();
    let app: Router = router(Some(auth(&url, &dir, false).await));
    let id = start_sign_in(&app).await;
    let uri = format!("/session-store/auth/complete?handoff_id={id}&app_code=x");
    let res = call(app, "GET", &uri, Body::empty()).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(text(res).await.contains(&org().to_string()));
    assert!(!dir.path().join("session_store_credentials.json").exists());
}

const STATUS: &str = "/session-store/status";

/// The status as the Web UI gets it: always a 200 that is not cached.
async fn store_status(app: Router) -> Value {
    let res = call(app, "GET", STATUS, Body::empty()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["cache-control"], "no-store");
    serde_json::from_str(&text(res).await).unwrap()
}

/// Requests to a store, as `(method, path, headers)`.
type Seen = Arc<Mutex<Vec<(String, String, HeaderMap)>>>;

/// Answers `body` to every request after `delay`, as session-store does.
async fn readyz_store(status: StatusCode, body: Value, delay: Duration) -> (String, Seen) {
    let seen = Seen::default();
    let log = seen.clone();
    let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let request = (method.to_string(), uri.to_string(), headers);
        log.lock().unwrap().push(request);
        let body = body.clone();
        async move {
            tokio::time::sleep(delay).await;
            (status, [("x-store-instance", "inst-1")], axum::Json(body))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

fn ready_body() -> Value {
    json!({
        "status": "ok",
        "store_instance_id": Uuid::nil(),
        "backfill_seen": true,
        "index": {"state": "ready", "waiting": 4, "oldest_secs": 9, "url": "http://qdrant"},
        "embedder": {
            "deployment": "cloud",
            "model_id": "openai/text-embedding-3-small",
            "base_url": "https://vendor.example",
            "api_key": "not-a-real-key",
        },
        "org_name": "acme",
    })
}

#[tokio::test]
async fn the_status_holds_the_embedder_and_nothing_else_of_the_store() {
    // A base path is kept; signed in or not makes no difference.
    for (base_path, signed_in) in [("", false), ("/store/", true)] {
        let (url, seen) = readyz_store(StatusCode::OK, ready_body(), Duration::ZERO).await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth(&format!("{url}{base_path}"), &dir, signed_in).await;

        assert_eq!(
            store_status(router(Some(auth))).await,
            json!({
                "reachable": true,
                "index": {"state": "ready"},
                "embedder": {
                    "deployment": "cloud",
                    "model_id": "openai/text-embedding-3-small",
                },
            })
        );

        let seen = seen.lock().unwrap();
        let [(method, path, headers)] = seen.as_slice() else {
            panic!("one request, not {seen:?}");
        };
        assert_eq!(method, "GET");
        let base = base_path.trim_end_matches('/');
        assert_eq!(path, &format!("{base}/readyz"));
        assert!(!headers.contains_key("authorization"));
        assert!(!headers.contains_key("cookie"));
    }
}

/// session-store waits 5 s for a database connection before its 503.
#[tokio::test]
async fn a_store_with_a_dead_database_is_reachable_but_not_ready() {
    let envelope = json!({"error": {"code": "unavailable", "message": "retry later"}});
    let status = StatusCode::SERVICE_UNAVAILABLE;
    let (url, _) = readyz_store(status, envelope, Duration::from_secs(5)).await;
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        store_status(router(Some(auth(&url, &dir, false).await))).await,
        json!({"reachable": true, "error": "not_ready"})
    );
}

/// Writes `reply` on each connection, then closes it, or holds it open.
async fn raw_store(reply: &'static str, hold: bool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((mut socket, _)) = listener.accept().await {
            // Closing with the request unread would reset the connection.
            let _ = socket.read(&mut [0; 4096]).await;
            let _ = socket.write_all(reply.as_bytes()).await;
            if hold {
                held.push(socket);
            }
        }
    });
    url
}

/// The store's headers and the start of a body.
const CUT_REPLY: &str = "HTTP/1.1 200 OK\r\nx-store-instance: inst-1\r\n\
     content-length: 100\r\n\r\n{\"index\":";

async fn status_of(url: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    store_status(router(Some(auth(url, &dir, false).await))).await
}

#[tokio::test]
async fn a_connection_refused_or_cut_off_is_a_network_error() {
    let network = json!({"reachable": false, "error": "network"});
    // Nothing listens on port 1.
    assert_eq!(status_of("http://127.0.0.1:1").await, network);
    assert_eq!(status_of(&raw_store("", false).await).await, network);
    assert_eq!(status_of(&raw_store(CUT_REPLY, false).await).await, network);
}

#[tokio::test]
async fn a_store_that_does_not_finish_its_answer_is_a_timeout() {
    let (silent, stalled) = (raw_store("", true).await, raw_store(CUT_REPLY, true).await);
    let (silent, stalled) = tokio::join!(status_of(&silent), status_of(&stalled));
    let timeout = json!({"reachable": false, "error": "timeout"});
    assert_eq!(silent, timeout);
    assert_eq!(stalled, timeout);
}

/// AD-19: only the remote stack sets the embedder.
#[tokio::test]
async fn no_route_sends_embedder_config() {
    let (url, seen) = readyz_store(StatusCode::OK, ready_body(), Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let app: Router = router(Some(auth(&url, &dir, true).await));
    let config = r#"{"embedder":{"deployment":"cloud","model_id":"m"}}"#;
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        let res = call(app.clone(), method, STATUS, Body::from(config)).await;
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{method}");
        for path in [
            "embedder".to_string(),
            "readyz".to_string(),
            format!("orgs/{}/embedder", org()),
        ] {
            let uri = format!("/session-store/v1/{path}");
            let res = call(app.clone(), method, &uri, Body::from(config)).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method} {uri}");
        }
    }
    assert!(seen.lock().unwrap().is_empty());
}
