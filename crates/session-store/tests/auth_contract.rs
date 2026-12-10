//! Contract tests for the authenticator (spec 04) over the in-memory adapters.
//! Case ids (`CT-…`) refer to spec 04 `contract-tests.md`; `CT-A-…` to spec 03.
//!
//! No test talks to a real provider. Routes that later stories add (reads,
//! reindex, token management) are stood in for by handlers that only
//! state their scope.

use std::{
    collections::{BTreeSet, HashMap},
    io::Write,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use axum::{
    Form, Json, Router,
    body::Body,
    extract::Query,
    http::{HeaderMap, Method, Request, StatusCode, header},
    middleware,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, TimeZone, Utc};
use http_body_util::BodyExt;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use session_store::{
    adapters::in_memory::{
        auth::{MemIdentityStore, StaticTokenStore, user_id},
        records::InMemoryRecordStore,
    },
    auth::{
        ApiTokenKind, AuthError, AuthService, Authenticator, Clock, InvalidReason, Resource,
        extract::{AdminReindex, Authed, TokensManage},
        jwt::{AgentGrant, JwtService},
        ports::{ApiTokenRow, NewApiToken, SessionLocator, StoreError, TokenStore},
        provider::{
            AuthorizationProvider, GitHubEndpoints, GitHubOAuthProvider, GoogleEndpoints,
            GoogleOAuthProvider, ProviderError, ProviderRegistry, ProviderUser,
        },
        require_org_auth, sst,
    },
    config::{AuthConfig, ProviderCredentials, SessionStoreConfig},
    config_file::TenancyConfig,
    domain::SessionStatus,
    http::{self, rate_limit::RateLimiter},
    in_memory_auth,
    mcp::McpConfig,
    services::{
        ingest::Ingest,
        query::{
            GetRequest, ListPage, ListRequest, QueryError, QueryScope, RelatedPage, RelatedRequest,
            SearchPage, SearchRequest, SessionDetail, SessionQuery, SessionSummary,
        },
    },
    state::AppState,
};
use tower::ServiceExt;
use tracing_subscriber::EnvFilter;
use url::Url;
use uuid::Uuid;

const PUBLIC: &str = "https://store.example.com";
const RETURN_TO: &str = "http://127.0.0.1:3000/cb?keep=1";
const WEB_UI: &str = "https://ui.example.com";
const VERIFIER: &str = "the-app-verifier-of-this-login";

const ORG_A: Uuid = Uuid::from_u128(0xA);
const ORG_B: Uuid = Uuid::from_u128(0xB);
const PA1: Uuid = Uuid::from_u128(0xA1);
const PA2: Uuid = Uuid::from_u128(0xA2);
const PB1: Uuid = Uuid::from_u128(0xB1);
const SA1: Uuid = Uuid::from_u128(0x5A1);
const SA2: Uuid = Uuid::from_u128(0x5A2);
const SB1: Uuid = Uuid::from_u128(0x5B1);
/// Exists nowhere.
const X: Uuid = Uuid::from_u128(0xFFFF);
const L_A_ID: Uuid = Uuid::from_u128(0x70);

/// Provider user ids. The fake provider takes them as the OAuth code.
const U_ADMIN: &str = "100";
const U_MEMBER: &str = "101";
const U_OUT: &str = "102";
const U_STRANGER: &str = "103";

// ---------------------------------------------------------------- fakes

/// Signs in the user whose id is the OAuth code.
struct FakeProvider;

#[async_trait]
impl AuthorizationProvider for FakeProvider {
    fn name(&self) -> &'static str {
        "github"
    }

    fn authorize_url(&self, state: &str, redirect_uri: &str) -> Url {
        let params = [("state", state), ("redirect_uri", redirect_uri)];
        Url::parse_with_params("https://provider.example/authorize", params).unwrap()
    }

    async fn exchange_code(&self, code: &str, uri: &str) -> Result<SecretString, ProviderError> {
        assert_eq!(uri, format!("{PUBLIC}/v1/oauth/github/callback"));
        match code {
            "refused" => Err(ProviderError::BadResponse),
            code => Ok(code.into()),
        }
    }

    async fn fetch_user(&self, token: &SecretString) -> Result<ProviderUser, ProviderError> {
        let id = token.expose_secret().to_owned();
        Ok(ProviderUser {
            login: Some(format!("user-{id}")),
            email: None,
            name: None,
            avatar_url: None,
            id,
        })
    }
}

/// Session id to (org, project): a record store with fixed ids, for tests.
struct FakeRecords(Mutex<HashMap<Uuid, (Uuid, Uuid)>>);

#[async_trait]
impl SessionLocator for FakeRecords {
    async fn current_project(&self, org: Uuid, id: Uuid) -> Result<Option<Uuid>, StoreError> {
        let rows = self.0.lock().unwrap();
        Ok(rows.get(&id).filter(|r| r.0 == org).map(|r| r.1))
    }

    async fn projects_exist(&self, _: Uuid, _: &[Uuid]) -> Result<bool, StoreError> {
        unreachable!("only token creation needs it")
    }
}

#[async_trait]
impl SessionQuery for FakeRecords {
    async fn list(&self, scope: &QueryScope, _: ListRequest) -> Result<ListPage, QueryError> {
        use session_store::auth::ProjectScope;
        let rows = self.0.lock().unwrap();
        let visible = rows.iter().filter(|(_, (org, project))| {
            *org == scope.org_id
                && match &scope.projects {
                    ProjectScope::All => true,
                    ProjectScope::Only(ids) => ids.contains(project),
                }
        });
        let sessions = visible.map(|(id, (_, project))| SessionSummary {
            session_id: *id,
            project_id: *project,
            name: None,
            status: SessionStatus::Idle,
            executor: "claude_code".into(),
            active_subagent: None,
            status_since: t0(),
            last_summary: None,
        });
        Ok(ListPage {
            sessions: sessions.collect(),
            next: None,
        })
    }

    /// Only for misses.
    async fn get(&self, scope: &QueryScope, req: GetRequest) -> Result<SessionDetail, QueryError> {
        let page = ListRequest {
            status: None,
            page: req.turns,
        };
        let found = self.list(scope, page).await?.sessions;
        assert!(found.iter().all(|s| s.session_id != req.session_id));
        Err(QueryError::NotFound)
    }

    async fn search(&self, _: &QueryScope, _: SearchRequest) -> Result<SearchPage, QueryError> {
        unreachable!()
    }

    async fn related(&self, _: &QueryScope, _: RelatedRequest) -> Result<RelatedPage, QueryError> {
        unreachable!()
    }
}

/// A token store with one token, found by any hash or id, or a broken one.
struct OneToken(Option<ApiTokenRow>);

