---
id: SPEC-04-authenticator
binds: [AD-16, AD-15, AD-17, AD-1]
companions:
  - tokens.md
  - endpoints.md
  - revocation.md
  - interfaces.md
  - errors.md
  - porting.md
  - ram-mode.md
  - contract-tests.md
  - ../../architecture/architecture-vibe-kanban-2026-11-24/ARCHITECTURE-SPINE.md
  - ../spec-03-mcp-endpoint/SPEC.md
  - ../../../specs/spec-02-session-store-ram/ad-disposition.md
sources: []   # crates/remote auth code is port input, not absorbed; porting.md names each file
---

> **Canonical contract.** This SPEC and the files in `companions:` are the complete, preservation-validated contract for what to build, test, and validate. Source documents listed in frontmatter are for traceability — consult them only if you need narrative rationale or prose color this contract intentionally omits.

# Spec 04 — session-store authenticator (AD-16)

## Why

**Mandate + dependency.** AD-16 fixes four credential kinds for `crates/session-store` but not their wire format, checks, endpoints or revocation. Spec 03 (`/mcp`) and spec 02 (RAM variant, stories on branches) both depend on that contract and each wrote a partial version. This spec is the **single source** for authentication and authorization: spec 03's `auth.md` defers to it, and spec 02's RAM mode is defined here as an adapter choice, not a separate design. It also decides what is ported from `crates/remote/src/auth` and what is dropped with VK Cloud.

## Capabilities

- **CAP-1**
  - **intent:** A user can sign in with GitHub or Google through the handoff flow ported from `crates/remote`, and receive access + refresh JWTs signed by session-store.
  - **success:** CT-H-01..08 pass: init → start → callback → redeem yields tokens whose claims match tokens.md; a bad `app_verifier`, an expired handoff, a reused `app_code` or a `return_to` outside the allow-list fail.
- **CAP-2**
  - **intent:** A user can refresh and log out; a replayed refresh token revokes its auth session.
  - **success:** CT-R-01..06 pass: rotation, overlap grace, reuse → session revoked → next access request 401 `revoked`.
- **CAP-3**
  - **intent:** A user names the org in the path, and gets exactly the rights their current membership gives in that org.
  - **success:** CT-O-01..05 pass: non-member → 403; a demoted admin loses `admin:reindex` on the next request; a non-admin calling reindex → 403.
- **CAP-4**
  - **intent:** A member can create, list and revoke `local_server` and `personal` `sst_` tokens in their org.
  - **success:** CT-T-01..08 pass: plaintext is returned once and never again; only the hash is stored; a revoked token gets 401 on its next request.
- **CAP-5**
  - **intent:** The local server can mint a short-lived agent JWT for one coding-agent session it owns the org of.
  - **success:** CT-AG-01..06 pass: TTL ≤ 900 s; claims match tokens.md; the agent reads only the session's current project; a user JWT or personal token cannot mint.
- **CAP-6**
  - **intent:** Every `/v1` and `/mcp` request is turned into one `AuthContext` (or one error) by a single `Authenticator`, with every check run on every request.
  - **success:** The scope matrix in endpoints.md is covered by CT-M-* rows; spec 03 CT-A-* pass unchanged against this implementation.
- **CAP-7**
  - **intent:** Revoking any credential takes effect on the next request of everything derived from it.
  - **success:** CT-V-01..06 pass: `sst_` revoke → its agent JWTs 401; logout → access JWT 401; member removal → their `sst_` and agent JWTs 401; key change → all JWTs 401, `sst_` unaffected.
- **CAP-8**
  - **intent:** The same auth code runs over Postgres (spine) or in-memory/static adapters (spec 02 RAM mode), chosen at boot.
  - **success:** The shared contract suite runs against both adapter sets; rows marked *PG only* in contract-tests.md are skipped in RAM mode, and every other row passes in both.

## Constraints

