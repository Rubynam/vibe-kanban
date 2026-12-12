---
title: 'Add the Web UI sessionStorage cache'
type: 'feature'
created: '2026-12-11'
status: 'done'
baseline_commit: 'fe90f153c9946b1665c567fbab2c913c42322470'
route: 'dispatch'
review_loop_iteration: 0
context:
  - '/Users/rubynam/Desktop/workspace/vibe-kanban/_bmad-output/specs/spec-02-session-store-ram/browser-session-cache.md'
---

<frozen-after-approval reason="human-owned intent — do not modify unless human renegotiates">

## Intent

**Problem:** CAP-8 needs a per-tab `sessionStorage` cache in front of the Web UI's session-store reads, but nothing exists in `packages/web-core`, the read proxy of story 8b does not exist yet, and no TypeScript types describe the `/v1` responses (B15).

**Approach:** Implement the `ss:v1:*` cache of `browser-session-cache.md` and a small reader that calls a written proxy contract, test both with Vitest against fake storage and a fake fetch, and generate the response types from Rust with ts-rs.

**Decisions (user, 2026-12-11):**
- Option A: build against the proxy contract below; 8b must serve it. No UI calls a route that does not exist.
- Generate the types with ts-rs in this story (closes B15).
- A cached search page also stores `next_cursor`: `{ revision, fetched_at, hits[], next_cursor }`. `browser-session-cache.md` gets the same change later (deferred, docs only).

## Boundaries & Constraints

**Always:**
- Proxy contract: the Web UI calls `/api/session-store` + the session-store path unchanged (`POST …/v1/orgs/{org_id}/sessions/search`, `GET …/sessions`, `GET …/sessions/{id}`, `GET …/sessions/{id}/related`), through `makeLocalApiRequest`. The local server attaches the user token and returns status, body, `X-Store-Instance` and `X-Store-Revision` unchanged. The browser sends no `Authorization` header.
- Cached: search pages and session detail only (the keys the contract lists). List and related are not cached, but their headers still drive instance and revision sync.
- `meta` holds `{ store_instance_id, org_id, user_id, bytes }`. A different org or user than `meta` purges `ss:v1:*` first; `purge()` is exported for logout.
- The latest seen revision lives in tab memory only, starting at 0 after a reload, so a reload shows cached data with no round trip.
- Every storage access sits in try/catch. Any storage error, JSON parse error or wrong value shape purges `ss:v1:*` and turns the cache off until the page reloads; reads then go straight to the network. The UI never fails because of the cache.
- Only typed response data and search state are written. Never a token, credential, `sst_` value or OAuth state.

**Never:** change session-store behaviour; add UI, React hooks or the 8b proxy; remove VK Cloud code; edit `shared/*.ts` by hand; log session text, tokens or snippets (an error name is fine).

## I/O & Edge-Case Matrix

| Scenario | Input / State | Expected Output / Behavior |
|---|---|---|
| Cold search | empty cache | network; page stored with headers' revision; `fromCache: false` |
| Reload | same tab, same args | returned from cache; no request |
| New instance | response `X-Store-Instance` ≠ `meta` | every `ss:v1:*` key purged, then the response stored |
| Stale entry | entry revision < latest seen | cached value returned at once, one background refetch replaces it |
| Deleted | refetch or get answers 404 | `session:{id}` removed and the hit removed from every cached page of the org |
| Missing headers | proxy response lacks either header | data returned, nothing cached |
| Over cap | total > 2 MiB (Σ value UTF-16 length × 2) | oldest `ss:v1:lru` keys evicted until it fits; an entry larger than the cap is not stored |
| Quota / broken | `setItem` throws `QuotaExceededError`, bad JSON, no `sessionStorage` | purge, cache off, call still succeeds |
| Org/user switch | context differs from `meta` | purge before any read |

</frozen-after-approval>

## Code Map