#[async_trait]
impl TokenStore for OneToken {
    async fn api_token_by_hash(&self, _: &str) -> Result<Option<ApiTokenRow>, StoreError> {
        self.0.clone().map(Some).ok_or(StoreError::Unavailable)
    }
    async fn api_token_by_id(&self, _: Uuid) -> Result<Option<ApiTokenRow>, StoreError> {
        self.0.clone().map(Some).ok_or(StoreError::Unavailable)
    }
    async fn create_api_token(&self, _: NewApiToken) -> Result<ApiTokenRow, StoreError> {
        unreachable!()
    }
    async fn list_api_tokens(
        &self,
        _: Uuid,
        _: Option<Uuid>,
    ) -> Result<Vec<ApiTokenRow>, StoreError> {
        unreachable!()
    }
    async fn revoke_api_token(&self, _: Uuid, _: Uuid) -> Result<bool, StoreError> {
        unreachable!()
    }
    /// Never fails the request.
    async fn touch_api_token(&self, _: Uuid) -> Result<(), StoreError> {
        Err(StoreError::Unavailable)
    }
}

// -------------------------------------------------------------- harness

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 9, 0, 0).unwrap()
}

fn auth_config(key: u8) -> AuthConfig {
    let key = base64::engine::general_purpose::STANDARD.encode([key; 32]);
    let vars = [
        ("SESSION_STORE_CONFIG", "unused"),
        ("SESSION_STORE_PUBLIC_URL", PUBLIC),
        ("SESSION_STORE_JWT_SECRET", &key),
        ("SESSION_STORE_WEB_UI_ORIGIN", WEB_UI),
    ];
    let vars = vars.map(|(k, v)| (k.to_owned(), v.to_owned()));
    SessionStoreConfig::from_vars(vars).unwrap().auth
}

