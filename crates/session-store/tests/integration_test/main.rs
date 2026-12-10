//! Sends the requests in `expected_input/` to a running server and compares its
//! responses with `expected_output/`. See `README.md` for the file format.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    Form, Json, Router,
    http::{HeaderMap, StatusCode, header},
    routing::{get, post},
};
use chrono::DateTime;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use session_store::{
    auth::{
        Clock,
        provider::{GitHubEndpoints, GitHubOAuthProvider, ProviderRegistry},
    },
    config::{ProviderCredentials, SessionStoreConfig},
    config_file::TenancyConfig,
    http::{self, rate_limit::RateLimiter},
    in_memory_state,
    state::AppState,
};
use tokio::net::TcpListener;
use url::Url;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    step: String,
    method: String,
    url: String,
    bearer: Option<String>,
    /// Extra request headers.
    #[serde(default)]
    headers: BTreeMap<String, String>,
    body: Option<Value>,
    /// Variable name to JSON pointer into the response.
    #[serde(default)]
    save: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    step: String,
    status: u16,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    redirect: Option<Value>,
    body: Option<Value>,
}

type Vars = HashMap<String, String>;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/integration_test")
}

fn case_names(folder: &str) -> BTreeSet<String> {
    fs::read_dir(dir().join(folder))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect()
}

fn read<T: DeserializeOwned>(folder: &str, case: &str) -> Vec<T> {
    let raw = fs::read_to_string(dir().join(folder).join(case)).unwrap();
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{folder}/{case}: {e}"))
}

#[tokio::test]
async fn responses_match_expected_output() {
    let cases = case_names("expected_input");
    assert!(!cases.is_empty());
    assert_eq!(
        cases,
        case_names("expected_output"),
        "every input file needs an output file of the same name, and vice versa"
    );

    let mut failures = Vec::new();
    for case in &cases {
        if let Err(failure) = run(case).await {
            failures.push(format!("{case}, {failure}"));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n\n"));
}

/// Stops at the first step that differs, since later ones may build on it.
async fn run(case: &str) -> Result<(), String> {
    let inputs: Vec<Input> = read("expected_input", case);
    let outputs: Vec<Output> = read("expected_output", case);
    let steps = inputs.iter().map(|i| &i.step);
    if inputs.is_empty() || !steps.eq(outputs.iter().map(|o| &o.step)) {
        return Err("input and output must list the same steps, at least one".into());
    }

    let base_url = start_server().await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut vars = Vars::from([("base_url".into(), base_url)]);
    for (input, output) in inputs.iter().zip(&outputs) {
        step(&client, &mut vars, input, output)
            .await
            .map_err(|e| format!("step {:?}: {e}", input.step))?;
    }
    Ok(())
}

async fn step(
    client: &reqwest::Client,
    vars: &mut Vars,
    input: &Input,
    output: &Output,
) -> Result<(), String> {
    let mut url = fill(&input.url, vars)?;
    if url.starts_with('/') {
        url.insert_str(0, &vars["base_url"]);
    }
    let method = input.method.parse().map_err(|e| format!("method: {e}"))?;
    let mut req = client.request(method, url);
    if let Some(bearer) = &input.bearer {
        req = req.bearer_auth(fill(bearer, vars)?);
    }
    for (name, value) in &input.headers {
        req = req.header(name, fill(value, vars)?);
    }
    if let Some(body) = &input.body {
        req = req.json(&fill_all(body, vars)?);
    }
    let res = req.send().await.map_err(|e| e.to_string())?;

    let mut want = json!({"status": output.status, "headers": output.headers});
    for (key, value) in [("redirect", &output.redirect), ("body", &output.body)] {
        if let Some(value) = value {
            want[key] = value.clone();
        }
    }
    let want = fill_all(&want, vars)?;
    let got = response(res, &output.headers).await?;

    let mut diffs = Vec::new();
    compare("", &want, &got, &mut diffs);
    if !diffs.is_empty() {
        return Err(format!("\n  {}", diffs.join("\n  ")));
    }
    for (name, pointer) in &input.save {
        let value = got.pointer(pointer).and_then(Value::as_str);
        let value = value.ok_or_else(|| format!("save: no string at {pointer}"))?;
        vars.insert(name.clone(), value.to_owned());
    }
    Ok(())
}

/// The response in the shape of an output file, with only the `headers` asked for.
async fn response(
    res: reqwest::Response,
    headers: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let text = |name: &str| Some(res.headers().get(name)?.to_str().unwrap().to_owned());
    let headers: BTreeMap<_, _> = headers
        .keys()
        .filter_map(|name| Some((name, text(name)?)))
        .collect();
    let mut got = json!({"status": res.status().as_u16(), "headers": headers});
    if let Some(location) = text("location") {
        let mut url: Url = location.parse().map_err(|e| format!("location: {e}"))?;
        let query: Map<_, _> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned().into()))
            .collect();
        url.set_query(None);
        got["redirect"] = json!({"url": url.as_str(), "query": query});
    }
    let is_sse = text("content-type").is_some_and(|v| v.starts_with("text/event-stream"));
    let body = res.text().await.map_err(|e| e.to_string())?;
    let body = if is_sse { last_sse_data(&body) } else { body };
    if !body.is_empty() {
        got["body"] = serde_json::from_str(&body).unwrap_or(Value::String(body));
    }
    Ok(got)
}

