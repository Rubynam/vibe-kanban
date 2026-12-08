---
title: 'Serve search, list and get over REST'
type: 'feature'
created: '2026-12-08'
status: 'draft'
route: 'dispatch'
review_loop_iteration: 0
context:
  - '{project-root}/_bmad-output/specs/spec-02-session-store-ram/ad-disposition.md'
  - '{project-root}/crates/session-store/docs/story-5-search/rest-routes.md'
---

<frozen-after-approval reason="human-owned intent — do not modify unless human renegotiates">

## Intent

**Problem:** `Search` (5a) answers queries in core, but no route calls it, so the local server's proxy (story 8) and the Web UI (9) still cannot read sessions.

**Approach:** Add read routes under `/v1/orgs/{org_id}/sessions`. Argument checks, cursors, snippets and response bodies move out of `mcp/` into one `session_api` module that REST and MCP both use. This is part 2 of story 5 and needs 5a.

## Boundaries & Constraints

**Always:**
- Every read route goes through `org_routes` and requires `sessions:read`. Org and projects come from `AuthContext::narrow`; unknown arguments, `org_id` included, are a 400.
- Limits are those of spec 03: `limit` 1–20 (default 10), `turns_limit` 1–20 (default 5), `query` 1–500 characters. Nothing is clamped.
- `X-Store-Revision` on a read is the revision from before the data was read.
- Session text, names, queries and cursors are never logged.

**Never:**
- No ranking or filtering in `http/` or `session_api`; that is `Search`.
- No change to the behaviour of the MCP tools, no `/mcp` mount (story 7), no `/metrics` (6), no client or cache code (8, 9).

## I/O & Edge-Case Matrix

| Scenario | Input / State | Expected Output / Behavior | Error Handling |
|----------|--------------|---------------------------|----------------|
| Read back | events ingested over HTTP | search, list and get return them | N/A |
| Next page | `next_cursor` with the same arguments | following results; `limit` may differ | N/A |
| Unknown session | random, other org or out of scope | identical responses | 404 `not_found` |
| Project outside scope | allowlist miss, or not in the org | same response whether or not it exists | 403 `forbidden_scope` |
| Wrong caller | local-server token / another org's token | nothing read | 403 `forbidden_scope` |
| Agent JWT | any `/v1` read | nothing read | 401 `unauthorized`, reason `wrong_audience` |
| Bad argument | limit 0 or 21, blank query, bad status, foreign or altered cursor | `error.field` names it | 400 `invalid_argument` |

</frozen-after-approval>

## Open Questions

1. **Routes.** No spec defines them; spec 04 fixes only the prefix `/v1/orgs/{org}/sessions…`.
   - A (recommended): `POST …/sessions/search` with a JSON body, `GET …/sessions?status=idle,failed&…`, `GET …/sessions/{id}`. Query text stays out of URLs, so out of proxy access logs.
   - B: `GET …/sessions/search?query=…`. Easier to try by hand, but every proxy that logs URLs logs the query.
2. **A `related` route.** The story names search, list and get. Spec 04's scope matrix also lists `related`, and CAP-4 compares each MCP tool with "the matching REST call".
   - A (recommended): also add `GET …/sessions/{id}/related`, a thin route over what 5a builds.
   - B: leave it out. Story 7 can then compare `related_sessions` only with the trait.
3. **Turn text in get.** Spec 03 bans full turn text for MCP only.
   - A (recommended): 300-character snippets, as in MCP. This fits CAP-4 and the 2 MiB tab cache.
   - B: full prompt and summary. The Web UI could show whole turns from other machines, at the cost of large responses and a second response shape.

## Code Map

- `src/mcp/{dto,map,cursor,server}.rs` -- argument parsing, limits, output types and cursors to move. The tool envelope and rmcp types stay. `tests/mcp_contract.rs` must keep passing.
- `src/auth/{context,extract}.rs` -- reuse `AuthContext::narrow`, `Authed<SessionsRead>`.
- `src/http/mod.rs` -- `org_routes`, `stamp_revision`; both stay as they are.
- `src/error.rs` -- `ApiError.field` is `&'static str`; unknown argument names are runtime strings.
- `src/state.rs`, `src/lib.rs::in_memory_state` -- wiring. `AppState::new` is also called by the test harnesses.
- `tests/{auth_contract,ingest_contract}.rs`, `tests/integration_test/` -- harnesses to extend.

## Tasks & Acceptance

**Execution:**
- [ ] `src/session_api/`, `src/mcp/` -- move arguments, limits, cursors and response bodies; `mcp/` calls the new module -- one read surface.
- [ ] `src/error.rs` -- `QueryError` to `ApiError`.
- [ ] `src/http/sessions.rs`, `src/http/mod.rs` -- the routes.
- [ ] `src/state.rs`, `src/lib.rs` -- wire `Search` in.
- [ ] `tests/search_contract.rs`, `tests/integration_test/` -- every matrix row over HTTP, and the criteria below.

**Acceptance Criteria:**
- Given a store that commits a write right after a read took its data, when that read is answered, then `X-Store-Revision` is the one from before the write (V9 of story 4).
- Given the same arguments, when called over REST and through `mcp::router` on the same `Search`, then the bodies are equal.
- Given captured `trace` logs of every read route, when searched, then they hold no query, session text or bearer.

## Implementation Notes

## Spec Change Log

## Review Triage Log

## Design Notes

Routes, argument handling and the error table are in `crates/session-store/docs/story-5-search/rest-routes.md`.

```json
POST /v1/orgs/{org_id}/sessions/search
{"query":"lỗi đăng nhập","status":["idle"],"limit":5}
→ {"items":[{"session_id":"…","status":"idle","score":0.0219,"matched_keywords":["lỗi","nhập"],"snippet":"…"}],"next_cursor":null}
```

## Verification

**Commands:**
- `cargo test --manifest-path crates/session-store/Cargo.toml` -- expected: all pass; `two_boots_have_different_instance_ids` is known to be flaky.
- `cargo clippy --manifest-path crates/session-store/Cargo.toml --all-targets -- -D warnings` -- expected: no warnings.
- `cargo fmt --manifest-path crates/session-store/Cargo.toml -- --check` and `pnpm run format` -- expected: clean.

**Manual checks:**
- Run the binary on a free port (not 8090) with throwaway config outside git. Ingest events with curl, then search, list and get them back.
