# Tokens — formats, claims, signing (spec 04)

## Kinds

| Kind | Wire form | Lifetime | Scopes (derived, never stored) | Project scope | Accepted on |
| --- | --- | --- | --- | --- | --- |
| User access | JWT, `kind=user` | `SESSION_STORE_ACCESS_TOKEN_TTL_SECS`, default 120 | per request from role: `sessions:read`, `tokens:manage`; + `admin:reindex` if role = `admin` | `All` in the path org | `/v1` |
| User refresh | JWT, `kind=refresh` | `SESSION_STORE_REFRESH_TOKEN_TTL_DAYS`, default 365 | none (only `POST /v1/tokens/refresh`) | — | refresh endpoint only |
| Local-server API token | `sst_…`, `api_token.kind=local_server` | until revoked, optional `expires_at` | `sessions:write`, `tokens:agent` | `All` (org-wide) | `/v1`, `/mcp` (→ 403) |
| Personal API token | `sst_…`, `api_token.kind=personal` | until revoked, optional `expires_at` | `sessions:read` | `All` if `all_projects`, else `Only(project_ids)` | `/v1`, `/mcp` |
| Agent token | JWT, `kind=agent` | `SESSION_STORE_AGENT_TOKEN_TTL_SECS`, default and max 900 | `sessions:read` | `Only({current project of session_id})` | `/mcp` |

Scope strings on the wire: `sessions:read`, `sessions:write`, `tokens:agent`, `tokens:manage`, `admin:reindex`.

## Bearer dispatch

1. Read only `Authorization: Bearer <v>`. Query-string tokens are never read.
2. `v` starts with `sst_` → API token path. Otherwise → JWT path.
3. JWT path: decode header; `alg ≠ HS256` → `bad_signature`; `kid` ≠ active key id → `bad_signature`. Verify signature, then `aud` against the resource (`/v1` or `/mcp`), then `kind`, then lifetime and claims. (`aud` before `kind` supersedes spec 03 auth.md's step order; the observable result there is unchanged: a user JWT on `/mcp` gets `wrong_audience`.)

## JWT header

`{"alg":"HS256","typ":"JWT","kid":"<first 16 hex chars of SHA-256(raw key bytes)>"}`

## JWT claims

All JWTs: `iss` = `SESSION_STORE_PUBLIC_URL` (no trailing slash), `iat`, `exp` (Unix seconds), `jti` (UUIDv4), `kind`.

| Claim | user | refresh | agent |
| --- | --- | --- | --- |
| `aud` | `<public>/v1` | `<public>/v1/tokens/refresh` | `<public>/mcp` |
| `sub` | user id | user id | session id (string) |
| `sid` | auth session id | auth session id | — |
| `provider` | — | `github` \| `google` | — |
| `org_id` | — | — | org id |
| `project_id` | — | — | session's project at mint time (audit only) |
| `session_id` | — | — | coding-agent session id |
| `parent_jti` | — | — | `api_token.id` of the minting local-server token |
| `scope` | — | — | `"sessions:read"` |

- Required on decode (jsonwebtoken `required_spec_claims`): `exp`, `iat`, `aud`, `iss`, `jti`, `sub`. `nbf` is not used.
- Leeway: 30 s for `exp`. An `iat` more than 30 s in the future → `bad_claims`.
- Agent: `exp − iat > 900` → `ttl_too_long`, even if unexpired. Missing or non-UUID `org_id`, `session_id`, `parent_jti`, `project_id` → `bad_claims`.
- `sid` replaces `crates/remote`'s `session_id` claim so that `session_id` only ever means a coding-agent session.
- `kind` mismatch with the expected kind → `wrong_kind`; wrong `aud` → `wrong_audience`. A user JWT on `/mcp` fails `aud` first and reports `wrong_audience` (spec 03 CT-A rows).

## Signing key

| Var | Rule |
| --- | --- |
| `SESSION_STORE_JWT_SECRET` | Required (or `_FILE`). Standard base64; decoded length ≥ 32 bytes, else fatal at startup. Same decoding as `crates/remote` `EncodingKey::from_base64_secret`. |
| `SESSION_STORE_JWT_SECRET_FILE` | Path to a file holding the same value; trimmed. Setting both is fatal. |

**Rotation:** replace the key and restart. Every user, refresh and agent JWT then fails with `bad_signature`; users sign in again, the local server re-mints agent tokens. `sst_` tokens are unaffected (they are hashed, not signed). A verify-only previous key is an open question.

## sst_ token format

- Plaintext: `sst_` + base64url-no-pad of 32 bytes from the OS CSPRNG (43 chars) → 47 chars total.
- Stored: `token_sha256` = lowercase hex SHA-256 of the full plaintext (same as spec 02 config), unique; `prefix` = first 8 chars after `sst_`, for display.
- Lookup: `token_sha256 = sha256(bearer)`; plaintext is never stored or logged, returned once at creation.
- Active iff the row exists, `revoked_at IS NULL`, `expires_at IS NULL OR expires_at > now()`, and its org exists.
- `last_used_at` is updated at most once per minute per token (*PG only*), best-effort, never failing the request.

## Other env

| Var | Default | Rule |
| --- | --- | --- |
| `SESSION_STORE_PUBLIC_URL` | — (required) | Absolute `https://` URL, or `http://` with a loopback host. Source of `iss`, every `aud`, and OAuth redirect URIs. |
| `SESSION_STORE_ACCESS_TOKEN_TTL_SECS` | 120 | 30–3600. |
| `SESSION_STORE_REFRESH_TOKEN_TTL_DAYS` | 365 | 1–365. |
| `SESSION_STORE_REFRESH_TOKEN_OVERLAP_SECS` | 60 | 0–300 (same bounds as `crates/remote`). |
| `SESSION_STORE_AGENT_TOKEN_TTL_SECS` | 900 | 60–900; > 900 is fatal. |
| `SESSION_STORE_GITHUB_CLIENT_ID` / `_SECRET` (`_SECRET_FILE`) | unset | Both or neither, else fatal. |
| `SESSION_STORE_GOOGLE_CLIENT_ID` / `_SECRET` (`_SECRET_FILE`) | unset | Both or neither, else fatal. |
| `SESSION_STORE_WEB_UI_ORIGIN` | unset | Extra allowed `return_to` origin and the CORS origin (spine Edge row). |

Zero configured providers is legal: login endpoints answer `not_found` for every provider, and only `sst_` and agent tokens work.