/// The last non-empty `data:` of an SSE body: the JSON-RPC response.
fn last_sse_data(body: &str) -> String {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .rfind(|data| !data.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn compare(path: &str, want: &Value, got: &Value, diffs: &mut Vec<String>) {
    match (want, got) {
        (Value::Object(want), Value::Object(got)) => {
            let keys: BTreeSet<_> = want.keys().chain(got.keys()).collect();
            for key in keys {
                let path = format!("{path}/{key}");
                match (want.get(key), got.get(key)) {
                    (Some(want), Some(got)) => compare(&path, want, got, diffs),
                    (Some(want), None) => diffs.push(format!("{path}: expected {want}, got none")),
                    (None, got) => diffs.push(format!("{path}: unexpected {}", got.unwrap())),
                }
            }
        }
        (Value::Array(want), Value::Array(got)) if want.len() == got.len() => {
            for (i, (want, got)) in want.iter().zip(got).enumerate() {
                compare(&format!("{path}/{i}"), want, got, diffs);
            }
        }
        _ if matches(want, got) => {}
        _ => diffs.push(format!("{path}: expected {want}, got {got}")),
    }
}

fn matches(want: &Value, got: &Value) -> bool {
    let (Some(want), Some(got)) = (want.as_str(), got.as_str()) else {
        return want == got;
    };
    match want {
        "<uuid>" => Uuid::parse_str(got).is_ok(),
        "<jwt>" => got.starts_with("eyJ") && got.split('.').count() == 3,
        "<datetime>" => DateTime::parse_from_rfc3339(got).is_ok(),
        "<string>" => !got.is_empty(),
        _ => want == got,
    }
}

/// Replaces every `{{name}}`.
fn fill(text: &str, vars: &Vars) -> Result<String, String> {
    let mut filled = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("{{") {
        let (name, after) = after
            .split_once("}}")
            .ok_or_else(|| format!("unclosed {{{{ in {text:?}"))?;
        let value = vars
            .get(name)
            .ok_or_else(|| format!("no step saved {name:?}"))?;
        filled.push_str(before);
        filled.push_str(value);
        rest = after;
    }
    Ok(filled + rest)
}

/// [`fill`] for every string in `value`.
fn fill_all(value: &Value, vars: &Vars) -> Result<Value, String> {
    Ok(match value {
        Value::String(s) => Value::String(fill(s, vars)?),
        Value::Array(items) => items
            .iter()
            .map(|v| fill_all(v, vars))
            .collect::<Result<_, _>>()?,
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), fill_all(v, vars)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

/// The per-token limit covers `/mcp` and `/v1` together, over a real port.
#[tokio::test]
async fn mcp_shares_the_per_token_rate_limit() {
    const LIMIT: u32 = 3;
    let base_url = start_server_with(|state| {
        state.rate_limits.per_token = Arc::new(RateLimiter::per_minute(LIMIT));
    })
    .await;
    let client = reqwest::Client::new();
    let token = "sst_integration_personal_token";
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "list_sessions", "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    });
    let call = || {
        client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "list_sessions")
            .json(&body)
            .send()
    };
    for _ in 0..LIMIT {
        let res = call().await.unwrap();
        assert_eq!(res.status(), 200);
        assert!(res.headers().contains_key("x-store-instance"));
    }
    let res = call().await.unwrap();
    assert_eq!(res.status(), 429);
    assert!(res.headers().contains_key("x-store-instance"));
    let retry: u64 = res.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=61).contains(&retry));
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["error"]["code"], "rate_limited");

    let org = "00000000-0000-4000-8000-00000000000a";
    let rest = client
        .get(format!("{base_url}/v1/orgs/{org}/sessions"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(rest.status(), 429, "/v1 uses the same bucket");
}

/// A legacy `initialize` over a real port.
async fn legacy_initialize(base_url: &str) -> reqwest::Response {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "it", "version": "1"},
        },
    });
    reqwest::Client::new()
        .post(format!("{base_url}/mcp"))
        .bearer_auth("sst_integration_personal_token")
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// `SESSION_STORE_MCP_MAX_LEGACY_SESSIONS` reaches the mounted `/mcp`.
#[tokio::test]
async fn the_legacy_session_cap_comes_from_the_environment() {
    let base_url = start_server_env(&[("SESSION_STORE_MCP_MAX_LEGACY_SESSIONS", "1")]).await;
    let first = legacy_initialize(&base_url).await;
    assert_eq!(first.status(), 200);
    assert!(first.headers().contains_key("mcp-session-id"));
    let second = legacy_initialize(&base_url).await;
    assert_eq!(second.status(), 503);
    let body: Value = second.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unavailable");
}