- `packages/web-core/src/shared/lib/localApiTransport.ts` -- `makeLocalApiRequest`, the only transport to use (injectable in tests).
- `packages/web-core/vitest.config.ts` -- aliases; tests run with `npx vitest run` from `packages/web-core`, Node environment, no jsdom. Test files are excluded from `tsc`.
- `crates/session-store/src/session_api/body.rs` -- response DTOs (`SearchSessionsOutput`, `GetSessionOutput`, `ListSessionsOutput`, `RelatedSessionsOutput` and their items). Derive only; no field changes.
- `crates/session-store/src/domain/{status,duration}.rs` -- `SessionStatus`, `DurationBucket` (serde renames like `<1m` must survive in TS).
- `crates/session-store/src/bin/generate_types.rs` -- placeholder bin to fill; mirror `crates/remote/src/bin/generate_types.rs` (`--check` mode, header comment).
- Root `Cargo.toml:39` -- the ts-rs git source and features to copy; session-store is its own workspace with its own lockfile.

## Tasks & Acceptance

**Execution:**
- [x] `crates/session-store/Cargo.toml` -- optional `ts-rs` dependency behind a `ts` feature; bin `required-features = ["ts"]` -- keeps the server build free of ts-rs.
- [x] `crates/session-store/src/session_api/body.rs`, `domain/status.rs`, `domain/duration.rs` -- `#[cfg_attr(feature = "ts", derive(ts_rs::TS))]` on the response types.
- [x] `crates/session-store/src/bin/generate_types.rs` -- write `shared/session-store-types.ts`; `--check` compares.
- [x] `package.json` -- `session-store:generate-types` and `session-store:generate-types:check`.
- [x] `packages/web-core/src/shared/lib/sessionStoreCache.ts` -- the cache: keys, meta, LRU, byte cap, sync rules, failure handling; constructor takes `Storage | null` and the cap.
- [x] `packages/web-core/src/shared/lib/sessionStoreReader.ts` -- `search`, `list`, `get`, `related` over the contract, using the cache; returns `{ data, fromCache, revalidated?: Promise }`; page key hash is cyrb53 of canonical JSON of (query, status sorted, project_id, limit, cursor); get is cached only without `turns_cursor`/`turns_limit`; search state save/load.
- [x] `sessionStoreCache.test.ts`, `sessionStoreReader.test.ts` next to them -- every matrix row, plus a scan that finds no `sst_`, `Bearer` or `token` in stored values and no `Authorization` header on requests.

**Acceptance Criteria:**
- Given the generated file, when `pnpm run session-store:generate-types:check` runs, then it passes and the reader imports its types from `shared/session-store-types`.
- Given a fresh tab, when the same search runs before and after a simulated reload (new cache object, same storage), then the second makes no request.

## Design Notes

Background refetch runs at most once per entry per view, so a revision bump marks everything stale without a refetch storm (DW-23). Two tabs never coordinate: each has its own storage and its own latest revision (non-goal). Byte total is recounted from storage once per page load, then kept in `meta.bytes`.

## Verification

**Commands:**
- `cd packages/web-core && npx vitest run src/shared/lib/sessionStore` -- all pass
- `pnpm run session-store:generate-types:check`, `pnpm run session-store:test`, `cargo clippy --manifest-path crates/session-store/Cargo.toml --features ts --all-targets -- -D warnings` -- pass
- `pnpm run check`, `pnpm run lint` -- pass, except `crates/remote` (needs ssh to a private repo)
- `pnpm run format` -- run last

**Manual checks:**
- In the browser pane, through the local-web Vite dev server, import the module, run it with a fake request function on real `sessionStorage`: reload restores without a request, a new instance purges, filling storage forces `QuotaExceededError` and reads still succeed.

## Implementation Notes

