# Porting from crates/remote (spec 04)

Port = copy into `crates/session-store/src/auth/` and adapt; `crates/remote` stays untouched until its own retirement (spine Deferred).

## Port

| Source | Into | Changes |
| --- | --- | --- |
| `auth/provider.rs` — `ProviderRegistry`, `GitHubOAuthProvider` (`read:user`, `user:email`), `GoogleOAuthProvider` (`openid email profile`), `AuthorizationProvider` trait | `auth/provider.rs` | Client ids/secrets from `SESSION_STORE_*` (tokens.md). Keep provider user fetch + retries. |
| `auth/handoff.rs` — `OAuthHandoffService` (`initiate`, `authorize_url`, `handle_callback`, `redeem`), `HandoffError`, state/app-code generation, `is_valid_challenge`, `is_expired` | `auth/handoff.rs` | DB access through `IdentityStore`. `is_allowed_return_to` tightened (endpoints.md). No provider-token encryption. Personal org via `IdentityStore::ensure_personal_org`. App-code compare constant time. |
| `auth/jwt.rs` — `JwtService::generate_tokens*`, `decode_access_token`, `decode_refresh_token` | `auth/jwt.rs` | Claims per tokens.md (`iss`, resource `aud`, `kind`, `jti`, `sid`); `kid` header; 30 s leeway; new `mint_agent` / `decode_agent`. |
| `auth/middleware.rs` — bearer extraction, session revoked + inactivity check, `touch` | `auth/layer.rs`, `auth/service.rs` | Returns `AuthContext` instead of `RequestContext`; org/role/scope resolution added; no `db::TX_CONTEXT`. |
| `routes/oauth.rs` paths `/auth/methods`, `/oauth/web/init`, `/oauth/web/redeem`, `/oauth/{provider}/start`, `/oauth/{provider}/callback`, `/oauth/logout` | `http/auth_routes.rs` | Same paths under `/v1`. `/auth/methods` lists OAuth providers only. |
| `routes/tokens.rs` — refresh with rotation, overlap grace, reuse detection | `http/auth_routes.rs` + `auth/service.rs` | Minus provider validation and legacy blob back-fill. |
| `db/auth.rs` — `AuthSessionRepository` (`create`, `get`, `touch`, `rotate_tokens`, `set_current_refresh_token`, `revoke_auth_session`, `is_refresh_token_revoked`, `is_previous_refresh_token_within_grace`), `MAX_SESSION_INACTIVITY_DURATION` | `adapters/postgres/auth.rs` | Behind `IdentityStore`; sqlx offline data in the session-store workspace. |
| `config.rs` `AuthConfig` (`VIBEKANBAN_REMOTE_JWT_SECRET` validation, provider pairs, `REFRESH_TOKEN_OVERLAP_SECS` 0–300 default 60) | `config.rs` | Renamed to `SESSION_STORE_*`; `_FILE` variants; new vars in tokens.md. |

## Drop

| Item | Why |
| --- | --- |
| `auth/local.rs`, `/auth/local/login`, `SELF_HOST_LOCAL_AUTH_*` | No password login (AD-16 lists OAuth only). |
| `auth/oauth_token_validator.rs`, `encrypt_provider_tokens` / `decrypt_provider_tokens`, AES-GCM key derivation, `oauth_accounts.encrypted_provider_tokens`, `oauth_handoffs.encrypted_provider_tokens` | Session-store never calls provider APIs after login, so it keeps no provider tokens. |
| Legacy `provider_tokens_blob` refresh claim | No legacy tokens exist. |
| `audit` crate events, `configure_user_scope` (Sentry) | DW-11; `tracing` only. |
| Electric, billing, invitations, organization CRUD routes, `/profile` | AD-1. `/v1/me` replaces `/profile`. |
| Fallback "log and allow" for unknown `return_to` hosts | Tightened allow-list. |
| `aud = "access"` / `"refresh"` literal audiences | Replaced by resource URIs. |
