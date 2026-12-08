# Auth errors (spec 04)

Envelope: `{ "error": { "code", "message" } }` (spine). Codes come from the spine and spec 03 sets only; this spec adds none. `message` is one fixed English sentence per row; it never contains a token, another org's id, or whether an org exists.

## 401 vs 403

- **401 `unauthenticated`:** we cannot trust who you are — no bearer, bad or expired or revoked credential, wrong audience or kind, or the thing the credential hangs off is gone (session, org, parent token).
- **403 `forbidden_scope`:** we know who you are and you may not do this — missing scope, path org you are not in, project outside your scope.

## Mapping

| `AuthError` | HTTP | `WWW-Authenticate` | code |
| --- | --- | --- | --- |
| `Missing` | 401 | `Bearer realm="session-store"` | `unauthenticated` |
| `InvalidToken(r)` | 401 | `Bearer realm="session-store", error="invalid_token", error_description="<r>"` | `unauthenticated` |
| `InsufficientScope{required}` | 403 | `Bearer error="insufficient_scope", scope="<required>"` | `forbidden_scope` |
| `ForbiddenOrg` | 403 | `Bearer error="insufficient_scope"` | `forbidden_scope` |
| `Unavailable` | 503 | — | `unavailable` |

`<r>` ∈ `bad_signature`, `wrong_kind`, `wrong_audience`, `expired`, `ttl_too_long`, `bad_claims`, `revoked`, `session_gone`, `org_gone`, `handoff_invalid` (snake_case of `InvalidReason`).

No `resource_metadata` parameter is ever emitted (RFC 9728 deferred).

## Non-`AuthError` cases on auth endpoints

| Case | HTTP | code |
| --- | --- | --- |
| Unknown or unconfigured provider | 404 | `not_found` |
| Bad `return_to`, bad `app_challenge`, invalid token-create body | 400 | `invalid_argument` (+ `field`) |
| Token id not visible to caller; agent token for unknown/out-of-org session | 404 | `not_found` |
| Rate limit | 429 + `Retry-After` | `rate_limited` |
| Body > 1 MiB | 413 | `payload_too_large` |
| Browser-facing handoff failure (`start`, `callback`) | 302 to `return_to?error=<code>` | — (`expired`, `invalid_state`, `access_denied`, `provider_error`) |

## Reason precedence (first failing check wins)

`Missing` → `bad_signature` (alg, kid, signature) → `wrong_audience` → `wrong_kind` → `expired` → `ttl_too_long` → `bad_claims` → store reads: `revoked` (auth session / `sst_` / parent) → `org_gone` → `session_gone` → org and scope checks (403).

## Spec 03 deltas

- Same codes and headers as spec 03 auth.md/errors.md. Additions: `ForbiddenOrg` (REST only; `/mcp` has no path org), `handoff_invalid` (redeem only).
- Spec 03 lists `kind` before `aud`; this order puts `aud` first. Spec 03's tests are unaffected.
- Story-1 branch `ApiError::Unauthorized` emits `unauthorized`; it must emit `unauthenticated` (open question in SPEC.md).
