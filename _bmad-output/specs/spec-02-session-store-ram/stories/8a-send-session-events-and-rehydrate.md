---
title: 'Send session events from the local server, and rehydrate session-store'
type: 'feature'
created: '2026-12-10'
status: 'done'
baseline_commit: 'fe90f153c9946b1665c567fbab2c913c42322470'
route: 'dispatch'
review_loop_iteration: 0
context:
  - '{project-root}/_bmad-output/specs/spec-02-session-store-ram/stories/4-add-the-in-memory-record-store-and-event-ingest.md'
---

<frozen-after-approval reason="human-owned intent — do not modify unless human renegotiates">

## Intent

**Problem:** session-store takes AD-5 events, but the local server sends none, and a restart of session-store leaves it empty for good (CAP-2).

**Approach:** Story 8 is split (user decision, 2026-12-10). This part, 8a, adds a SQLite outbox filled by triggers, and a `session_store` service in `crates/services` that delivers it serially per session with the local-server `sst_` token. When `X-Store-Instance` differs from the last one fully backfilled, the service re-sends every local session. Story 8b adds OAuth sign-in, the user credential store and the Web UI read proxy.

## Boundaries & Constraints

**Always:**
- Config is env only: `SESSION_STORE_URL`, `SESSION_STORE_API_TOKEN` (`sst_…`), `SESSION_STORE_ORG_ID`; empty means unset. Unless all three are set and valid, the service does not start, triggers write nothing, and the app works as today. An unreachable store only delays delivery.
- Events for one session are sent in outbox order, one request at a time, backfill included. `status_snapshot` is the last event of every full-session send.
- Events are built from the current SQLite state at send time; outbox rows only name what changed.
- Every session goes to the `unassigned` project (`project_id: null`): the local server no longer creates projects or tasks. No `project_*` or `session_moved` event is sent.
- Status follows the session-status-indexing table: created → `todo`; coding-agent process inserted → `pending` then `running`; completed → `idle`; failed or killed → `failed`; workspace archived → `done`. A step outside the AD-6 table is sent as `status_snapshot`. A target equal to the last sent status (except `running`) sends nothing.
- `seq` is a per-session counter kept locally; `stream_epoch` is a UUID created once per local database.
- Outcomes: 2xx deletes the rows; `"evicted"` queues a full-session send with `"backfill": true`; another 4xx dead-letters the event at `error.index` and queues one full-session send (a 4xx on that send dead-letters it with no further resync); 5xx and network errors retry with backoff capped at 60 s; `507 storage_full` is retried one event per request and dead-lettered after 5 attempts, with no resync.
- The last fully backfilled instance id is stored in SQLite, so a local restart against the same store sends no backfill. A store that is idle is probed every 30 s.
- Logs carry session ids, counts and error codes only: never prompts, summaries, names or the token.

**Never:**
- No sign-in, user tokens, proxy routes, Settings UI or TypeScript (story 8b).
- No removal of VK Cloud code (AD-1 parts 2 and 3).
- No change to `crates/session-store`.

## I/O & Edge-Case Matrix

| Scenario | Input / State | Expected Output / Behavior | Error Handling |
|----------|--------------|---------------------------|----------------|
| New session runs | session, process start, turn, completion | store sees it `idle` with the turn | N/A |
| Store restarts | new `X-Store-Instance` | every local session re-sent, `list` as before | instance changes mid-way: restart backfill |
| Evicted | outcome `evicted` | whole session re-sent with `backfill: true` | N/A |
| Store full | 507 | retried; dropped after 5 tries, later events flow | warn log, no text |
| Bad event | 4xx with `index` | that row dead-lettered, session re-sent once | second 4xx: dead-letter only |
| Store down | connection refused | rows kept, backoff, app unaffected | N/A |
| Not configured | env missing | no outbox rows, no task | info log once |
| Deleted locally | workspace deleted | `session_deleted` for each session | N/A |

</frozen-after-approval>

## Code Map

