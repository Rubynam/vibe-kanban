---
title: 'Enforce the memory cap with deterministic eviction'
type: 'feature'
created: '2026-12-08'
status: 'done'
route: 'dispatch'
baseline_commit: 'a602602f'
review_loop_iteration: 0
context:
  - '{project-root}/_bmad-output/specs/spec-02-session-store-ram/stories/4-add-the-in-memory-record-store-and-event-ingest.md'
---

<frozen-after-approval reason="human-owned intent — do not modify unless human renegotiates">

## Intent

**Problem:** session-store parses `SESSION_STORE_MAX_BYTES` but never enforces it, so RAM grows until the process is killed. Operators have no metrics to see it coming.

**Approach:** A commit that would pass the cap first evicts old finished sessions in a fixed order, in the same write critical section. If that is not enough, the batch is refused with `507 storage_full`. `/metrics` shows memory, sessions, evictions and search latency (CAP-6).

## Boundaries & Constraints

**Always:**
- Order: `done` sessions first, then `idle` and `failed` together. Within each group the smallest `status_since` goes first, then the smallest `org_id`, then `session_id`. `todo`, `pending` and `running` are never evicted.
- The order uses the state after the batch, so a session of the batch itself can be evicted.
- Only as many sessions go as needed to fit. After every commit, usage is at or below the cap.
- Evicting removes everything a hard delete removes, at the same moment the batch takes effect. No read that starts after the ingest response sees an evicted session.
- A batch refused with 507 changes nothing: no event applied, no session evicted, no revision raised. The error has no `index`. A batch that does not raise usage is never refused.
- An org that loses sessions gets its `X-Store-Revision` raised by 1 in that commit. The ingesting org's rises by 1 in total.
- Logs and metrics carry counts only: no session text, names, tokens, or session, project or org ids in metrics.
- The cap compares a corrected size estimate, close to the heap really used (user decision, 2026-12-09).
- The store remembers the ids of evicted sessions, counted in the cap. Their events get 200 with outcome `"evicted"` and change nothing. Only a `session_upserted` in a `"backfill": true` request brings one back. `session_deleted` forgets the id (user decision, 2026-12-09).
- One eviction order for all orgs (user decision, 2026-12-09).
- `/metrics` needs no auth, like `/healthz` and `/readyz` (user decision, 2026-12-09).
- The eviction order is in `domain/`. The in-memory adapter applies it. `domain/` and `services/` never import `adapters`.

**Never:**
- No background cleanup, time-based retention, `/mcp` mount, local-server or browser code.
- No change to event fields or to the search ranking.
- `SESSION_STORE_MAX_SESSIONS` stays parsed and without effect (user decision, 2026-12-09). It is deferred: the cap is in bytes only.

## I/O & Edge-Case Matrix

| Scenario | Input / State | Expected Output / Behavior | Error Handling |
|----------|--------------|---------------------------|----------------|
| Below the cap | any batch | nothing evicted | N/A |
| Past the cap | `done`, `idle`, `failed` and `running` stored | `done` go oldest first, then `idle`/`failed` oldest first | N/A |
| Same age | equal group and `status_since` | lower `org_id`, then lower `session_id`, goes first | N/A |
| Nothing to evict | only `todo`, `pending`, `running` | store unchanged | 507 `storage_full` |
| Evicting all is not enough | batch too large | store unchanged, evictable sessions still there | 507 `storage_full` |
| Delete at the cap | `session_deleted` | applied, frees room | N/A |
| Metrics | `GET /metrics` | Prometheus text, aggregates over all orgs | N/A |

</frozen-after-approval>

## Open Questions

None. All four were answered with option A on 2026-12-09.

## Code Map

Paths are under `crates/session-store/`.

- `src/domain/retention.rs` -- `Retention` and `KeepAll`; the eviction order goes here.
- `src/ports/record_store.rs` -- `RecordStoreError`, `RecordStore::memory_bytes`, `RecordTx::commit`. `tests/search_load.rs` and `tests/search_contract.rs` also implement `RecordStore`.
- `src/adapters/in_memory/records.rs` -- `Tx::commit` is the one write critical section. `SessionChange` and `LexicalIndex::{add, remove}` already purge a session; reuse them. The size constants are at the end.
- `src/services/ingest.rs` -- `apply` is the only place for event rules; `Outcome` is mapped in `src/http/events.rs`.
- `src/services/search.rs` -- the one `SessionQuery`, so timing it covers REST and MCP.
- `src/lib.rs::in_memory_state`, `src/state.rs`, `src/http/{mod,health}.rs` -- wiring, and the unauthenticated routes.
- `src/error.rs` -- `ApiError::StorageFull` exists.
- `tests/ingest_contract.rs`, `tests/search_load.rs`, `tests/integration_test/` -- harnesses to extend.

## Tasks & Acceptance

