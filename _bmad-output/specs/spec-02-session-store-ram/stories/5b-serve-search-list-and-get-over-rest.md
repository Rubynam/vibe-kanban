---
title: 'Serve search, list and get over REST'
type: 'feature'
created: '2026-12-08'
status: 'done'
baseline_commit: '9b92ea254a6595d46c58484f0d5cc38790cb07ba'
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

## Decisions

Approved by the user on 2026-12-08:

1. **Routes:** `POST …/sessions/search` with a JSON body, `GET …/sessions?status=idle,failed&…`, `GET …/sessions/{id}`. Query text stays out of URLs, so out of proxy access logs.
2. **A `related` route:** `GET …/sessions/{id}/related`, a thin route over what 5a builds.
3. **Turn text in get:** 300-character snippets, as in MCP.

## Code Map

- `src/mcp/{dto,map,cursor,server}.rs` -- argument parsing, limits, output types and cursors to move. The tool envelope and rmcp types stay. `tests/mcp_contract.rs` must keep passing.
- `src/auth/{context,extract}.rs` -- reuse `AuthContext::narrow`, `Authed<SessionsRead>`.
- `src/http/mod.rs` -- `org_routes`, `stamp_revision`; both stay as they are.
- `src/error.rs` -- `ApiError.field` is `&'static str`; unknown argument names are runtime strings.
- `src/state.rs`, `src/lib.rs::in_memory_state` -- wiring. `AppState::new` is also called by the test harnesses.
- `tests/{auth_contract,ingest_contract}.rs`, `tests/integration_test/` -- harnesses to extend.

## Tasks & Acceptance

**Execution:**
- [x] `src/session_api/`, `src/mcp/` -- move arguments, limits, cursors and response bodies; `mcp/` calls the new module -- one read surface.
- [x] `src/error.rs` -- `QueryError` to `ApiError`.
- [x] `src/http/sessions.rs`, `src/http/mod.rs` -- the routes.
- [x] `src/state.rs`, `src/lib.rs` -- wire `Search` in.
- [x] `tests/search_contract.rs`, `tests/integration_test/` -- every matrix row over HTTP, and the criteria below.

**Acceptance Criteria:**
- Given a store that commits a write right after a read took its data, when that read is answered, then `X-Store-Revision` is the one from before the write (V9 of story 4).
- Given the same arguments, when called over REST and through `mcp::router` on the same `Search`, then the bodies are equal.
- Given captured `trace` logs of every read route, when searched, then they hold no query, session text or bearer.

## Implementation Notes

- `session_api` also holds the cursor code, so a cursor from REST works in MCP and the other way round.
- `score` is now an `f64` in the response body. As an `f32`, serde_json wrote different digits for REST and MCP. MCP output is unchanged.
- Checked on the real binary, on a free port, with throwaway tokens: ingest, search, list, get, related, a bad limit, a local-server token, and get after a delete. Its `trace` log held no session text, query or token.

## Spec Change Log

## Review Triage Log

B = Blind Hunter, E = Edge Case Hunter, V = Verification Gap. Run on 2026-12-08.

| # | Finding | Verdict | Route | Evidence |
|---|---------|---------|-------|----------|
| B1 | `?session_id=` is told "must be given only once" | false | reject | True as written: the path already gives it. |
| B2 | MCP wording reaches REST ("this tool", "an array") | low | reject | `error.field` is right. Other wording would change the MCP tools, which the frozen block forbids. |
| B3 | `unavailable` has another message than in MCP | low | reject | Code and status match. The in-memory store never returns it, and `ApiError` has one message for all routes. |
| B4 | The test for hidden sources does not look at the body | low | patch | It now does. |
| B5 | No store failure over HTTP | low | reject | The mapping has a unit test. Same as V10 of story 4: wait for an adapter that can fail. |
| B6 | The log test has no cursor from a URL | medium | patch | A list cursor is now used and searched for, and every status is asserted. |
| B7 | A repeated JSON key is accepted | low | reject | Usual JSON behaviour, the same as in `/mcp` and the other routes. |
| B8 | No `Cache-Control` | medium | patch | `no-store`, as on the auth routes: a browser may otherwise write session text to disk. |
| B9 | A wrong method gets an empty 405 | low | defer | Older than this story and true of every route. Needs an error code that the spine does not list. |
| B10 | Every path rejection is a 404 | low | reject | The other cause is a wrong route definition, which fails every test of the route. |
| B11 | `rest-routes.md` is half updated | low | patch | Updated. |
| B12 | Scores show `f32` digits | low | reject | The schema says only the order has meaning. MCP already returns these digits. |
| B13 | `related` with a foreign project is untested | low | patch | Added. |
| B14 | After a delete only the list is checked | false | reject | `deletes_and_moves_show_in_the_next_read` checks search, list and get. |
| B15 | No TypeScript types | low | defer | Story 8 or 9 is the first TypeScript reader. |
| E1 | Same as B9 | low | defer | See B9. |
| E2 | A bad id with a bad argument is 404, not 400 | low | reject | Both are errors of the caller. |
| E3 | `%FF` as id has another 404 message | low | reject | Not a valid path, so it tells nothing about sessions. |
| E4 | Same as B7 | low | reject | See B7. |
| E5 | Same as B4 | low | patch | See B4. |
| E6 | Same as B3 | low | reject | See B3. |
| V1 | Rate limit on the new routes is untested | medium | patch | `sessions/search` added to the 429 test. |
| V2 | List cursor and `project_id` | medium | patch | Test added. |
| V3 | Length of repeated argument names | low | patch | Test added. |
| V4 | Default limit of `related` | low | patch | Test added for search, list and related. |

## Design Notes

Routes, argument handling and the error table are in `crates/session-store/docs/story-5-search/rest-routes.md`.

```json
POST /v1/orgs/{org_id}/sessions/search
{"query":"lỗi đăng nhập","status":["idle"],"limit":5}
→ {"items":[{"session_id":"…","status":"idle","score":0.0164,"matched_keywords":["lỗi","nhập"],"snippet":"…"}],"next_cursor":null}
```

## Verification

**Commands:**
- `cargo test --manifest-path crates/session-store/Cargo.toml` -- expected: all pass; `two_boots_have_different_instance_ids` is known to be flaky.
- `cargo clippy --manifest-path crates/session-store/Cargo.toml --all-targets -- -D warnings` -- expected: no warnings.
- `cargo fmt --manifest-path crates/session-store/Cargo.toml -- --check` and `pnpm run format` -- expected: clean.

**Manual checks:**
- Run the binary on a free port (not 8090) with throwaway config outside git. Ingest events with curl, then search, list and get them back.