- **Scope comes from token or path (AD-16).** `org_id`, project scope and scopes are never read from a body, query or tool argument. Arguments can only narrow (`AuthContext::narrow`, interfaces.md).
- **Kind fixes scopes.** A token's scopes are derived from its kind (tokens.md), never stored or requested. User scopes are derived from the current `organization_member.role` on each request.
- **Audience routing.** User JWT: `/v1` only. Agent JWT: `/mcp` only. `sst_`: both; scopes decide. Enforced by `aud` (tokens.md).
- **Agent tokens are project-bound.** Scope = the session's *current* project, re-read per request; never org-wide. This settles spec 03's open question: AD-16's re-read rule only has effect under project binding.
- **Resource audiences.** Every JWT carries `iss` and a resource `aud` (`<public>/v1`, `<public>/v1/tokens/refresh`, `<public>/mcp`). This settles spec 03's `aud` question; it is additive to AD-16's claim list.
- **No auth caching.** Signature checks are local; every revocation, membership, role, token-row and session-project fact is read from the store on each request.
- **Agent TTL.** `exp − iat ≤ 900 s` is checked on verify. `SESSION_STORE_AGENT_TOKEN_TTL_SECS` > 900 is fatal at startup.
- **One algorithm, one key.** HS256 only (`alg` pinned on decode); one active key, so rotating it invalidates all JWTs (spine Secrets row). `kid` is emitted so a verify-only previous key can be added later.
- **No existence oracle.** Other-org paths, unknown orgs and non-membership give one identical 403; out-of-scope session ids give the same 404 as unknown ones.
- **One port.** HTTP and MCP layers depend only on `Authenticator` and `AuthContext`. Storage sits behind `IdentityStore`, `TokenStore` and `SessionLocator`, each with `postgres` and `in_memory` adapters (interfaces.md).
- **Never log secrets.** Bearers, `app_code`, `app_verifier`, OAuth codes, client secrets and the signing key are never logged; spans carry `org_id`, `request_id`, principal kind and `jti`/`token_id`.
- **Stack.** jsonwebtoken 10.2.0 (rmcp `auth` feature off), axum 0.8, thiserror 2, sqlx 0.8.6; env prefix `SESSION_STORE_`, empty = unset; secrets also readable from `<VAR>_FILE`.

## Non-goals

- MCP OAuth discovery: no RFC 9728 metadata, no `resource_metadata`, no authorization-server role (spine Deferred; spec 03 deviation stands).
- Org onboarding, invitations, role changes or member removal endpoints (spine Deferred). Only the cascade rule for removal is specified.
- Local password login, provider-token storage and provider-token re-validation on refresh (dropped from `crates/remote`, porting.md).
- Per-agent-token revocation; agent JWTs die through their parent, their session, or key rotation.
- A durable audit log (DW-11).
- Asymmetric signing, JWKS, or third-party token verification.

## Success signal

- A user signs in through the local server, creates a `local_server` token, and the local server ingests and mints an agent JWT with it; the agent's `related_sessions {}` returns its own project's sessions. The user revokes the token in one call, and the agent's next MCP call returns `401` with `error_description="revoked"`.
- contract-tests.md passes against the Postgres adapters, and its non-*PG only* rows pass against the in-memory adapters.

## Assumptions

- The local server can deliver a session's `session_upserted` before it asks for that session's agent token (AD-5 per-session serial delivery allows a synchronous first send).
- Spec 02's "in-RAM `parent_jti` denylist" is satisfied by checking the parent's presence in the loaded config: static tokens have no runtime revoke, so a separate denylist would never be written (ram-mode.md).
- Renaming the auth-session claim from `session_id` to `sid` costs nothing, since no session-store token exists yet.

## Open Questions

- **Long agent turns.** A turn can outlive 900 s, but an agent's MCP config is fixed at spawn. Rec: the local server mints a token per spawned process (each follow-up turn) and, for long turns, supplies the bearer through a loopback header helper that re-mints. Needs a local-server seam decision.
- **Key-rotation overlap.** Add verify-only `SESSION_STORE_JWT_SECRET_PREVIOUS`? It would change the spine's "rotation invalidates JWTs" consequence. Rec: not now.
- **RAM-mode logout on restart.** Auth sessions live in RAM, so a store restart makes every refresh fail and users sign in again. Spec 02 calls user JWTs "stateless". Rec: accept under DW-10; keep the session check for port parity.
- **Who mints `local_server` tokens.** Any member, or admins only (the token writes org-wide)? Rec: any member; owner or admin revokes.
- **Conflict — local login flow.** The scope-cut spec (CAP-8 / constraints) says the local app has no user login flow and takes a pasted `sst_`; spec 02 says the local server runs the OAuth handoff. Spec 04 supports both (pasted `sst_`, or minted after login). Which is the spine-mode default?
- **Conflict — error code.** Story-1 branch `error.rs` emits `unauthorized`; spec 03 and this spec use `unauthenticated`. Rec: rename in code.
- **Spine follow-up.** AD-16's claim list omits `iss`, `aud`, `jti`, `kind`; spec 04 adds them (spec 03 needs `aud` for RFC 8707). Spine owner to confirm.
- **Membership management.** No API for invite, role change or removal. Rec: operator SQL or seed until a spec covers onboarding.
