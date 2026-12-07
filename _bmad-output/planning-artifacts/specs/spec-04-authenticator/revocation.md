# Revocation model (spec 04)

Nothing is cached. Each row says what the authenticator reads on the next request.

## Cascade

```mermaid
flowchart TD
  KEY[Signing key replaced] --> UJ[User access + refresh JWTs]
  KEY --> AJ[Agent JWTs]
  AS[auth_session revoked: logout / reuse / inactivity] --> UJ
  MEM[Member removed from org] --> UJ_ORG[User JWT access to that org]
  MEM --> SST[Their sst_ tokens in that org revoked]
  SST --> AJ
  REV[sst_ revoked / expired] --> AJ
  SES[Session deleted or past retention] --> AJ
  ORG[Org deleted] --> ALL[All tokens of the org]
```

| Trigger | Effect | Checked by |
| --- | --- | --- |
| Signing key replaced | Every JWT → `bad_signature` | `kid` + signature |
| Logout, refresh reuse, or inactivity > `MAX_SESSION_INACTIVITY` (365 d, ported) | `auth_session.revoked_at` set; its access JWTs → `revoked`; its refresh JWTs rejected | `IdentityStore::auth_session` on every user request |
| `DELETE …/tokens/{id}` or `expires_at` passed | `sst_` → `revoked` / `expired` | `TokenStore::api_token_by_hash` |
| Parent `sst_` revoked, expired, or org mismatch | Every agent JWT with that `parent_jti` → `revoked` | `TokenStore::api_token_by_id(parent_jti)` on every agent request |
| Member removed | User JWT → 403 on that org; every `sst_` the user created in that org gets `revoked_at` in the same transaction | `IdentityStore::membership`; removal path (no endpoint in this spec) |
| Role demoted from `admin` | `admin:reindex` gone on the next request | `IdentityStore::membership` |
| `session_deleted`, retention | Agent JWT for that session → `session_gone` | `SessionLocator::current_project` |
| `session_moved` | Agent scope follows to the new project | `SessionLocator::current_project` |
| `project_deleted` | Project removed from every `personal` allowlist; an emptied allowlist matches nothing, never `All` | `TokenStore` adapter in the delete cascade (AD-18) |
| Org deleted | All `api_token`, memberships, sessions gone (AD-18 cascade) → `org_gone` / `revoked` | `TokenStore`, `SessionLocator` |

## Refresh (ported from `crates/remote/src/routes/tokens.rs` + `db/auth.rs`)

1. Decode the refresh JWT (`kind=refresh`, refresh `aud`). Expired → 401 `expired`; otherwise invalid → 401 `bad_signature`/`bad_claims`.
2. Load `auth_session(sid)`. Missing or `revoked_at` set → 401 `revoked`.
3. `jti` = current refresh id → rotate: new id, previous id kept with `grace_expires_at = now + OVERLAP_SECS`, old id recorded in `revoked_refresh_tokens`.
4. `jti` = previous id within grace → reissue the **current** pair, no rotation (concurrent-refresh tolerance).
5. Any other `jti` (revoked or stale) → revoke the whole `auth_session` (reuse detection) → 401 `revoked`.
6. A rotation that loses a race re-reads the session and applies step 4 or 5.

Dropped from the port: provider-token re-validation on refresh, legacy `provider_tokens_blob` back-fill.

## Rate limit and abuse

- The per-token limiter keys on SHA-256 of the bearer and runs before auth (spec 03). Unauthenticated handoff and refresh endpoints are limited per client IP.
- Failed `sst_` lookups do no extra work beyond one indexed hash lookup.
