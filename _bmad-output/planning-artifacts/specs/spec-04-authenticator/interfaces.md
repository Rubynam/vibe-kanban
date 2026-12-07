# Interfaces — signatures only (spec 04)

Supersedes spec 03 interfaces.md §"Auth (shared)". Additions are marked `// +spec04`. Everything else there (`QueryScope`, `narrow` semantics) is unchanged.

## Layout

```text
crates/session-store/src/auth/
  context.rs        # AuthContext, Principal, ProjectScope, Scope         (shared)
  authenticator.rs  # Authenticator trait, AuthError, InvalidReason, Resource
  service.rs        # AuthService: impl Authenticator over the ports below
  jwt.rs            # JwtService (ported, HS256, kid)
  handoff.rs        # OAuthHandoffService (ported)
  provider.rs       # ProviderRegistry, GitHub/Google providers (ported)
  sst.rs            # generate / hash sst_ tokens
  layer.rs          # axum middleware: require_auth(Resource)
  extract.rs        # axum extractors
  ports.rs          # IdentityStore, TokenStore, SessionLocator
src/adapters/postgres/auth.rs     # Pg* impls
src/adapters/in_memory/auth.rs    # Mem*/Static* impls (spec 02)
src/http/auth_routes.rs           # endpoints.md handlers
```

`http/` and `mcp/` depend on `auth::{context, authenticator, layer, extract}` only, never on `ports.rs` or adapters.

## Context

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope { SessionsRead, SessionsWrite, TokensAgent, TokensManage /* +spec04 */, AdminReindex }
// wire form "sessions:read" etc. via Scope::as_str / FromStr

#[derive(Debug, Clone)]
pub enum ProjectScope { All, Only(BTreeSet<Uuid>) }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiTokenKind { LocalServer, Personal }                // +spec04

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role { Admin, Member }                                // +spec04

#[derive(Debug, Clone)]
pub enum Principal {
    Agent { jti: Uuid, parent_jti: Uuid },
    ApiToken { token_id: Uuid, kind: ApiTokenKind },            // +spec04: kind
    User { user_id: Uuid, auth_session_id: Uuid, role: Role },   // +spec04: sid, role
}

#[derive(Debug, Clone)]
pub struct AuthContext {
    pub org_id: Uuid,
    pub principal: Principal,
    pub scopes: BTreeSet<Scope>,
    pub projects: ProjectScope,
    pub token_session_id: Option<Uuid>,
}

impl AuthContext {
    pub fn require(&self, scope: Scope) -> Result<(), AuthError>;
    pub fn narrow(&self, requested: Option<Uuid>) -> Result<QueryScope, QueryError>;
}

/// Org-less identity for /v1/me, logout and refresh-adjacent routes.     // +spec04
#[derive(Debug, Clone)]
pub struct UserIdentity { pub user_id: Uuid, pub auth_session_id: Uuid }
```

## Authenticator

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    Mcp,                          // org from token
    RestOrg { org_id: Uuid },     // +spec04: org from path, checked
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("missing bearer")]                     Missing,
    #[error("invalid token: {0:?}")]               InvalidToken(InvalidReason),
    #[error("insufficient scope: {required:?}")]   InsufficientScope { required: Scope },
    #[error("forbidden org")]                      ForbiddenOrg,          // +spec04 -> 403 forbidden_scope
    #[error("auth backend unavailable")]           Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidReason {
    BadSignature, WrongKind, WrongAudience, Expired, TtlTooLong,
    BadClaims, Revoked, SessionGone, OrgGone,
    HandoffInvalid,               // +spec04, redeem only
}

#[async_trait]
pub trait Authenticator: Send + Sync {
    /// Full check chain (tokens.md dispatch + revocation.md), uncached.
    async fn authenticate(&self, bearer: &str, resource: Resource) -> Result<AuthContext, AuthError>;
    /// User access JWT only, no org (for /v1/me, logout).               // +spec04
    async fn authenticate_user(&self, bearer: &str) -> Result<UserIdentity, AuthError>;
}

impl axum::response::IntoResponse for AuthError;   // errors.md
```

## axum glue

```rust
/// Middleware for /mcp: Resource::Mcp; inserts AuthContext into extensions.
pub async fn require_mcp_auth(
    State(auth): State<Arc<dyn Authenticator>>, req: Request, next: Next,
) -> Response;

/// Middleware for /v1/orgs/{org_id}/…: reads org_id from the matched path,
/// Resource::RestOrg { org_id }; inserts AuthContext.
pub async fn require_org_auth(
    State(auth): State<Arc<dyn Authenticator>>, Path(OrgPath { org_id, .. }): Path<OrgPath>,
    req: Request, next: Next,
) -> Response;

/// Extractor: AuthContext from extensions + scope check. 500 if middleware missing.
pub struct Authed<S: RequiredScope>(pub AuthContext, PhantomData<S>);
impl<S: RequiredScope, St: Send + Sync> FromRequestParts<St> for Authed<S> { type Rejection = AuthError; }

pub trait RequiredScope { const SCOPE: Scope; }
pub struct SessionsRead; pub struct SessionsWrite; pub struct TokensAgent;
pub struct TokensManage;  pub struct AdminReindex;   // each impl RequiredScope

/// Extractor for org-less user routes.
pub struct AuthedUser(pub UserIdentity);
impl<St: Send + Sync> FromRequestParts<St> for AuthedUser { type Rejection = AuthError; }
```

Handlers declare scope in their signature, e.g. `async fn ingest(Authed<SessionsWrite>(ctx, _): …)`.

## Ports

