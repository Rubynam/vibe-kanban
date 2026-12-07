# Endpoints and scope matrix (spec 04)

Paths keep `crates/remote`'s where they exist, so the local-server client ports unchanged. All bodies are JSON and reject unknown fields (400 `invalid_argument`); errors use the spine envelope (errors.md).

## Handoff (public, no bearer)

| Method + path | Request | Response |
| --- | --- | --- |
| `GET /v1/auth/methods` | — | `200 {"providers":["github","google"]}` (configured ones only; no `local`). |
| `POST /v1/oauth/web/init` | `{provider, return_to, app_challenge}`; `app_challenge` = 64 hex chars = SHA-256 hex of the client's `app_verifier` | `200 {handoff_id, authorize_url, expires_at}`. Unknown provider → 404 `not_found`; bad `return_to` or challenge → 400 `invalid_argument`. |
| `GET /v1/oauth/{provider}/start?handoff_id=` | — | `302` to the provider. Expired or non-pending handoff → 302 to `return_to?error=expired|invalid_state`. |
| `GET /v1/oauth/{provider}/callback?state&code&error` | provider redirect | `302` to `return_to?handoff_id=…&app_code=…`, or `return_to?error=<code>`. |
| `POST /v1/oauth/web/redeem` | `{handoff_id, app_code, app_verifier}` | `200 {access_token, refresh_token, user_id, email}`. Any mismatch, reuse or expiry → 401 `unauthenticated`, reason `handoff_invalid`. |

Rules ported from `OAuthHandoffService` (porting.md): 48-char `state` and `app_code`; handoff TTL 10 min; `app_code` stored as SHA-256, compared in constant time; `redeem` is single-use (`ensure_redeemable` → `mark_redeemed`); redirect URI = `<public>/v1/oauth/{provider}/callback`.

- **`return_to` allow-list:** `http` on `127.0.0.1`, `localhost` or `[::1]` (the local server), or the exact origin of `SESSION_STORE_WEB_UI_ORIGIN`. Nothing else; `crates/remote`'s "log and allow" fallback is dropped.
- **Callback on success:** upsert the user by (`provider`, provider user id); in Postgres mode ensure a personal org with the user as `admin`; create an `auth_session`.

## User session

| Method + path | Bearer | Behaviour |
| --- | --- | --- |
| `POST /v1/tokens/refresh` | none; body `{refresh_token}` | Ported rotation (revocation.md §Refresh). `200 {access_token, refresh_token}`. |
| `POST /v1/oauth/logout` | user access JWT | Revokes the `auth_session` and its refresh lineage. `204`. |
| `GET /v1/me` | user access JWT | `200 {user:{id,email,username}, memberships:[{org_id, org_name, role}]}`. |

## Token management (`tokens:manage`, user JWT)

| Method + path | Request | Response / rules |
| --- | --- | --- |
| `POST /v1/orgs/{org_id}/tokens` | `{kind:"local_server"\|"personal", name (1–100 chars), all_projects?: bool, project_ids?: [uuid] (≤ 100), expires_at?: RFC 3339}` | `201 {id, kind, name, prefix, token, all_projects, project_ids, expires_at, created_at}`; `token` appears only here. |
| `GET /v1/orgs/{org_id}/tokens` | — | `200 {items:[…same without token, plus last_used_at, created_by]}`. Members see their own; admins see all in the org. Revoked tokens are excluded. |
| `DELETE /v1/orgs/{org_id}/tokens/{token_id}` | — | `204`. Creator or org admin only. Already revoked → `204`. Not visible to caller → 404 `not_found`. |

Validation (400 `invalid_argument`, with `field`):
- `local_server`: `all_projects` and `project_ids` must be absent; it is always org-wide.
- `personal`: exactly one of `all_projects: true` or a non-empty `project_ids`; every id must be a project of `org_id`.
- `expires_at` must be in the future.

## Agent token issuance (`tokens:agent`, local-server `sst_`)

`POST /v1/orgs/{org_id}/tokens/agent` with `{session_id}`

1. The caller's `AuthContext` must be `Principal::ApiToken{kind: LocalServer}` for `org_id` (else 403 `forbidden_scope`).
2. `SessionLocator::current_project(org_id, session_id)`; missing, other org or past retention → 404 `not_found` ("session not found").
3. Sign an agent JWT (tokens.md) with `parent_jti` = caller's `api_token.id`, `project_id` = the project from step 2.
4. `201 {token, jti, expires_at}`. Nothing is persisted.

No body field can set org, project, scope or TTL.

## Scope matrix

`—` = not accepted (401 `wrong_audience` for JWTs). `403` = accepted kind, missing scope or wrong org.

| Endpoint | Required scope | User JWT | Local `sst_` | Personal `sst_` | Agent JWT |
| --- | --- | --- | --- | --- | --- |
| `POST /v1/orgs/{org}/events` | `sessions:write` | 403 | ✓ | 403 | — |
| `/v1/orgs/{org}/sessions…` reads (search, list, get, related; paths owned by the REST spec) | `sessions:read` | ✓ (`All`) | 403 | ✓ (allowlist) | — |
| `POST /v1/orgs/{org}/admin/reindex` (*PG only*) | `admin:reindex` | ✓ if admin, else 403 | 403 | 403 | — |
| `POST/GET/DELETE /v1/orgs/{org}/tokens…` | `tokens:manage` | ✓ | 403 | 403 | — |
| `POST /v1/orgs/{org}/tokens/agent` | `tokens:agent` | 403 | ✓ | 403 | — |
| `GET /v1/me`, `POST /v1/oauth/logout` | valid user JWT | ✓ | 403 | 403 | — |
| `/mcp` (all methods) | `sessions:read` | — | 403 | ✓ (allowlist) | ✓ (session's project) |
| `/healthz`, `/readyz`, handoff, refresh | none | | | | |
| `/metrics` | none; must not be exposed by the reverse proxy | | | | |

Org rule for every `/v1/orgs/{org_id}/…` row:
- **User JWT:** `organization_member(org_id, user_id)` must exist → else 403 `forbidden_scope`.
- **`sst_`:** token `org_id` = path `org_id` → else 403 `forbidden_scope`.
- The 403 message is the same fixed string whether or not the org exists.

Project rule for reads: `effective = ctx.projects ∩ requested`. A requested project outside → 403 `forbidden_scope`; a session id outside → 404 `not_found` (spec 03 rule, applied to REST too).