struct Server {
    app: Router,
    state: AppState,
    cfg: AuthConfig,
    tenancy: TenancyConfig,
    records: Arc<FakeRecords>,
    now: Arc<Mutex<DateTime<Utc>>>,
    local: String,
    local_b: String,
    personal_all: String,
    personal_pa1: String,
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("{e}: {self:?}"))
    }

    fn location(&self) -> Url {
        assert_eq!(self.status, StatusCode::FOUND, "{self:?}");
        self.headers[header::LOCATION]
            .to_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    #[track_caller]
    fn assert_error(&self, status: u16, code: &str) {
        assert_eq!(self.status.as_u16(), status, "{self:?}");
        assert_eq!(self.json()["error"]["code"], code);
    }

    #[track_caller]
    fn assert_invalid(&self, reason: &str) {
        self.assert_error(401, "unauthorized");
        assert_eq!(
            self.headers[header::WWW_AUTHENTICATE],
            format!(
                r#"Bearer realm="session-store", error="invalid_token", error_description="{reason}""#
            )
        );
    }

    #[track_caller]
    fn assert_lacks(&self, scope: &str) {
        self.assert_error(403, "forbidden_scope");
        assert_eq!(
            self.headers[header::WWW_AUTHENTICATE],
            format!(r#"Bearer error="insufficient_scope", scope="{scope}""#)
        );
    }
}

fn param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

#[derive(Debug, Clone)]
struct Login {
    access: String,
    refresh: String,
}

impl Login {
    fn from(body: &Value) -> Self {
        let field = |name: &str| body[name].as_str().unwrap().to_owned();
        Self {
            access: field("access_token"),
            refresh: field("refresh_token"),
        }
    }
}

fn claims(jwt: &str) -> Value {
    part(jwt, 1)
}

fn part(jwt: &str, n: usize) -> Value {
    let raw = URL_SAFE_NO_PAD.decode(jwt.split('.').nth(n).unwrap());
    serde_json::from_slice(&raw.unwrap()).unwrap()
}

impl Server {
    fn new() -> Self {
        let mut registry = ProviderRegistry::default();
        registry.register(FakeProvider);
        Self::with_providers(registry)
    }

    fn with_providers(providers: ProviderRegistry) -> Self {
        let [local, local_b, personal_all, personal_pa1] =
            std::array::from_fn(|_| sst::generate().expose_secret().to_owned());
        let member = |org: Uuid, id: &str, role: &str| json!({"org_id": org, "provider": "github", "provider_user_id": id, "role": role});
        let token = |id: Uuid, org: Uuid, kind: &str, secret: &str, projects: &[Uuid]| {
            json!({
                "id": id, "name": "t", "org_id": org, "kind": kind,
                "sha256": sst::sha256_hex(secret),
                "all_projects": projects.is_empty(), "project_ids": projects,
            })
        };
        let id = Uuid::from_u128;
        let tenancy = json!({
            "orgs": [{"id": ORG_A, "name": "Org A"}, {"id": ORG_B, "name": "Org B"}],
            "members": [
                member(ORG_A, U_ADMIN, "admin"),
                member(ORG_A, U_MEMBER, "member"),
                member(ORG_B, U_OUT, "member"),
            ],
            "tokens": [
                token(L_A_ID, ORG_A, "local_server", &local, &[]),
                token(id(0x71), ORG_B, "local_server", &local_b, &[]),
                token(id(0x72), ORG_A, "personal", &personal_all, &[]),
                token(id(0x73), ORG_A, "personal", &personal_pa1, &[PA1]),
            ],
        });
        let tenancy = serde_json::from_value(tenancy).unwrap();
        let rows = [
            (SA1, (ORG_A, PA1)),
            (SA2, (ORG_A, PA2)),
            (SB1, (ORG_B, PB1)),
        ];
        let records = Arc::new(FakeRecords(Mutex::new(rows.into())));
        let now = Arc::new(Mutex::new(t0()));
        let cfg = auth_config(1);
        let (app, state) = boot(&cfg, &tenancy, providers, &records, &now);
        Self {
            app,
            state,
            cfg,
            tenancy,
            records,
            now,
            local,
            local_b,
            personal_all,
            personal_pa1,
        }
    }

    /// Starts again with the current config. Only `records` survives.
    fn restart(&mut self) {
        let mut providers = ProviderRegistry::default();
        providers.register(FakeProvider);
        (self.app, self.state) = boot(
            &self.cfg,
            &self.tenancy,
            providers,
            &self.records,
            &self.now,
        );
    }

    fn sleep(&self, duration: Duration) {
        *self.now.lock().unwrap() += duration;
    }

    async fn send(&self, req: Request<Body>) -> Reply {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        Reply {
            status: parts.status,
            headers: parts.headers,
            text: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    async fn call(&self, method: Method, uri: &str, token: &str, body: Value) -> Reply {
        let mut req = Request::builder().method(method).uri(uri);
        if !token.is_empty() {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Value::Null => Body::empty(),
            body => Body::from(body.to_string()),
        };
        self.send(req.body(body).unwrap()).await
    }

    async fn get(&self, uri: &str, token: &str) -> Reply {
        self.call(Method::GET, uri, token, Value::Null).await
    }

    async fn post(&self, uri: &str, token: &str, body: Value) -> Reply {
        self.call(Method::POST, uri, token, body).await
    }

    /// A call of an MCP tool over the 2026-07-28 protocol.
    async fn mcp(&self, token: &str, tool: &str, args: Value) -> Reply {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": args, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            }},
        });
        let mut req = Request::post("/mcp")
            .header(header::HOST, "store.example.com")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", tool);
        if !token.is_empty() {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        self.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }

    async fn list(&self, token: &str) -> Reply {
        self.mcp(token, "list_sessions", json!({})).await
    }

    async fn listed(&self, token: &str) -> BTreeSet<Uuid> {
        let reply = self.list(token).await;
        assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
        reply.json()["result"]["structuredContent"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["session_id"].as_str().unwrap().parse().unwrap())
            .collect()
    }

    /// The error object of a tool error.
    async fn tool_error(&self, token: &str, tool: &str, args: Value) -> Value {
        let result = self.mcp(token, tool, args).await.json()["result"].clone();
        assert_eq!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        serde_json::from_str::<Value>(text).unwrap()["error"].clone()
    }

    async fn init(&self, provider: &str, return_to: &str) -> Reply {
        let body = json!({
            "provider": provider,
            "return_to": return_to,
            "app_challenge": sst::sha256_hex(VERIFIER),
        });
        self.post("/v1/oauth/web/init", "", body).await
    }

    /// Starts a login and returns its `state` and its `authorize_url` path.
    async fn start(&self, provider: &str) -> (String, String) {
        let init = self.init(provider, RETURN_TO).await;
        assert_eq!(init.status, StatusCode::OK, "{init:?}");
        let id: Uuid = init.json()["handoff_id"].as_str().unwrap().parse().unwrap();
        assert_eq!(id.get_version_num(), 7);
        let url = init.json()["authorize_url"].as_str().unwrap().to_owned();
        let path = url.strip_prefix(PUBLIC).unwrap().to_owned();
        let state = param(&self.get(&path, "").await.location(), "state").unwrap();
        (state, path)
    }

    async fn callback(&self, provider: &str, state: &str, rest: &str) -> Url {
        let uri = format!("/v1/oauth/{provider}/callback?state={state}&{rest}");
        let back = self.get(&uri, "").await.location();
        assert!(back.as_str().starts_with(RETURN_TO), "{back}");
        back
    }

    /// Signs in up to the redirect back, and returns the body for redeem.
    async fn authorize(&self, code: &str) -> Value {
        let (state, _) = self.start("github").await;
        let back = self
            .callback("github", &state, &format!("code={code}"))
            .await;
        json!({
            "handoff_id": param(&back, "handoff_id").unwrap(),
            "app_code": param(&back, "app_code").unwrap(),
            "app_verifier": VERIFIER,
        })
    }

    async fn redeem(&self, body: &Value) -> Reply {
        self.post("/v1/oauth/web/redeem", "", body.clone()).await
    }

    async fn login(&self, code: &str) -> Login {
        let reply = self.redeem(&self.authorize(code).await).await;
        assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
        Login::from(&reply.json())
    }

    async fn refresh(&self, token: &str) -> Reply {
        let body = json!({"refresh_token": token});
        self.post("/v1/tokens/refresh", "", body).await
    }

    async fn mint(&self, token: &str, session: Uuid) -> Reply {
        let uri = format!("/v1/orgs/{ORG_A}/tokens/agent");
        self.post(&uri, token, json!({"session_id": session})).await
    }

    async fn agent(&self) -> String {
        let reply = self.mint(&self.local, SA1).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
        reply.json()["token"].as_str().unwrap().to_owned()
    }
}

/// The real router, `/mcp` included, plus stand-ins for the org routes to come.
fn boot(
    cfg: &AuthConfig,
    tenancy: &TenancyConfig,
    providers: ProviderRegistry,
    records: &Arc<FakeRecords>,
    now: &Arc<Mutex<DateTime<Utc>>>,
) -> (Router, AppState) {
    let now = now.clone();
    let clock = Clock::from_fn(move || *now.lock().unwrap());
    let auth = in_memory_auth(cfg, tenancy, providers, records.clone(), clock);
    let ingest = Ingest::new(Arc::new(InMemoryRecordStore::default()));
    let state = AppState::new(auth, Arc::new(ingest), records.clone(), Arc::default(), 1)
        .with_mcp(McpConfig::new(cfg.public_url.clone()));
    let authenticator: Arc<dyn Authenticator> = state.auth.service.clone();
    let org = Router::new()
        .route(
            "/v1/orgs/{org_id}/admin/reindex",
            post(|_: Authed<AdminReindex>| async {}),
        )
        .route(
            "/v1/orgs/{org_id}/tokens",
            get(|_: Authed<TokensManage>| async {}),
        )
        .route_layer(middleware::from_fn_with_state(
            authenticator.clone(),
            require_org_auth,
        ));
    let app = http::router(state.clone()).merge(org);
    (app, state)
}

// -------------------------------------------------------------- handoff

/// CT-H-01
#[tokio::test]
async fn sign_in_yields_the_documented_tokens() {
    let server = Server::new();
    let methods = server.get("/v1/auth/methods", "").await;
    assert_eq!(methods.json(), json!({"providers": ["github"]}));

    let reply = server.redeem(&server.authorize(U_ADMIN).await).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store");
    let body = reply.json();
    let user = user_id("github", U_ADMIN);
    assert_eq!(body["user_id"], json!(user));
    assert_eq!(body["email"], "100@users.noreply.github.com");

    let login = Login::from(&body);
    let (access, refresh) = (claims(&login.access), claims(&login.refresh));
    let iat = t0().timestamp();
    for (claims, kind, aud, ttl) in [
        (&access, "user", "/v1", 120),
        (&refresh, "refresh", "/v1/tokens/refresh", 365 * 86_400),
    ] {
        assert_eq!(claims["iss"], PUBLIC);
        assert_eq!(claims["aud"], format!("{PUBLIC}{aud}"));
        assert_eq!(claims["kind"], kind);
        assert_eq!(claims["sub"], json!(user));
        assert_eq!(claims["iat"], iat);
        assert_eq!(claims["exp"], iat + ttl);
        let jti: Uuid = claims["jti"].as_str().unwrap().parse().unwrap();
        assert_eq!(jti.get_version_num(), 4);
        assert_eq!(claims["sid"], access["sid"]);
    }
    assert_ne!(access["jti"], refresh["jti"]);
    assert_eq!(refresh["provider"], "github");
    // `kid` is the first 16 hex characters of the SHA-256 of 32 bytes 0x01.
    assert_eq!(
        part(&login.access, 0),
        json!({"typ": "JWT", "alg": "HS256", "kid": "72cd6e8422c407fb"})
    );

    let me = server.get("/v1/me", &login.access).await;
    assert_eq!(
        me.json(),
        json!({
            "user": {
                "id": user,
                "email": "100@users.noreply.github.com",
                "username": "user-100",
            },
            "memberships": [{"org_id": ORG_A, "org_name": "Org A", "role": "admin"}],
        })
    );
}

/// CT-H-02, H-03
#[tokio::test]
async fn redeem_needs_both_secrets_and_works_once() {
    let server = Server::new();
    let good = server.authorize(U_ADMIN).await;
    for (field, value) in [
        ("app_verifier", json!("wrong")),
        ("app_code", json!("wrong")),
        ("handoff_id", json!(X)),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        server.redeem(&bad).await.assert_invalid("handoff_invalid");
    }
    // The failed attempts did not use the handoff up.
    assert_eq!(server.redeem(&good).await.status, StatusCode::OK);
    server.redeem(&good).await.assert_invalid("handoff_invalid");
}

/// CT-H-04, and the same expiry in the browser.
#[tokio::test]
async fn a_handoff_lives_ten_minutes() {
    let server = Server::new();
    let late = server.authorize(U_ADMIN).await;
    let (state, start) = server.start("github").await;

    server.sleep(Duration::minutes(10));
    server.redeem(&late).await.assert_invalid("handoff_invalid");
    let back = server.get(&start, "").await.location();
    assert_eq!(back.as_str(), format!("{RETURN_TO}&error=expired"));
    let back = server.callback("github", &state, "code=100").await;
    assert_eq!(param(&back, "error").as_deref(), Some("expired"));

    // A pending login is not redeemable either.
    let init = server.init("github", RETURN_TO).await.json();
    let pending = json!({
        "handoff_id": init["handoff_id"], "app_code": "", "app_verifier": VERIFIER,
    });
    server
        .redeem(&pending)
        .await
        .assert_invalid("handoff_invalid");
}

/// CT-H-05, H-06
#[tokio::test]
async fn return_to_is_loopback_or_the_web_ui() {
    let server = Server::new();
    for good in [
        "http://127.0.0.1:3000/cb",
        "http://localhost/cb",
        "http://[::1]:3000/cb",
        "https://ui.example.com/signed-in",
    ] {
        let reply = server.init("github", good).await;
        assert_eq!(reply.status, StatusCode::OK, "{good}");
    }
    for bad in [
        "https://evil.example/",
        "https://127.0.0.1/cb",
        "http://127.0.0.1@evil.example/",
        "http://localhost.evil.example/",
        "http://ui.example.com/",
        "https://ui.example.com:444/",
        "https://ui.example.com.evil.example/",
        "https://store.example.com/",
        "javascript:alert(1)",
        "/cb",
        "",
    ] {
        let reply = server.init("github", bad).await;
        reply.assert_error(400, "invalid_argument");
        assert_eq!(reply.json()["error"]["field"], "return_to", "{bad}");
    }
}

#[tokio::test]
async fn init_checks_its_body() {
    let server = Server::new();
    let good = json!({
        "provider": "github", "return_to": RETURN_TO,
        "app_challenge": sst::sha256_hex(VERIFIER).to_uppercase(),
    });
    let init = async |body: &Value| server.post("/v1/oauth/web/init", "", body.clone()).await;
    assert_eq!(init(&good).await.status, StatusCode::OK);

    for challenge in ["", "abc", &"g".repeat(64), &"a".repeat(65)] {
        let mut body = good.clone();
        body["app_challenge"] = json!(challenge);
        let reply = init(&body).await;
        reply.assert_error(400, "invalid_argument");
        assert_eq!(reply.json()["error"]["field"], "app_challenge");
    }
    let mut body = good.clone();
    body["extra"] = json!("quoted-input");
    let reply = init(&body).await;
    reply.assert_error(400, "invalid_argument");
    assert!(!reply.text.contains("quoted-input"));
    init(&json!([])).await.assert_error(400, "invalid_argument");
}

/// CT-H-07
#[tokio::test]
async fn unknown_providers_and_logins_are_not_found() {
    let server = Server::new();
    for provider in ["google", "local", "web"] {
        let reply = server.init(provider, RETURN_TO).await;
        reply.assert_error(404, "not_found");
    }
    let (state, _) = server.start("github").await;
    for uri in [
        format!("/v1/oauth/github/start?handoff_id={X}"),
        format!("/v1/oauth/google/start?handoff_id={X}"),
        "/v1/oauth/github/callback?state=nope&code=100".into(),
        format!("/v1/oauth/google/callback?state={state}&code=100"),
    ] {
        server.get(&uri, "").await.assert_error(404, "not_found");
    }
    for uri in [
        "/v1/oauth/github/start?handoff_id=x",
        "/v1/oauth/github/callback?code=100",
    ] {
        let reply = server.get(uri, "").await;
        reply.assert_error(400, "invalid_argument");
    }
}

/// CT-H-08, and the other ways a provider can fail.
#[tokio::test]
async fn provider_failures_go_back_to_the_client() {
    let server = Server::new();
    for (rest, want) in [
        ("error=access_denied", "access_denied"),
        ("error=%3Cscript%3E", "provider_error"),
        ("code=refused", "provider_error"),
        ("", "provider_error"),
    ] {
        let (state, start) = server.start("github").await;
        let back = server.callback("github", &state, rest).await;
        assert_eq!(back.as_str(), format!("{RETURN_TO}&error={want}"));

        // The attempt is over, in either direction.
        let back = server.callback("github", &state, "code=100").await;
        assert_eq!(param(&back, "error").as_deref(), Some("invalid_state"));
        let back = server.get(&start, "").await.location();
        assert_eq!(param(&back, "error").as_deref(), Some("invalid_state"));
    }
}

// --------------------------------------------------- refresh and logout

/// CT-R-01, R-02, R-03
#[tokio::test]
async fn refresh_rotates_tolerates_overlap_and_detects_reuse() {
    let server = Server::new();
    let other = server.login(U_ADMIN).await;
    let first = server.login(U_ADMIN).await;

    server.sleep(Duration::seconds(5));
    let reply = server.refresh(&first.refresh).await;
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    let second = Login::from(&reply.json());
    assert_ne!(
        claims(&first.refresh)["jti"],
        claims(&second.refresh)["jti"]
    );
    assert_eq!(
        claims(&first.refresh)["sid"],
        claims(&second.refresh)["sid"]
    );

    // Within the overlap the previous token gives the current pair again.
    server.sleep(Duration::seconds(59));
    let again = Login::from(&server.refresh(&first.refresh).await.json());
    assert_eq!(again.refresh, second.refresh);
    assert_eq!(server.get("/v1/me", &again.access).await.status, 200);

    server.sleep(Duration::seconds(1));
    let replay = server.refresh(&first.refresh).await;
    replay.assert_invalid("revoked");
    server
        .get("/v1/me", &again.access)
        .await
        .assert_invalid("revoked");
    server
        .refresh(&second.refresh)
        .await
        .assert_invalid("revoked");

    // Only that login is gone.
    assert_eq!(server.refresh(&other.refresh).await.status, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_refreshes_agree_on_one_token() {
    let server = Arc::new(Server::new());
    for _ in 0..20 {
        let login = server.login(U_ADMIN).await;
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (server, token) = (server.clone(), login.refresh.clone());
                tokio::spawn(async move { server.refresh(&token).await })
            })
            .collect();
        let mut refreshed = BTreeSet::new();
        for task in tasks {
            let reply = task.await.unwrap();
            assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
            refreshed.insert(Login::from(&reply.json()).refresh);
        }
        assert_eq!(refreshed.len(), 1);
    }
}

/// CT-R-04
#[tokio::test]
async fn only_a_refresh_token_refreshes() {
    let server = Server::new();
    let login = server.login(U_ADMIN).await;
    server
        .refresh(&login.access)
        .await
        .assert_invalid("wrong_audience");
    server
        .refresh(&server.local)
        .await
        .assert_invalid("bad_signature");
    server
        .get("/v1/me", &login.refresh)
        .await
        .assert_invalid("wrong_audience");

    server.sleep(Duration::days(365) + Duration::seconds(31));
    server
        .refresh(&login.refresh)
        .await
        .assert_invalid("expired");
}

/// CT-R-05
#[tokio::test]
async fn logout_ends_the_session() {
    let server = Server::new();
    let login = server.login(U_ADMIN).await;
    let reply = server
        .post("/v1/oauth/logout", &login.access, Value::Null)
        .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    server
        .get("/v1/me", &login.access)
        .await
        .assert_invalid("revoked");
    server
        .refresh(&login.refresh)
        .await
        .assert_invalid("revoked");
}

/// CT-R-06
#[tokio::test]
async fn access_tokens_expire_with_30_seconds_leeway() {
    let server = Server::new();
    let login = server.login(U_ADMIN).await;
    server.sleep(Duration::seconds(150));
    assert_eq!(server.get("/v1/me", &login.access).await.status, 200);
    server.sleep(Duration::seconds(1));
    server
        .get("/v1/me", &login.access)
        .await
        .assert_invalid("expired");
}

// --------------------------------------------------------- org and role

/// CT-O-01, O-02, O-05
#[tokio::test]
async fn foreign_and_unknown_orgs_look_the_same() {
    let server = Server::new();
    let out = server.login(U_OUT).await.access;
    let stranger = server.login(U_STRANGER).await.access;
    let sessions = |org| format!("/v1/orgs/{org}/sessions");
    assert_eq!(server.get(&sessions(ORG_B), &out).await.status, 200);

    let foreign = server.get(&sessions(ORG_A), &out).await;
    foreign.assert_error(403, "forbidden_scope");
    for reply in [
        server.get(&sessions(X), &out).await,
        server.get(&sessions(ORG_A), &stranger).await,
        server.get(&sessions(ORG_B), &server.personal_all).await,
        server.get(&sessions(X), &server.personal_all).await,
        server
            .post(
                &format!("/v1/orgs/{ORG_B}/events"),
                &server.local,
                json!({}),
            )
            .await,
    ] {
        reply.assert_error(403, "forbidden_scope");
        assert_eq!(reply.text, foreign.text);
    }
    let me = server.get("/v1/me", &stranger).await.json();
    assert_eq!(me["memberships"], json!([]));

    let bad_path = "/v1/orgs/not-a-uuid/sessions";
    server
        .get(bad_path, "")
        .await
        .assert_error(401, "unauthorized");
    server
        .get(bad_path, &out)
        .await
        .assert_error(404, "not_found");
}

#[tokio::test]
async fn a_configured_role_decides_what_a_user_may_do() {
    let mut server = Server::new();
    server.tenancy.roles =
        serde_json::from_value(json!([{"name": "viewer", "scopes": ["sessions:read"]}])).unwrap();
    for member in &mut server.tenancy.members {
        match member.provider_user_id.as_str() {
            U_MEMBER => member.role = "viewer".into(),
            U_OUT => member.role = "undefined".into(),
            _ => {}
        }
    }
    server.restart();

    let org = |path: &str| format!("/v1/orgs/{ORG_A}/{path}");
    let viewer = server.login(U_MEMBER).await.access;
    let me = server.get("/v1/me", &viewer).await.json();
    assert_eq!(me["memberships"][0]["role"], "viewer");
    assert_eq!(server.get(&org("sessions"), &viewer).await.status, 200);
    let tokens = server.get(&org("tokens"), &viewer).await;
    tokens.assert_lacks("tokens:manage");
    for (path, scope) in [
        ("admin/reindex", "admin:reindex"),
        ("events", "sessions:write"),
    ] {
        let reply = server.post(&org(path), &viewer, json!({})).await;
        reply.assert_lacks(scope);
    }

    // The loader rejects an undefined role; if one gets here, it gives nothing.
    let undefined = server.login(U_OUT).await.access;
    server
        .get(&format!("/v1/orgs/{ORG_B}/sessions"), &undefined)
        .await
        .assert_error(403, "forbidden_scope");

    // Built-in roles are unaffected.
    let admin = server.login(U_ADMIN).await.access;
    let reply = server.post(&org("admin/reindex"), &admin, json!({})).await;
    assert_eq!(reply.status, 200);
}

// --------------------------------------------------------- agent tokens

/// CT-AG-01
#[tokio::test]
async fn agent_tokens_are_bound_to_one_session() {
    let server = Server::new();
    let reply = server.mint(&server.local, SA1).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    let body = reply.json();
    let claims = claims(body["token"].as_str().unwrap());
    let iat = t0().timestamp();
    assert_eq!(
        claims,
        json!({
            "iss": PUBLIC,
            "aud": format!("{PUBLIC}/mcp"),
            "kind": "agent",
            "jti": body["jti"],
            "iat": iat,
            "exp": iat + 900,
            "sub": SA1,
            "org_id": ORG_A,
            "project_id": PA1,
            "session_id": SA1,
            "parent_jti": L_A_ID,
            "scope": "sessions:read",
        })
    );
    let expires_at: DateTime<Utc> = body["expires_at"].as_str().unwrap().parse().unwrap();
    assert_eq!(expires_at, t0() + Duration::seconds(900));
}

/// CT-AG-02, AG-03, AG-04
#[tokio::test]
async fn who_can_mint_for_what() {
    let server = Server::new();
    let other_org = server.mint(&server.local, SB1).await;
    other_org.assert_error(404, "not_found");
    assert_eq!(other_org.text, server.mint(&server.local, X).await.text);
    server
        .mint(&server.local_b, SB1)
        .await
        .assert_error(403, "forbidden_scope");

    let admin = server.login(U_ADMIN).await.access;
    for token in [&admin, &server.personal_all] {
        server.mint(token, SA1).await.assert_lacks("tokens:agent");
    }

    let uri = format!("/v1/orgs/{ORG_A}/tokens/agent");
    for extra in ["project_id", "org_id", "ttl", "scope"] {
        let body = json!({"session_id": SA1, extra: PA2});
        let reply = server.post(&uri, &server.local, body).await;
        reply.assert_error(400, "invalid_argument");
    }
}

/// CT-AG-05 and CT-M-01: every cell of the scope matrix.
#[tokio::test]
async fn scope_matrix() {
    let server = Server::new();
    let admin = server.login(U_ADMIN).await.access;
    let member = server.login(U_MEMBER).await.access;
    let agent = server.agent().await;
    let tokens = [&admin, &member, &server.local, &server.personal_all, &agent];
    let org = |path: &str| format!("/v1/orgs/{ORG_A}/{path}");
    let post = Method::POST;
    let rows = [
        (&post, org("events"), [403, 403, 200, 403, 401]),
        (&Method::GET, org("sessions"), [200, 200, 403, 200, 401]),
        (&post, org("admin/reindex"), [200, 403, 403, 403, 401]),
        (&Method::GET, org("tokens"), [200, 200, 403, 403, 401]),
        (&post, org("tokens/agent"), [403, 403, 201, 403, 401]),
        (&Method::GET, "/v1/me".into(), [200, 200, 403, 403, 401]),
    ];
    for (method, uri, expected) in rows {
        for (token, want) in tokens.iter().zip(expected) {
            let body = match uri.ends_with("/events") {
                true => json!({"events": []}),
                false => json!({"session_id": SA1}),
            };
            let reply = server.call(method.clone(), &uri, token, body).await;
            assert_eq!(reply.status, want, "{uri}: {reply:?}");
            if want == 401 {
                reply.assert_invalid("wrong_audience");
            }
        }
        let anonymous = server.call(method.clone(), &uri, "", Value::Null).await;
        anonymous.assert_error(401, "unauthorized");
        assert_eq!(
            anonymous.headers[header::WWW_AUTHENTICATE],
            r#"Bearer realm="session-store""#
        );
    }
    for (token, want) in tokens.iter().zip([401, 401, 403, 200, 200]) {
        assert_eq!(server.list(token).await.status, want);
    }
    for (token, want) in [(&member, 204), (&server.local, 403), (&agent, 401)] {
        let reply = server.post("/v1/oauth/logout", token, Value::Null).await;
        assert_eq!(reply.status, want);
    }
}

// ------------------------------------------------------- scopes and /mcp

/// CT-M-02, M-03 (= CT-A-02), CT-A-01, CT-A-03
#[tokio::test]
async fn wrong_scope_names_the_scope() {
    let server = Server::new();
    let events = format!("/v1/orgs/{ORG_A}/events");
    server
        .post(&events, &server.personal_all, json!({}))
        .await
        .assert_lacks("sessions:write");
    server
        .list(&server.local)
        .await
        .assert_lacks("sessions:read");
    let user = server.login(U_ADMIN).await.access;
    server.list(&user).await.assert_invalid("wrong_audience");
    let missing = server.list("").await;
    missing.assert_error(401, "unauthorized");
    assert_eq!(
        missing.headers[header::WWW_AUTHENTICATE],
        r#"Bearer realm="session-store""#
    );
}

/// CT-M-04, M-05, M-06 over MCP. Their REST half needs the routes of story 5.
#[tokio::test]
async fn a_personal_token_stays_in_its_allowlist() {
    let server = Server::new();
    let token = &server.personal_pa1;
    assert_eq!(server.listed(token).await, BTreeSet::from([SA1]));
    assert_eq!(
        server.listed(&server.personal_all).await,
        BTreeSet::from([SA1, SA2])
    );
    let args = json!({"project_id": PA2});
    let error = server.tool_error(token, "list_sessions", args).await;
    assert_eq!(error["code"], "forbidden_scope");

    let outside = server
        .tool_error(token, "get_session", json!({"session_id": SA2}))
        .await;
    assert_eq!(outside["code"], "not_found");
    let unknown = server
        .tool_error(token, "get_session", json!({"session_id": X}))
        .await;
    assert_eq!(outside, unknown);
}

/// CT-M-08, CT-A-06, CT-A-07
#[tokio::test]
async fn only_the_authorization_header_is_read() {
    let server = Server::new();
    let token = &server.personal_all;
    for uri in [
        format!("/v1/orgs/{ORG_A}/sessions?access_token={token}"),
        format!("/v1/me?access_token={token}"),
        format!("/mcp?access_token={token}"),
    ] {
        let reply = server.get(&uri, "").await;
        reply.assert_error(401, "unauthorized");
        assert_eq!(
            reply.headers[header::WWW_AUTHENTICATE],
            r#"Bearer realm="session-store""#
        );
    }
    server
        .get("/.well-known/oauth-protected-resource", "")
        .await
        .assert_error(404, "not_found");
}

/// CT-A-04: the cap holds whatever the signer was configured with.
#[tokio::test]
async fn a_long_lived_agent_token_is_rejected() {
    let server = Server::new();
    let mut cfg = server.cfg.clone();
    cfg.agent_token_ttl_secs = 3600;
    let token = JwtService::new(&cfg, Clock::from_fn(t0))
        .agent(&AgentGrant {
            org_id: ORG_A,
            project_id: PA1,
            session_id: SA1,
            parent_jti: L_A_ID,
        })
        .unwrap();
    server
        .list(token.token.expose_secret())
        .await
        .assert_invalid("ttl_too_long");
}

// ----------------------------------------------------------- revocation

/// CT-V-01, and spec 02 CAP-5: a token removed from the config is rejected.
#[tokio::test]
async fn removing_a_token_kills_its_agent_tokens() {
    let mut server = Server::new();
    let agent = server.agent().await;
    server.restart();
    assert_eq!(server.listed(&agent).await, BTreeSet::from([SA1]));

    server.tenancy.tokens.retain(|t| t.id != L_A_ID);
    server.restart();
    server.list(&agent).await.assert_invalid("revoked");
    server
        .mint(&server.local, SA1)
        .await
        .assert_invalid("revoked");
    assert_eq!(server.list(&server.personal_all).await.status, 200);
}

/// CT-V-02 (= CT-A-05), CT-V-03
#[tokio::test]
async fn an_agent_follows_its_session() {
    let server = Server::new();
    let agent = server.agent().await;
    assert_eq!(server.listed(&agent).await, BTreeSet::from([SA1]));

    let set = |project| {
        let mut rows = server.records.0.lock().unwrap();
        rows.insert(SA1, (ORG_A, project));
    };
    set(PA2);
    assert_eq!(server.listed(&agent).await, BTreeSet::from([SA1, SA2]));

    server.records.0.lock().unwrap().remove(&SA1);
    server.list(&agent).await.assert_invalid("session_gone");
}

/// CT-V-05
#[tokio::test]
async fn a_new_key_ends_every_jwt_but_no_api_token() {
    let mut server = Server::new();
    let login = server.login(U_ADMIN).await;
    let agent = server.agent().await;
    server.cfg = auth_config(2);
    server.restart();

    server
        .get("/v1/me", &login.access)
        .await
        .assert_invalid("bad_signature");
    server
        .refresh(&login.refresh)
        .await
        .assert_invalid("bad_signature");
    server.list(&agent).await.assert_invalid("bad_signature");
    assert_eq!(server.mint(&server.local, SA1).await.status, 201);
    assert_eq!(server.list(&server.personal_all).await.status, 200);
}

/// DW-10: logins live in RAM. User ids do not change.
#[tokio::test]
async fn a_restart_signs_users_out() {
    let mut server = Server::new();
    let before = server.login(U_ADMIN).await;
    server.restart();
    server
        .get("/v1/me", &before.access)
        .await
        .assert_invalid("revoked");
    server
        .refresh(&before.refresh)
        .await
        .assert_invalid("revoked");
    let after = server.login(U_ADMIN).await;
    assert_eq!(claims(&before.access)["sub"], claims(&after.access)["sub"]);
}

/// CT-M-09, and the store half of CT-U-01, which needs rows the config file
/// cannot express.
#[tokio::test]
async fn store_checks_in_order() {
    use InvalidReason::*;

    let server = Server::new();
    let clock = Clock::from_fn(t0);
    let jwt = Arc::new(JwtService::new(&server.cfg, clock.clone()));
    let agent = |org_id| {
        let grant = AgentGrant {
            org_id,
            project_id: PA1,
            session_id: X,
            parent_jti: L_A_ID,
        };
        jwt.agent(&grant).unwrap().token
    };
    let check = async |token: Option<ApiTokenRow>, bearer: &str, resource| {
        let service = AuthService::new(
            Arc::new(MemIdentityStore::new(&server.tenancy, clock.clone())),
            Arc::new(OneToken(token)),
            server.records.clone(),
            jwt.clone(),
            &server.cfg,
            clock.clone(),
        );
        service.authenticate(bearer, resource).await
    };
    let row = |org_id, revoked: bool, expired: bool| ApiTokenRow {
        id: L_A_ID,
        org_id,
        kind: ApiTokenKind::LocalServer,
        name: "t".into(),
        prefix: String::new(),
        all_projects: true,
        project_ids: BTreeSet::new(),
        created_by: None,
        created_at: t0(),
        expires_at: expired.then(t0),
        revoked_at: revoked.then(t0),
        last_used_at: None,
    };
    let invalid = |result: Result<_, AuthError>| match result {
        Err(AuthError::InvalidToken(reason)) => reason,
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("accepted"),
    };
    let rest = Resource::RestOrg { org_id: ORG_B };

    for bearer in ["sst_x", agent(ORG_A).expose_secret()] {
        let result = check(None, bearer, Resource::Mcp).await;
        assert!(matches!(result, Err(AuthError::Unavailable)));
    }
    // sst_: revoked, expired, org gone, then the path org.
    for (row, want) in [
        (row(X, true, true), Revoked),
        (row(X, false, true), Expired),
        (row(X, false, false), OrgGone),
    ] {
        assert_eq!(invalid(check(Some(row), "sst_x", rest).await), want);
    }
    let other_org = check(Some(row(ORG_A, false, false)), "sst_x", rest).await;
    assert!(matches!(other_org, Err(AuthError::ForbiddenOrg)));

    // Agent: parent revoked, org gone, session gone.
    let mut personal = row(ORG_A, false, false);
    personal.kind = ApiTokenKind::Personal;
    for (parent, org, want) in [
        (row(X, true, false), X, Revoked),
        (row(ORG_A, false, true), ORG_A, Revoked),
        (row(ORG_B, false, false), ORG_A, Revoked),
        (personal, ORG_A, Revoked),
        (row(X, false, false), X, OrgGone),
        (row(ORG_A, false, false), ORG_A, SessionGone),
    ] {
        let token = agent(org);
        let result = check(Some(parent), token.expose_secret(), Resource::Mcp).await;
        assert_eq!(invalid(result), want);
    }
}

// ------------------------------------------------- what the binary mounts

/// Spec 02 mounts neither token management nor reindex. Without providers,
/// nobody can sign in, but API tokens work.
#[tokio::test]
async fn routes_without_providers() {
    let server = Server::new();
    let providers = ProviderRegistry::default();
    let records = server.records.clone();
    let clock = Clock::from_fn(t0);
    let auth = in_memory_auth(&server.cfg, &server.tenancy, providers, records, clock);

    let real = Server {
        app: http::router(AppState::new(
            auth,
            server.state.ingest.clone(),
            server.state.query.clone(),
            Arc::default(),
            1,
        )),
        ..server
    };
    for path in ["tokens", "admin/reindex"] {
        let uri = format!("/v1/orgs/{ORG_A}/{path}");
        let reply = real.post(&uri, &real.local, json!({})).await;
        reply.assert_error(404, "not_found");
    }
    let methods = real.get("/v1/auth/methods", "").await;
    assert_eq!(methods.json(), json!({"providers": []}));
    real.init("github", RETURN_TO)
        .await
        .assert_error(404, "not_found");
    real.get("/v1/me", &real.local)
        .await
        .assert_error(403, "forbidden_scope");
    real.get("/v1/me", "sst_unknown")
        .await
        .assert_invalid("revoked");
}

#[tokio::test]
async fn static_tokens_cannot_be_managed() {
    let server = Server::new();
    let store = StaticTokenStore::new(&server.tenancy, &Clock::system());
    let revoke = store.revoke_api_token(ORG_A, L_A_ID).await;
    assert!(matches!(revoke, Err(StoreError::Unsupported)));
}

#[tokio::test]
async fn rate_limits_answer_429() {
    let mut server = Server::new();
    server.state.rate_limits.per_ip = Arc::new(RateLimiter::per_minute(2));
    server.state.rate_limits.per_token = Arc::new(RateLimiter::per_minute(1));
    server.app = http::router(server.state.clone());

    for _ in 0..2 {
        server.refresh("x").await.assert_invalid("bad_signature");
    }
    let limited = server.refresh("x").await;
    limited.assert_error(429, "rate_limited");
    let retry: u64 = limited.headers[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=61).contains(&retry));

    // Runs before auth, per token, and leaves health checks alone.
    assert_eq!(server.get("/v1/me", "a").await.status, 401);
    assert_eq!(server.get("/v1/me", "a").await.status, 429);
    assert_eq!(server.get("/v1/me", "b").await.status, 401);
    for (route, token) in [
        ("events", "c"),
        ("tokens/agent", "d"),
        ("sessions/search", "e"),
    ] {
        let uri = format!("/v1/orgs/{ORG_A}/{route}");
        for status in [401, 429] {
            let reply = server.post(&uri, token, json!({})).await;
            assert_eq!(reply.status, status, "{uri}");
        }
    }
    // `/mcp` shares the buckets of `/v1`.
    assert_eq!(server.list("a").await.status, 429);
    assert_eq!(server.list("f").await.status, 401);
    let limited = server.list("f").await;
    limited.assert_error(429, "rate_limited");
    assert!(limited.headers.contains_key(header::RETRY_AFTER));
    assert!(limited.headers.contains_key("x-store-instance"));
    assert_eq!(server.get("/healthz", "").await.status, 200);
}

// --------------------------------------------------- the real providers

const CLIENT_SECRET: &str = "stub-client-secret";
const OAUTH_CODE: &str = "stub-oauth-code";
const PROVIDER_TOKEN: &str = "stub-provider-token";

/// GitHub's and Google's endpoints on a local port.
async fn stub_provider() -> Url {
    type Params = HashMap<String, String>;

    fn token(form: &Params) -> Json<Value> {
        assert_eq!(form["client_id"], "stub-client-id");
        assert_eq!(form["client_secret"], CLIENT_SECRET);
        match form["code"].as_str() {
            OAUTH_CODE => Json(json!({
                "access_token": PROVIDER_TOKEN, "token_type": "bearer", "scope": "x",
            })),
            // How GitHub refuses a code: with a 200.
            _ => Json(json!({"error": "bad_verification_code"})),
        }
    }
    fn authorized(headers: &HeaderMap) {
        let want = format!("Bearer {PROVIDER_TOKEN}");
        assert_eq!(headers[header::AUTHORIZATION], want);
    }

    let calls = Arc::new(Mutex::new(0));
    let app = Router::new()
        .route(
            "/github/token",
            post(|Form(form): Form<Params>| async move {
                assert_eq!(
                    form["redirect_uri"],
                    format!("{PUBLIC}/v1/oauth/github/callback")
                );
                token(&form)
            }),
        )
        .route(
            "/github/user",
            get(move |headers: HeaderMap| async move {
                authorized(&headers);
                // The first call fails as GitHub's sometimes does.
                let mut calls = calls.lock().unwrap();
                *calls += 1;
                match *calls {
                    1 => Err(StatusCode::FORBIDDEN),
                    _ => Ok(Json(json!({"id": 100, "login": "octo", "email": null}))),
                }
            }),
        )
        .route(
            "/github/emails",
            get(|headers: HeaderMap| async move {
                authorized(&headers);
                Json(json!([
                    {"email": "old@example.com", "primary": false, "verified": true},
                    {"email": "octo@example.com", "primary": true, "verified": true},
                ]))
            }),
        )
        .route(
            "/google/token",
            post(|Form(form): Form<Params>| async move {
                assert_eq!(form["grant_type"], "authorization_code");
                token(&form)
            }),
        )
        .route(
            "/google/userinfo",
            get(|headers: HeaderMap, _: Query<Params>| async move {
                authorized(&headers);
                Json(json!({"sub": "g-1", "email": "g@example.com", "name": "G"}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    base.parse().unwrap()
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Signs in through the real GitHub and Google clients against local stubs.
/// CT-U-04: nothing secret is logged on the way, even at `trace`.
#[tokio::test]
async fn real_provider_clients_and_no_secrets_in_the_logs() {
    let logs = LogBuffer::default();
    let writer = logs.clone();
    // Global, since other threads may log. The other tests only add to it.
    let subscriber = session_store::log_subscriber(move || writer.clone(), EnvFilter::new("trace"));
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let stub = stub_provider().await;
    let url = |path: &str| stub.join(path).unwrap();
    let credentials = ProviderCredentials {
        client_id: "stub-client-id".into(),
        client_secret: CLIENT_SECRET.into(),
    };
    let mut providers = ProviderRegistry::default();
    let endpoints = GitHubEndpoints {
        authorize: url("github/authorize"),
        token: url("github/token"),
        user: url("github/user"),
        emails: url("github/emails"),
    };
    providers.register(GitHubOAuthProvider::new(credentials.clone(), endpoints).unwrap());
    let endpoints = GoogleEndpoints {
        authorize: url("google/authorize"),
        token: url("google/token"),
        userinfo: url("google/userinfo"),
    };
    providers.register(GoogleOAuthProvider::new(credentials, endpoints).unwrap());
    let server = Server::with_providers(providers);

    let mut secrets: Vec<String> = [CLIENT_SECRET, OAUTH_CODE, PROVIDER_TOKEN, VERIFIER]
        .map(Into::into)
        .into();
    for (provider, id, email) in [
        ("github", "100", "octo@example.com"),
        ("google", "g-1", "g@example.com"),
    ] {
        let (state, _) = server.start(provider).await;
        let back = server
            .callback(provider, &state, &format!("code={OAUTH_CODE}"))
            .await;
        let app_code = param(&back, "app_code").unwrap_or_else(|| panic!("{back}"));
        let body = json!({
            "handoff_id": param(&back, "handoff_id"),
            "app_code": app_code,
            "app_verifier": VERIFIER,
        });
        let body = server.redeem(&body).await.json();
        assert_eq!(body["email"], email);
        assert_eq!(body["user_id"], json!(user_id(provider, id)));
        let login = Login::from(&body);
        assert_eq!(server.get("/v1/me", &login.access).await.status, 200);
        let next = Login::from(&server.refresh(&login.refresh).await.json());
        secrets.extend([state, app_code]);
        secrets.extend([login.access, login.refresh, next.access, next.refresh]);

        let (state, _) = server.start(provider).await;
        let back = server
            .callback(provider, &state, "code=secret-bad-code")
            .await;
        assert_eq!(param(&back, "error").as_deref(), Some("provider_error"));
        secrets.push("secret-bad-code".into());
    }

    let agent = server.agent().await;
    server.list(&agent).await;
    server.list(&server.local).await;
    // Rejected input is not quoted either.
    server.get("/v1/me", "secret-garbage").await;
    server.refresh("secret-garbage").await;
    let body = json!({"handoff_id": "secret-garbage", "app_code": "secret-garbage"});
    server.redeem(&body).await;
    secrets.extend([agent, server.local.clone(), server.personal_all.clone()]);
    secrets.push("secret-garbage".into());

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("user signed in"), "nothing was captured");
    assert!(logs.contains("agent token issued"));
    for secret in &secrets {
        assert!(!logs.contains(secret.as_str()), "logged: {secret}");
        assert!(!logs.contains(&sst::sha256_hex(secret)), "hash of {secret}");
    }
}