- `crates/db/migrations/` -- new migration: tables `session_store_outbox`, `session_store_session` (last status, seq), `session_store_state` (key/value: `enabled`, `stream_epoch`, `backfilled_instance`) and triggers. Prior trigger syntax: `20250921222241_unify_drafts_tables.sql`. FK cascades (workspace → sessions → execution_processes → coding_agent_turns) fire DELETE triggers.
- `crates/db/src/models/{session,execution_process,coding_agent_turn,workspace}.rs` -- read shapes; writes stay untouched. Turn text is `coding_agent_turns.prompt` and `.summary`; its session is `execution_processes.session_id`; skip `dropped` processes and non-`codingagent` run reasons.
- `crates/services/src/services/session_store/` (new) -- `config`, `outbox` (sqlx queries), `events` (wire structs matching `crates/session-store/src/services/ingest.rs::Event` exactly, since it denies unknown fields), `status` (local mirror of AD-6 `can_transition`), `client` (reqwest, `Authorization: Bearer`, reads `X-Store-Instance`), `worker` (delivery, backfill, probe). Register in `services/mod.rs`.
- `crates/services/src/services/pr_monitor.rs` -- `spawn` pattern for a background task.
- `crates/local-deployment/src/lib.rs` -- read config, set or clear `enabled`, spawn the worker beside `PrMonitorService::spawn`.
- `crates/services/src/services/events.rs` -- SQLite update hook; unknown tables are ignored, so the new tables need no change there.
- `crates/session-store/src/http/events.rs`, `src/error.rs` -- response `{revision, results:[{outcome}]}`, error `{error:{code, message, index}}`; body cap 1 MiB.

## Tasks & Acceptance

**Execution:**
- [x] `crates/db/migrations/<ts>_add_session_store_outbox.sql` -- tables and triggers, each gated on `enabled` -- atomic with every write path.
- [x] `crates/db/src/models/session_store.rs` -- typed queries for the three tables and the read model of one session -- keeps SQL in `db`.
- [x] `crates/services/src/services/session_store/*.rs` -- modules above -- the client.
- [x] `crates/local-deployment/src/lib.rs` -- wire config and spawn.
- [x] `crates/services/src/services/session_store/tests.rs` -- matrix rows against an in-memory SQLite and an axum fake store -- covers ordering, outcomes and backoff without a network.
- [x] `crates/services/Cargo.toml` -- dev-dependency `axum` if missing.
- [x] `.env.example` or docs touched by env vars -- document the three vars without real values.

**Acceptance Criteria:**
- Given a fake store that records requests, when a session is created, run, archived and deleted, then each request holds one session's events in outbox order and the statuses are `todo`, `pending`, `running`, `idle`, `done`.
- Given a full-session send, when its requests are read, then `status_snapshot` is the last event and no request body exceeds 512 KiB.
- Given the store answers with a new instance id while rows are queued, when the backfill runs, then queued rows already covered are not sent after it, and later rows are.
- Given captured logs of the whole test suite, when searched, then they hold no prompt, summary or `sst_` value.
- Given `cargo test --workspace` and `pnpm run check`, when run, then both pass.

## Implementation Notes