/// `SESSION_STORE_MCP_LEGACY_SESSIONS=false` reaches the mounted `/mcp`.
#[tokio::test]
async fn legacy_sessions_can_be_turned_off_in_the_environment() {
    let base_url = start_server_env(&[("SESSION_STORE_MCP_LEGACY_SESSIONS", "false")]).await;
    let reply = legacy_initialize(&base_url).await;
    assert!(!reply.headers().contains_key("mcp-session-id"));
}

// --------------------------------------------------------------- servers

/// Serves what `session_store::run` serves, except that GitHub is a stub.
/// Returns the base URL.
async fn start_server() -> String {
    start_server_with(|_| {}).await
}

/// [`start_server`], with `adjust` applied to the state first.
async fn start_server_with(adjust: impl FnOnce(&mut AppState)) -> String {
    start_server_full(&[], adjust).await
}

/// [`start_server`], with extra `SESSION_STORE_*` variables.
async fn start_server_env(extra: &[(&str, &str)]) -> String {
    start_server_full(extra, |_| {}).await
}

async fn start_server_full(extra: &[(&str, &str)], adjust: impl FnOnce(&mut AppState)) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let config = dir().join("config.toml");
    let vars = [
        ("SESSION_STORE_CONFIG", config.to_str().unwrap()),
        ("SESSION_STORE_PUBLIC_URL", &base_url),
        ("SESSION_STORE_JWT_SECRET", &"A".repeat(44)),
        ("SESSION_STORE_MAX_BYTES", "1048576"),
    ];
    let vars = vars.iter().chain(extra);
    let vars = vars.map(|(k, v)| (k.to_string(), v.to_string()));
    let cfg = SessionStoreConfig::from_vars(vars).unwrap();
    let tenancy = TenancyConfig::load(&cfg.config_path).unwrap();

    let mut providers = ProviderRegistry::default();
    providers.register(github().await);
    let mut state = in_memory_state(&cfg, &tenancy, providers, Clock::system());
    adjust(&mut state);
    let app = http::router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await });
    base_url
}

/// The real GitHub client, talking to a stub that takes a user's id as the
/// OAuth code and as the access token.
async fn github() -> GitHubOAuthProvider {
    let app = Router::new()
        .route(
            "/token",
            post(|Form(form): Form<HashMap<String, String>>| async move {
                match form["code"].parse::<i64>() {
                    Ok(id) => Json(json!({"access_token": id.to_string()})),
                    // GitHub reports a bad code with status 200.
                    Err(_) => Json(json!({"error": "bad_verification_code"})),
                }
            }),
        )
        .route(
            "/user",
            get(|headers: HeaderMap| async move {
                let id = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| {
                        v.to_str()
                            .ok()?
                            .strip_prefix("Bearer ")?
                            .parse::<i64>()
                            .ok()
                    })
                    .ok_or(StatusCode::UNAUTHORIZED)?;
                Ok::<_, StatusCode>(Json(json!({
                    "id": id,
                    "login": format!("user-{id}"),
                    "email": format!("user-{id}@example.com"),
                })))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stub: Url = format!("http://{}/", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let credentials = ProviderCredentials {
        client_id: "test-client-id".into(),
        client_secret: "test-client-secret".into(),
    };
    let endpoints = GitHubEndpoints {
        // Only the browser goes there, and a test plays the browser.
        authorize: "https://github.example/authorize".parse().unwrap(),
        token: stub.join("token").unwrap(),
        user: stub.join("user").unwrap(),
        emails: stub.join("emails").unwrap(),
    };
    GitHubOAuthProvider::new(credentials, endpoints).unwrap()
}