```rust
#[async_trait]
pub trait IdentityStore: Send + Sync {
    async fn upsert_oauth_user(&self, p: &ProviderProfile) -> Result<UserRow, StoreError>;
    async fn ensure_personal_org(&self, user_id: Uuid) -> Result<(), StoreError>;  // no-op in RAM
    async fn membership(&self, org_id: Uuid, user_id: Uuid) -> Result<Option<Role>, StoreError>;
    async fn memberships(&self, user_id: Uuid) -> Result<Vec<MembershipRow>, StoreError>;
    async fn org_exists(&self, org_id: Uuid) -> Result<bool, StoreError>;

    async fn create_handoff(&self, h: NewHandoff) -> Result<HandoffRow, StoreError>;
    async fn handoff(&self, id: Uuid) -> Result<Option<HandoffRow>, StoreError>;
    async fn handoff_by_state(&self, state: &str) -> Result<Option<HandoffRow>, StoreError>;
    async fn set_handoff_status(&self, id: Uuid, s: HandoffStatus, err: Option<&str>) -> Result<(), StoreError>;
    async fn mark_authorized(&self, id: Uuid, user_id: Uuid, sid: Uuid, app_code_sha256: &str) -> Result<(), StoreError>;
    async fn take_redeemable(&self, id: Uuid) -> Result<Option<HandoffRow>, StoreError>; // atomic single-use

    async fn create_auth_session(&self, user_id: Uuid) -> Result<AuthSessionRow, StoreError>;
    async fn auth_session(&self, sid: Uuid) -> Result<Option<AuthSessionRow>, StoreError>;
    async fn set_current_refresh(&self, sid: Uuid, jti: Uuid) -> Result<(), StoreError>;
    async fn rotate_refresh(&self, sid: Uuid, old: Uuid, new: Uuid, overlap_secs: i64) -> Result<RotateOutcome, StoreError>;
    async fn revoke_auth_session(&self, sid: Uuid) -> Result<(), StoreError>;
    async fn touch_auth_session(&self, sid: Uuid) -> Result<(), StoreError>;
}

#[async_trait]
pub trait TokenStore: Send + Sync {
    async fn api_token_by_hash(&self, sha256_hex: &str) -> Result<Option<ApiTokenRow>, StoreError>;
    async fn api_token_by_id(&self, id: Uuid) -> Result<Option<ApiTokenRow>, StoreError>;
    async fn create_api_token(&self, t: NewApiToken) -> Result<ApiTokenRow, StoreError>;   // Unsupported in RAM
    async fn list_api_tokens(&self, org_id: Uuid, created_by: Option<Uuid>) -> Result<Vec<ApiTokenRow>, StoreError>;
    async fn revoke_api_token(&self, org_id: Uuid, id: Uuid) -> Result<bool, StoreError>; // Unsupported in RAM
    async fn touch_api_token(&self, id: Uuid) -> Result<(), StoreError>;                  // no-op in RAM
}

/// Read-only view the authenticator needs from the session record (RecordStore adapters implement it).
#[async_trait]
pub trait SessionLocator: Send + Sync {
    /// Current project of a live, retained session in org; None otherwise.
    async fn current_project(&self, org_id: Uuid, session_id: Uuid) -> Result<Option<Uuid>, StoreError>;
    async fn projects_exist(&self, org_id: Uuid, ids: &[Uuid]) -> Result<bool, StoreError>;
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("unsupported in this mode")] Unsupported,   // -> endpoint not mounted; never reached at runtime
    #[error("backend unavailable")]      Unavailable,   // -> AuthError::Unavailable (503)
    #[error(transparent)]                Other(#[from] anyhow::Error),
}

pub struct ApiTokenRow {
    pub id: Uuid, pub org_id: Uuid, pub kind: ApiTokenKind, pub name: String, pub prefix: String,
    pub all_projects: bool, pub project_ids: BTreeSet<Uuid>,
    pub created_by: Option<Uuid>, pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>, pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
}
```

## Postgres tables (migrations in `crates/session-store/migrations/`)

| Table | Columns (beyond id, timestamps) | Ported from |
| --- | --- | --- |
| `users` | `email`, `username`, `first_name`, `last_name` | remote `users` |
| `oauth_accounts` | `user_id`, `provider`, `provider_user_id` (unique pair), `email`, `username`, `display_name`, `avatar_url` — no `encrypted_provider_tokens` | remote, minus tokens |
| `oauth_handoffs` | `provider`, `state` (unique), `return_to`, `app_challenge`, `app_code_hash`, `status`, `error_code`, `user_id`, `auth_session_id`, `expires_at`, `redeemed_at` | remote, minus `encrypted_provider_tokens` |
| `auth_sessions` | `user_id`, `refresh_token_id`, `refresh_token_issued_at`, `previous_refresh_token_id`, `previous_refresh_token_grace_expires_at`, `last_used_at`, `revoked_at` | remote |
| `revoked_refresh_tokens` | `token_id` pk, `user_id`, `revoked_reason` | remote |
| `organizations`, `organization_member` | `name`, `is_personal`; (`org_id`, `user_id`, `role` ∈ `admin`/`member`) | remote, subset |
| `api_token` | `org_id` (fk, cascade), `kind`, `name`, `prefix`, `token_sha256` (unique), `all_projects`, `created_by` (null = seeded), `expires_at`, `last_used_at`, `revoked_at` | new |
| `api_token_project` | (`token_id`, `project_id`) pk, both fk cascade | new |

`api_token_project` with fk cascade implements the `project_deleted` allowlist rule; a `personal` token with `all_projects = false` and no rows matches nothing.