- **Files:** migration `20261210000000_add_session_store_outbox.sql`; `crates/db/src/models/session_store.rs` (runtime-checked queries, so `.sqlx` has nothing new) and `DBService::new_in_memory` for tests; `crates/services/src/services/session_store/{config,client,events,status,outbox,worker,mod,tests}.rs`; one `start` call in `crates/local-deployment/src/lib.rs`; root `.env.example`.
- **Choices left open by the spec:** the probe is an empty event batch (it also checks the token). 401, 403, 408 and 429 are retried with backoff, never dead-lettered; another 4xx without `index` blames the first event. An event over 512 KiB is dead-lettered as `too_large`, or left out of a full send. A backfill skips a session the store rejects, or one that hits 507 five times. Turning the client off clears `backfilled_instance`, so turning it on again backfills. When a send is applied by a store that turns out to be a new instance, its seq is still saved, so the backfill's `status_snapshot` is not ignored as stale.
- **Verified:** 22 tests in `services::session_store`, `cargo test --workspace`, clippy `-D warnings` on db, services and local-deployment, `pnpm run format`. `pnpm run check` fails only at `cargo check` of `crates/remote`, which needs the private ssh git dependency `BloopAI/vibe-kanban-private`; this machine cannot fetch it, and the crate is untouched.
- **Manual run (2026-12-11):** session-store release binary on 127.0.0.1:18291 and the debug local server on 18292, with a throwaway config and tokens in the session scratchpad. A session with a Vietnamese turn, written into the local SQLite, reached the store as `idle`, and `search` for `dang nhap` found it. After a kill and restart of session-store, the local server saw the new instance and backfilled within 19 s; `list` returned the same session, status and `status_since`, and `/readyz` showed `backfill_seen: true`. Neither log held session text or a token.
- **Review fixes (2026-12-11):** rows are deleted only once all their events are sent; triggers added for a dropped process and an unarchived workspace (both queue a `full` row), and the process triggers skip archived workspaces; a 4xx without `index` is retried; `start_with` takes the config and turns the outbox off when the worker cannot start; skipped backfill sessions have their rows dead-lettered as `backfill_skipped`; an `evicted` answer to a non-backfill resend queues a backfill. 33 `session_store` tests, 329 in the workspace.
- **Manual run 2 (2026-12-11, after the fixes):** on a fresh dev DB, the session reached the store as `idle`, became `done` on archive and `idle` again on unarchive, and came back after a store restart within 12 s. No pending or dead rows were left; logs held no session text or token.
- **Known limits:** dead-lettered rows are never pruned; the worker polls the outbox every 1 s; turns of a process dropped after they were sent stay in the store (AD-5 has no turn delete).

## Spec Change Log

## Review Triage Log

B = Blind Hunter, E = Edge Case Hunter, V = Verification Gap. Run on 2026-12-11.