**Execution:**
- [x] `src/domain/retention.rs` -- `eviction_key(&Payload) -> Option<EvictionKey>`, an ordered key; `None` means never -- one pure definition of the order.
- [x] `src/ports/record_store.rs` -- `RecordStoreError::Full`; store totals (bytes, sessions, evictions); on `RecordTx`, whether a session was evicted -- a Postgres adapter can answer "never".
- [x] `src/adapters/in_memory/records.rs` -- corrected size estimate, limits given at construction, eviction in `commit`, evicted ids per org -- the cap belongs to the RAM adapter.
- [x] `src/services/ingest.rs`, `src/http/events.rs` -- the `evicted` outcome, the backfill restore rule, and `Full` → 507 -- no half-restored sessions.
- [x] `src/services/metrics.rs`, `src/services/search.rs`, `src/http/metrics.rs` -- search latency histogram and the `/metrics` route -- CAP-6.
- [x] `src/lib.rs`, `src/state.rs`, `docker-compose.yml` -- pass the limits in; say what the cap counts and how much more the container needs.
- [x] `tests/eviction.rs` -- every matrix row and the criteria below, over HTTP where possible, with a small cap.
- [x] `tests/search_load.rs` -- keep ingesting at the cap while searching -- latency during eviction.

**Acceptance Criteria:**
- Given a cap of a few MiB, when several times that much is ingested, then usage never passes the cap, the sessions evicted are exactly the first ones in the order, search, related, list and get return none of them, and `/metrics` counts them.
- Given the same events sent twice to two new stores, when both pass the cap, then both hold the same sessions.
- Given readers looping on search while sessions are evicted, when they read, then no keyword points to a missing session.
- Given an evicted session, when ordinary events for it arrive, then it stays absent and other events of the batch apply; when a backfill re-sends it, then it is whole again, with its turns and status.
- Given generated, short and natural text, when stored, then the heap really used is 0.75 to 1.25 times `memory_bytes`.
- Given a release build at a 400 MB cap, when searches run during ingest with eviction, then p95 is under 500 ms.

## Implementation Notes

The corrected estimate below was measured with a counting global allocator against README, short and generated text; it gave 0.84 to 1.06 of the real heap. Apply it to the size functions at the end of `records.rs`:

- Hash-map entries: `const fn slot(n: usize) -> usize { (n + 1) * 8 / 5 }` (control byte plus load factor). Use `slot(..)` for `CHUNK_PLACE_BYTES` (both map entries), for the keyword entry in `keyword_bytes`, for the session's entry in the org map, and for the `(Uuid, Uuid)` turn entry in the org map.
- `MENTION_BYTES` and alias bytes: multiply the element size by 4/3 (`Vec` growth slack).
- A new keyword starts with `Vec::with_capacity(1)` for both its aliases and its chunks, instead of `or_default()` (otherwise the first push allocates 4).
- Session: `slot(size_of::<(Uuid, Arc<SessionView>)>()) + 16 + size_of::<SessionView>() + 200`, plus `transitions.len().next_power_of_two().max(4) * size_of::<StateTransition>()`, plus the texts as today.
- Turn: entries `size_of::<(Uuid, Arc<TurnRecord>)>() * 3 / 2 + 16 + slot(size_of::<(Uuid, Uuid)>())`, plus `size_of::<TurnRecord>()`, the content hash and the chunks as today.
- An evicted id costs about 30 bytes; count it as `slot(size_of::<Uuid>())` plus whatever the chosen set needs, and count it in the cap.

## Spec Change Log

## Review Triage Log