- `meta.bytes` counts entry values only; the cap check adds the size of `meta` (at its widest `bytes`) and of the LRU list, so the whole `ss:v1:*` total stays ≤ cap.
- Nothing is written before a response names the store instance (`meta` needs it). A missing `meta` at load purges any orphan `ss:v1:*` keys.
- "Once per entry per view" is tracked as `key@latestRevision` in tab memory: one background refetch per entry per seen revision.
- `revalidated` never rejects: it resolves to the fresh data, or `null` on a failed refetch or a 404.
- Only a 404 with session-store's `not_found` code means "deleted" (a missing proxy route or an HTML 404 keeps entries). A `not_found` from `related` also removes the source session (rule 4 of `browser-session-cache.md`); a refetched search page answering `not_found` is dropped.
- A response that lands after the shared cache switched org or user (`useContext`) touches nothing: no sync, no write, no removal.
- An empty `status` is the same as none: never sent, hashed as absent. The search body holds only the hashed fields.
- CI: the `backend-session-store-checks` job runs clippy with `--features ts` and the types `--check`; `shared/session-store-types.ts` is in its paths filter.
- `session_api` now also re-exports the item DTOs for the generator bin (no field changes).
- Test fakes live in `sessionStoreTestUtils.ts` (under `tsc`, unused by the app).
- Final verification (2026-12-11, after review pass 1): Vitest 43/43; `session-store:generate-types:check`, clippy with and without `--features ts`, `session-store:test` pass; `pnpm run check` and `pnpm run lint` pass every step except `crates/remote` (ssh to a private repo); i18n check passes; `pnpm run format` run.
- Real browser (Vite dev server, real `sessionStorage`, fake request function): a page reload restored the search state and page with 0 requests and kept `next_cursor`; a new `X-Store-Instance` left only `meta`; storage filled to the byte gave a real `QuotaExceededError`, the cache purged and turned off, and reads kept returning data.

## Spec Change Log

## Review Triage Log

Pass 1 (2026-12-11). Layers: blind (B), edge case (E), verification gap (V).

| # | Finding | Verdict | Evidence | Route |
|---|---|---|---|---|
| B1/E1 | Response landing after an org or user switch is still written | medium | `put*` runs after `await` with no context check; keys are not namespaced by user | patch |
| B2/E2 | Late response from the old instance purges the new cache again | low | Real only for a request in flight across a store restart; fix needs instance ordering state | reject |
| B3 | After a reload, entries are never revalidated | false | The frozen intent chose in-memory latest revision so a reload makes no round trip; any later response raises it | reject |
| B4/E7/E8 | Any 404 is taken as "session deleted" | medium | `send` and `fromCache` never read the error code; a missing 8b route answers 404 | patch |
| B5 | No UI, logout or proxy wiring | false | Intent option A excludes UI and the proxy; `purge()` is exported for 8b | reject |
| B6/V1 | CI never builds the `ts` feature or checks type drift | medium | `backend-session-store-checks` runs clippy and tests without `--features ts`; no generate check | patch |
| B7/E5 | `isSearchState` does not check filter fields | low | Any object passes; direct correction | patch |
| B8 | Cap does not count key lengths | false | The frozen matrix measures values only; keys add ~100 B per entry, far under the ~5 MB quota | reject |
| B9 | A read rewrites the LRU list and a quota error there turns the cache off | low | The rewrite keeps the same length, so a quota error is very unlikely; fix adds branches | reject |
| B10 | `refetched` grows without bound | low | One short string per view per revision; negligible in a tab's life | reject |
| B11 | Request body and page hash use different fields | low | `JSON.stringify(args)` vs a fixed field list; direct correction | patch |
| B12/V3/V4/V5 | Untested: search page 404, related 404, LRU place on edit, unlisted keys first | medium | Read every test: no 404 for search or related, no LRU assertion after `removeSession` or `load` | patch |
| B13 | Diff omits the story and lockfile; ts-rs fork without `rev`; generated file vs Prettier | false | The review diff excluded them on purpose; the fork line is copied from the root workspace and pinned by the lockfile; Prettier formats `packages/*/src` only | reject |
| V2 | Web-core Vitest suites never run in CI | medium | Pre-existing: no test script or CI step for any web-core test | defer |
| V6 | 404 on a stale session removes it twice | low | Harmless double removal | reject |
| E3 | An older-revision refetch can overwrite a newer write | low | Needs two overlapping writes of one key; fix adds a guard | reject |
| E4 | Non-finite `scroll` is saved as null, then purges the cache | low | `JSON.stringify(NaN)` is `null`, failing `isNumber`; direct correction | patch |
| E6 | Empty `status` array sends `status=` | low | `[].join(',')` is `''`; session-store answers 400 for `[""]`; direct correction | patch |
| E9 | `latest` stays high after the exported purge removed meta | low | `observe` writes fresh meta without resetting `latest`; one-line fix | patch |
| E10 | Duplicate keys in the stored LRU list | false | The code never writes a duplicate; only tampered storage could | reject |
| E11 | An update larger than the cap drops the old value | false | The old value is superseded by the response; keeping it would serve known-old data | reject |