| # | Finding | Verdict | Route | Evidence |
|---|---------|---------|-------|----------|
| B1 | A row deleted after its first event loses its second | medium | patch | `ensure_session` gives `session_upserted` the row of the turn or status after it; `deliver` deletes up to `last.row` after each accepted request, so a split between them (always, in one-event mode after a 507) drops the second event. |
| E1 | Same as B1 | medium | patch | See B1. |
| E2 | `bump_attempts` fails on a row already deleted | medium | patch | Same root cause as B1: the 507 lands on an event whose row was deleted. Fixed by B1. |
| B2 | Dropping processes sends nothing | medium | patch | `ExecutionProcess::drop_at_and_after` sets `dropped`; no trigger fires, so status stays stale (and a dropped process that is then killed never sends its end). Queue a `full` row. Turns already sent stay (no AD-5 turn delete): deferred. |
| E3 | Same as B2 | medium | patch | See B2. |
| B3 | Unarchiving sends nothing | medium | patch | `Workspace::set_archived(false)` exists; the store keeps `done`. Queue a `full` row on 1 → 0. |
| E4 | Same as B3 | medium | patch | See B3. |
| E5 | A process ending in an archived workspace overwrites `done` | low | patch | `failed`/`idle` after `done` goes out as a snapshot, while `derive` says `done`. One `NOT archived` guard in the process triggers. |
| E6 | A session added to an archived workspace shows `todo` | low | reject | Sessions are created in live workspaces; a guard for a state not shown to occur. |
| B4 | A 4xx with no `index` dead-letters event 0 | medium | patch | A wrong URL path on a real store gives 404 with `X-Store-Instance`, and each session gets dead-lettered. Without an `index` the reply is not about an event: retry. |
| E7 | Same as B4 | medium | patch | See B4. |
| B5 | Triggers stay on when the worker fails to start | low | patch | `set_enabled(true)` runs before `Worker::new`; on error the outbox fills with no reader. Disable on that error. |
| E8 | Same as B5 | low | patch | See B5. |
| B6 | Worker `JoinHandle` dropped, no supervision | low | reject | Same as `PrMonitorService::spawn`; the `expect`s guard states set just above them. |
| B7 | `.env.example` says `.env`, which the server never reads at runtime | low | patch | `dotenv` is only a dependency; `from_env` reads the process env. Reword the file. |
| B8 | Skipped backfill sessions lose their queued rows | low | patch | `finish_backfill` deletes every row up to `max_row`, skipped sessions included, with no trace. Dead-letter their rows instead. |
| E9 | Same as B8 | low | patch | See B8. |
| B9 | Oversized turns of a `full` resend are dropped without a log | low | patch | The backfill path warns, `deliver` does not; one log line. |
| B10 | One-event retries after a 507 resend accepted events | low | reject | In `deliver` accepted rows are deleted (once B1 is fixed); in a backfill the resends are idempotent (same hash, stale seq). Fix adds state. |
| B11 | A bad token is retried forever, only logged | low | reject | By design: a bad token must not throw events away. |
| B12 | Status `at` is the outbox time, not `completed_at` | low | reject | The trigger fires in the same write that sets `completed_at`; the gap is milliseconds. |
| B13 | `DBService::new_in_memory` is public | low | reject | `services` tests need it across crates; a feature gate adds more than it saves. |
| E10 | A non-backfill resend answered `evicted` is not re-queued | low | patch | `rejected()` queues `full` without backfill; an evicted session then stays missing. Re-queue it as a backfill. |
| E11 | Sessions deleted while disabled stay in an old store | low | reject | Needs tombstones; the store forgets everything at its next restart anyway. |
| E12 | Partial backfill group then retry reuses a seq | false | reject | A status change after `max_row` still has its row sent after the backfill, from the saved cursor. |
| E13 | URL with query or userinfo | low | reject | Operator-written env; unlikely, and adds checks. |
| E14 | Token with non-header characters | low | reject | Same as E13. |
| V1 | No test for a summary set after the turn was sent | medium | patch | Pre-verified. Real path worked in the manual run; add the test. |
| V2 | No test that scripts and dev servers send no status | medium | patch | Pre-verified. |
| V3 | No test for 401/429/no-header replies as retry | medium | patch | Pre-verified. |
| V4 | No test of `start` with no or bad config | medium | patch | Pre-verified. Make the config source injectable. |
| V5 | Fake store does not pin the event shapes | medium | patch | Pre-verified. Pin each kind's key set in `events.rs`; no change to `crates/session-store`. |
| V6 | No test of a too-large event | medium | patch | Pre-verified. |

## Design Notes

- **Full-session send:** one SQLite read transaction takes the session, its turns (oldest first) and the outbox max id for it; rows up to that id are deleted after success. Events: `session_upserted`, `turn_upserted`…, `status_snapshot` with the derived status (archived → `done`; else the latest non-dropped coding-agent process: running → `running`, completed → `idle`, failed or killed → `failed`; none → `todo`).
- **Backfill:** sessions by `created_at`, several per request while under 512 KiB, never splitting a session's order. `backfilled_instance` is written only at the end.
- **content_hash:** hex SHA-256 of `prompt`, a 0x00 byte, `summary` (absent = empty).

## Verification

**Commands:**
- `cargo test --workspace` -- expected: all pass.
- `pnpm run check` and `pnpm run lint` -- expected: clean.
- `pnpm run prepare-db` -- expected: `.sqlx` updated for new queries.
- `pnpm run format` -- expected: no diff after.

**Manual checks:**
- Run the `session-store` release binary on a free port (not 8090) with a throwaway config outside git, and the local server with the three env vars. Run an agent once; `GET /v1/orgs/{org}/sessions` with a personal `sst_` lists it. Kill and restart session-store; within 30 s the same call lists the same sessions and `/readyz` shows `backfill_seen: true`.