| # | Layer | Finding | Verdict | Route | Evidence |
|---|-------|---------|---------|-------|----------|
| 1 | verification-gap | The cap and latency wiring in `in_memory_state` is untested; `tests/eviction.rs` rebuilds it by hand | medium | patch | Pre-verified: reverting `lib.rs` to `InMemoryRecordStore::default()` or dropping `with_search_latency` passes every test. |
| 2 | verification-gap, blind | `AppState::new` silently gives `/metrics` a histogram nothing records into | low | patch | Every caller that forgets `with_search_latency` publishes 0 searches; the fix is to take the histogram as a parameter. |
| 3 | blind | Picking victims scans every session of every org on each commit over the cap | low | reject | Measured: ~2,250 sessions at 400 MB, ingest p95 13 ms, search p95 57 ms; an ordered set adds bookkeeping to every commit. |
| 4 | blind, edge | Evicted ids are never bounded and count in the cap, so a long run can end in permanent 507 | low | defer | Real, but at 27 bytes per id against ~18 KB per session the ids fill the cap only after the store has turned over ~600 times; a restart clears them. |
| 5 | blind | An org can keep its sessions last in the shared order with far-future `status_since` | medium | defer | Real: the key uses the client's `at`; only matters with several orgs, which DW-12/DW-13 revisit. |
| 6 | blind | A batch's own session evicted in the same commit is reported `applied` | low | reject | By the frozen rule a session of the batch may be evicted; its next event answers `evicted`, which story 8 acts on. |
| 7 | blind | A restored old session goes straight back to the front of the order | low | reject | That is the order working: the oldest `done` session should be the first out; a resumed one gets a new `status_since`. |
| 8 | blind | An evicted `idle` session cannot resume until a backfill | false | reject | User decision 2026-12-09 (question 2, option A). |
| 9 | blind | Nothing checks the predicted size against the size after the commit | low | reject | `several_times_the_cap_keeps_the_first_in_order_out` checks usage at or below the cap after every commit; no drift shown. |
| 10 | blind, edge | `max_bytes as i64` breaks for caps above `i64::MAX` | false | reject | `victims` returns early when `before + growth <= max_bytes`; with such a cap that always holds. |
| 11 | blind | Failed searches are timed; `related`, `list`, `get` are not | low | reject | The spec asks for search latency only. |
| 12 | blind | Compose sets no `mem_limit`; `MAX_SESSIONS` ignored silently; `/metrics` public | low | reject | Deployment choice is the operator's; the other two are user decisions of 2026-12-09. |
| 13 | blind | Size constants are platform-measured; test hardcodes `EVICTED_ID_BYTES = 27` | low | reject | `memory_estimate.rs` fails if the estimate drifts out of 0.75 to 1.25; a layout change fails the hardcoded test loudly. |
| 14 | blind | Missing tests: two orgs at once, delete plus evict, re-eviction in one tx, project delete, `Full` on reads | low | reject | Cross-org eviction and revisions are covered; the rest are listed without a shown failure. |
| 15 | blind | The story file is not in the diff | false | reject | The spec is withheld from that layer by design. |
| 16 | edge | A victim's `payload.org_id` may differ from its map key | false | reject | Ingest builds every payload with the request's `org_id` (`ingest.rs` session upsert). |
| 17 | edge | A backfill that sends turns before `session_upserted` loses them | false | reject | Same contract as any unknown session: a turn before its upsert is a 404 today. |
| 18 | edge | A non-raising commit may leave the store above the cap | false | reject | The cap is fixed per process and every commit ends at or below it, so `before` is never above it. |
| 19 | edge | `/metrics` and `/readyz` may show a cap the store does not enforce | low | reject | Both come from `cfg.max_bytes` in `in_memory_state`; patch 1 tests that path. |
| 20 | edge | Histogram `_sum` can wrap | false | reject | `u64` microseconds wrap after ~584,000 years. |
| 21 | edge | Split backfill can half-restore a session | false | reject | After the upsert the session exists and is `todo`, which is never evicted, so later events apply normally. |

## Design Notes

- **Oldest = `status_since`:** when the session became `done`, `idle` or `failed`, by the local server's clock. A backfill sends the same value, so the order survives a restart. `updated_at` would change on a rename.
- **Backfill past the cap:** a session is `todo` until its `status_snapshot`, so it cannot be evicted half-sent. Old `done` sessions drop out first, whatever order they arrive in. Story 8 should send the snapshot last.
- **`retention_predicate`:** eviction deletes in the same commit, so readers have nothing left to filter. `Search` keeps its `Retention` filter with `KeepAll` for a later time-based policy.
- **No undo under the lock:** which sessions must go is computed before the write lock is taken, while the writer mutex keeps data still. A commit well below the cap skips this. A refused batch never blocks readers.
- **Cap and process size:** the cap covers stored data. In the trial the process took up to 1.55 times the new estimate, so the container limit must be higher than the cap.
- **Stuck sender (story 8):** a turn refused with 507 blocks the later events of its session, including the one that would make it evictable. The outbox needs a limit on retries of 507.

```text
session_store_memory_bytes 1048000
session_store_memory_max_bytes 536870912
session_store_sessions 42
session_store_evicted_sessions_total{status="done"} 7
session_store_storage_full_total 0
session_store_search_duration_seconds_bucket{le="0.5"} 12
```

## Verification

**Commands:**
- `cargo test --manifest-path crates/session-store/Cargo.toml` -- expected: all pass; `two_boots_have_different_instance_ids` is known to be flaky.
- `cargo clippy --manifest-path crates/session-store/Cargo.toml --all-targets -- -D warnings` -- expected: no warnings.
- `pnpm run format` -- expected: clean.
- `cargo test --release --manifest-path crates/session-store/Cargo.toml --test search_load -- --ignored --nocapture` -- expected: p95 under 500 ms with evictions.

**Manual checks:**
- Run the release binary on a free port (not 8090) with a small `SESSION_STORE_MAX_BYTES`. With curl, go past the cap, see the order, the 507 and `/metrics`, then restore an evicted session with a backfill request.
