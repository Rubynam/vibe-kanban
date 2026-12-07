# Spec 02 RAM mode — which parts of spec 04 it uses

Spec 02 marks AD-16 **Simplified** (`ad-disposition.md`). Here that simplification is an adapter set behind the same ports; `AuthService`, `JwtService`, handoff logic, middleware, extractors and errors are identical in both modes.

## Adapter wiring

| Port | Spine (Postgres) | Spec 02 (RAM) |
| --- | --- | --- |
| `IdentityStore` | `PgIdentityStore` | `MemIdentityStore`: handoffs, users, auth sessions, refresh lineage in RAM; orgs and members from `SESSION_STORE_CONFIG` |
| `TokenStore` | `PgTokenStore` | `StaticTokenStore`: `[[tokens]]` from `SESSION_STORE_CONFIG` |
| `SessionLocator` | Postgres `RecordStore` | `InMemoryRecordStore` |

## Feature table

| Spec 04 part | RAM mode | Note / DW |
| --- | --- | --- |
| OAuth handoff (CAP-1) | **Used** | State in RAM; a restart mid-login fails that login. |
| User access/refresh JWTs, rotation, reuse detection, logout (CAP-2) | **Used, not durable** | Lost on restart, so every user signs in again (DW-10; open question). |
| Membership + role per request (CAP-3) | **Used** | `[[members]]` keyed by (`provider`, `provider_user_id`). A signed-in identity with no member row gets 403 on every org path. |
| User id | **Derived** | `UUIDv5(NAMESPACE_URL, "<provider>:<provider_user_id>")`, so ids survive restarts. |
| Personal org on first login | **Off** | `ensure_personal_org` is a no-op; orgs are static (DW-12). |
| Token-management endpoints (CAP-4) | **Not mounted** → 404 | `create`/`revoke` return `Unsupported`; tokens are edited in config + restart (DW-09). |
| `sst_` verification | **Used** | Same SHA-256 hex as tokens.md; config `id` is `api_token.id`; `kind`, `all_projects`, `project_ids` map 1:1. No `expires_at`, `last_used_at`, `created_by`. |
| Agent issuance + checks (CAP-5) | **Used** | `parent_jti` = config token id; "revoked" = id absent from the loaded config. Spec 02's in-RAM denylist is this check (DW-08). |
| `admin:reindex` | **Absent** | Spec 02 has no indexer; route not mounted. Scope still derived for admins. |
| Revocation cascade (CAP-7) | **Partial** | Key change, session delete/move, config removal + restart work. Logout/reuse work until restart. Member removal = config edit + restart. |
| Rate limit, errors, logging | **Used** | Identical. |

## What spec 02 stories adopt

- Story 3 implements `auth/` per interfaces.md with the in-memory adapters, so the Postgres adapters later drop in without touching `http/`, `mcp/` or `AuthService`.
- `config_file.rs` (`TokenConfig`, `MemberConfig`, `TokenKind`) on the story-1/2 branch already matches the `StaticTokenStore` / `MemIdentityStore` inputs; `TokenKind` maps to `ApiTokenKind`.
- Story-1 `ApiError::Unauthorized` code `unauthorized` → `unauthenticated` (errors.md).
- New env vars from tokens.md (`SESSION_STORE_PUBLIC_URL`, `SESSION_STORE_JWT_SECRET`, provider pairs, TTLs) apply in RAM mode too.
