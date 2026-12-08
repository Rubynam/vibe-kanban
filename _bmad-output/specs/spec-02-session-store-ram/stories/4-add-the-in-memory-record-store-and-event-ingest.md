---
title: 'Add the in-memory record store and event ingest'
type: 'feature'
created: '2026-12-08'
status: 'done'
baseline_commit: 'facad304a15c09c70bf1d8695bacc3440723273b'
route: 'dispatch'
review_loop_iteration: 0
context:
  - '{project-root}/_bmad-output/specs/spec-02-session-store-ram/ad-disposition.md'
---

<frozen-after-approval reason="human-owned intent — do not modify unless human renegotiates">

## Intent

**Problem:** session-store can authenticate callers but stores nothing, so search (5), eviction (6), MCP (7) and the local server client (8) have nothing to build on.

**Approach:** Add a `RecordStore` port, an `InMemoryRecordStore` adapter and an `Ingest` service in core, behind `POST /v1/orgs/{org_id}/events`. Records and the lexical index change in one write critical section. The same store answers the authenticator's session lookups.

## Boundaries & Constraints

**Always:**
- The org comes from `AuthContext` only. The scope is `sessions:write`. Request bodies and events reject unknown fields, so an `org_id` in an event is a 400.
- Every map is keyed by `org_id` first. The same session id in two orgs is two sessions.
- All ingest rules (gating, idempotency, transitions, project resolution) live in `services/`. The adapter only reads, stages and commits.
- `seq` (u64) and `stream_epoch` (UUID) are on `status_changed` and `status_snapshot`, and gate only those. In the same epoch, `seq` ≤ stored is ignored, before legality is checked. A new epoch is adopted. A rejected event does not advance `seq`.
- `session_upserted` creates a session as `todo` (the AD-6 "created" row); on an existing one it updates name, executor and project, never status. `project_id: null` means the org's `unassigned` project.
- `turn_upserted`: same (`turn_id`, `content_hash`) changes nothing; otherwise an older `updated_at` is ignored and the rest replace the turn's chunks and keywords.
- Deletes are hard. They remove turns, chunks, transitions, mentions, and keywords and aliases that no other chunk uses. `project_deleted` also deletes the project's sessions. Deleting something unknown is ignored, since delivery is at least once.
- `X-Store-Revision` is a per-org u64 that starts at 0 and rises by 1 for each batch that changed something. Every `/v1/orgs/{org_id}/…` response to a caller admitted to that org carries it; other responses do not.
- Every id the store mints here is a UUIDv7, `unassigned` included (decided 2026-12-08). The store keeps `local_project_id` → `project_id` per org, so a repeated `project_upserted` returns the same id. Ids change on restart. Accepted: `project_ids` allowlists of static personal tokens cannot match in RAM mode, and the local server refreshes its mapping from the backfill's responses.
- A batch is all or nothing (decided 2026-12-08). The error carries the zero-based `index` of the first bad event.
- The request may carry `"backfill": true` beside `events`. `/readyz` reports `backfill_seen: true` once such a request has succeeded, which does not mean the backfill is complete (decided 2026-12-08).
- Session text, names, tokens and hashes never reach logs or error messages.

**Never:**
- No search, list, get, `/mcp` mount, eviction, `storage_full`, `/metrics` or local-server code. `SESSION_STORE_MAX_BYTES` is reported but not enforced until story 6.
- `domain/` and `services/` never import `adapters`. No second status machine, chunker, normalizer or auth path.
- No stored copy of turn text besides `chunk.text` (AD-9).

## I/O & Edge-Case Matrix

| Scenario | Input / State | Expected Output / Behavior | Error Handling |
|----------|--------------|---------------------------|----------------|
| New project | `project_upserted` | 200; result holds the store's `project_id` | N/A |
| No task | `session_upserted`, `project_id` null | session in `unassigned`, status `todo` | N/A |
| Legal change | `todo` → `pending`, higher `seq` | applied, transition stamped with event `at` | N/A |
| Illegal change | `todo` → `running` | nothing changes | 409 `illegal_transition` |
| Stale status | `seq` ≤ stored, same epoch, even if illegal | 200, `ignored`, revision unchanged | N/A |
| Snapshot | `done` → `running`, higher `seq` | status set, `resync` transition | N/A |
| Turn repeated | same id and hash | 200, `ignored` | N/A |
| Turn edited | new hash, newer `updated_at` | old keywords gone, new ones found | N/A |
| Unknown session or project | any event that refers to one | nothing changes | 404 `not_found` |
| Move | `session_moved` to another project | payload and agent-token project follow | N/A |
| Delete | session or project | not readable or findable; shared keywords stay | N/A |
| Wrong caller | other org's token / user JWT / personal token | nothing read or written | 403 `forbidden_scope` |
| Bad event | unknown kind or field, blank id | nothing changes | 400 `invalid_argument` |

</frozen-after-approval>

## Code Map

- `src/domain/{status,chunk,normalizer,payload}.rs` -- reuse `transition`, `snapshot`, `chunk_turn`, `normalize`, `Payload::chunk`. Chunk parts concatenate back to `prompt + "\n\n" + summary`.
- `src/ports/mod.rs` -- one doc line today; `RecordStore` goes here.
- `src/services/query.rs` -- `SessionSummary`, `SessionDetail`, `TurnView` list the fields story 5 must be able to read. Do not implement `SessionQuery`.
- `src/auth/ports.rs` -- `SessionLocator`, the seam left for this story. `lib.rs::run` passes `None`; passing the store mounts `POST …/tokens/agent`.
- `src/auth/{layer,extract}.rs` -- `require_org_auth`, `Authed<SessionsWrite>`.
- `src/http/{mod,json,health}.rs`, `src/error.rs`, `src/state.rs` -- router, `ApiJson`, readyz placeholders, error envelope.
- `tests/auth_contract.rs`, `tests/integration_test/` -- harnesses to extend; their fakes for other stories stay.

## Tasks & Acceptance

**Execution:**
- [x] `src/domain/keyword.rs` -- group `normalize` output per chunk into key, aliases and count -- one mention shape for index and search.
- [x] `src/ports/record_store.rs` -- record types; `RecordStore` (`begin(org)` → transaction; reads: `session`, `lookup_keywords`, `revision`, `stats`); `RecordTx` (fine-grained get/put/delete, `commit` → revision) -- a Postgres adapter can implement it without core changes.
- [x] `src/services/ingest.rs` -- event types and `Ingest` -- the only place that applies the rules above.
- [x] `src/adapters/in_memory/records.rs` -- `InMemoryRecordStore`, also a `SessionLocator` -- org-first maps, index, byte accounting.
- [x] `src/http/events.rs`, `src/http/mod.rs`, `src/error.rs` -- route, response, revision header, event errors.
- [x] `src/http/health.rs`, `src/state.rs`, `src/lib.rs` -- wire the store in; real `memory_bytes` and `backfill_seen`.
- [x] `tests/ingest_contract.rs`, `tests/integration_test/` -- every matrix row over HTTP, plus the criteria below.

**Acceptance Criteria:**
- Given readers looping on `lookup_keywords` while turns are replaced and sessions deleted, when they read, then no keyword ever points to a missing session or chunk, and no session lacks its keywords.
- Given everything ingested is deleted, when `/readyz` is read, then `memory_bytes` is back to its earlier value.
- Given a batch fails at any event, when the store is read, then records, index and revision are exactly as before the batch.
- Given a local-server token and an ingested session, when it mints an agent token and the session then moves or is deleted, then that token follows the move, or gets 401 `session_gone`.
- Given the whole suite's captured logs, when searched, then they hold no session text and no bearer.
- Given `domain/` and `services/`, when searched for `adapters`, then there is no import.

## Implementation Notes

- **Seam removed:** `AuthService` no longer treats `SessionLocator` as optional, since a record store always exists now. `in_memory_state` wires everything.
- **Index:** it keeps no per-chunk keyword list. `TurnRecord::keywords` derives the mentions again to remove them.
- **Verified:** 206 tests, clippy with `-D warnings`, `pnpm run format`. The release binary took real events on a free port; at `RUST_LOG=trace` its log held no session text or token.
- **Load (release, generated text):** 32 MB in 40 batches. The slowest batch took 94 ms. `memory_bytes` said 111 MB while the process grew by 197 MB, so story 6 must allow for about 1.8 times the estimate.
- **Review:** the three review layers ran; see the triage log. The deferred rows (V9, V10, V12) are not in `deferred-work.md`, which this session may not edit.
- **For story 8:** project ids change at every store start. After a new `X-Store-Instance`, send projects first and store the returned ids before sending anything queued: an old `project_id` gets a 404, which AD-5 treats as terminal. A new project and its sessions need two requests. The store relies on AD-5's serial delivery per session, which must include backfill events. AD-5 does not order project events against session events: a `project_deleted` that overtakes a `session_moved` deletes the session.

## Spec Change Log

## Review Triage Log

B = Blind Hunter, E = Edge Case Hunter, V = Verification Gap. Run on 2026-12-08.

| # | Finding | Verdict | Route | Evidence |
|---|---------|---------|-------|----------|
| B1 | Retried `session_upserted` undoes a move | false | reject | AD-5 delivers serially per session, so a retry comes before the next event. A resent batch replays the move too. |
| B2 | `session_moved` has no ordering field | false | reject | Same: an older move cannot follow a newer one. |
| B3 | Same-hash turn does not advance `updated_at` | false | reject | Needs an older turn after a newer one, which serial delivery excludes. The frozen rule is "changes nothing". |
| B4 | Late event of an old epoch is accepted | false | reject | The epoch changes only when the local database, and the outbox in it, is recreated. No old-epoch event is left to send. |
| B5 | No tombstones: a late upsert recreates | maybe-false | reject | Cannot happen for a session (serial). AD-5 does not order project events; the harm would be an empty project (low). Story 8 settles it. |
| B6 | A resent batch can get 404 after its own delete | low | reject | Real for `[turn S, session_deleted S]` after a lost response. Everything was already committed, and `index` lets the sender drop that event. Tombstones cost more than this. |
| B7 | Omitted nullable fields mean `null` | low | reject | Needs a sender bug; the one sender is ours. `project_id` is strict because `null` has a meaning there. |
| B8 | No-op batch may report a later batch's revision | low | patch | Confirmed: the revision was read after the transaction ended. Now read before. |
| B9 | Index updates under the write lock are slow | medium | patch | Measured with a 1 MB batch of dense text at 433 MB stored: a reader waited 210 ms. Chunks now get growing numbers, so lists are appended to: 55 ms. |
| B10 | One writer for all orgs; CPU work on async workers | low | reject | Real, but a full 1 MB batch takes about 0.2 s and blocks no reader. The single write path is the approved design. |
| B11 | A small event costs as much as its session | low | reject | Linear in turns, over shared pointers. Caching sizes adds state that can drift. |
| B12 | Transitions grow without limit | low | reject | AD-6 wants a row per applied transition, and `resync` for each snapshot. Rows are small; story 6 bounds memory. |
| B13 | `transitions` is not ordered by time | low | patch | Doc was wrong; AD-6 stamps the sender's time. Doc corrected. |
| B14 | `backfill_seen` covers all orgs | false | reject | This is the frozen decision of 2026-12-08. |
| B15 | Ingest log lacks the org | low | patch | `org_id` added. A rejected batch is reported to its sender. |
| E1 | Same as B1 | false | reject | See B1. |
| E2 | Same as B2 | false | reject | See B2. |
| E3 | Same as B6 | low | reject | See B6. |
| E4 | Same as B5 | maybe-false | reject | See B5. A session cannot come back, so neither can its tokens. |
| E5 | Same as B3 | false | reject | See B3. |
| E6 | Replay of an equal-time turn reverts text | false | reject | Serial delivery; a resent batch replays the later version too. |
| E7 | Blank `active_subagent` is stored | low | reject | No sender produces it; a guard for a state not shown to occur. |
| E8 | `project_ids` of a personal token match nothing | false | reject | Accepted in the frozen block; the example config says so. |
| E9 | Race test may fail on a loaded machine | low | patch | Each reader had to see every state. Now all readers together. |
| E10 | Spec says `stats`, code has `memory_bytes` | low | reject | The fix would edit this spec. |
| E11 | Log test covers few paths | low | patch | It now also edits, snapshots, deletes and authenticates an agent, and looks for the agent token. |
| E12 | Same as B4 | false | reject | See B4. |
| V1 | Two writers untested | medium | patch | `concurrent_batches_all_survive`. |
| V2 | Equal `updated_at` untested | medium | patch | Added for turns, sessions and projects. |
| V3 | Same-status snapshot untested | medium | patch | Added to `a_snapshot_sets_any_status`. |
| V4 | Clearing the sub-agent while running untested | medium | patch | Added to `status_follows_the_state_machine`. |
| V5 | Rate limit on org routes untested | medium | patch | Added to `rate_limits_answer_429`, for both routes. |
| V6 | `no-store` on agent tokens untested | medium | patch | Added to the expected headers of `ingest.json`. |
| V7 | `error.field` in a batch untested | low | patch | Added to the malformed events test. |
| V8 | Creation times untested | medium | patch | Distinct times in the session upsert test. |
| V9 | Revision taken before the handler untested | medium | defer | No data-read route exists until story 5. |
| V10 | 503 for an unavailable store untested | low | defer | The in-memory store never returns it; test with the first adapter that can. |
| V11 | Same as B3, run by the reviewer | false | reject | See B3. |
| V12 | `two_boots_have_different_instance_ids` is flaky | medium | defer | Older than this story: a connection reset while reading is not retried (2 failures seen by the reviewer). |

Each bug that the Verification Gap reviewer planted for V1 to V8 was planted again after the patches, and now fails a test.

## Design Notes

- **Write path:** a writer mutex serialises transactions, which stage changes beside live data. Chunking and normalizing run under that mutex, which blocks no reader. `commit` takes the read-write lock once and swaps records and index together, so a dropped or failed transaction leaves no trace.
- **Story 5 reads:** `lookup_keywords(org, keys)` returns mentions, their session records and the revision from one lock hold.
- **Revision on reads:** taken before the handler runs. Too old only causes a refetch; too new would mark stale data as fresh. Ingest returns its own commit's revision.
- **`memory_bytes`** is an estimate (string bytes plus fixed per-record overhead), not allocator data.
- **Smaller choices:** `status_since` is kept on `running` → `running`; `active_subagent` is cleared outside `running`; a null `executor` is stored as `unknown`; a turn id cannot change session (400); an older `updated_at` on `session_upserted` or `project_upserted` is ignored; `unassigned` cannot be upserted or deleted.

```json
{"events":[
  {"kind":"project_upserted","local_project_id":"…","name":"Web","updated_at":"…"},
  {"kind":"session_upserted","session_id":"…","project_id":null,"name":"…","executor":"CLAUDE_CODE","created_at":"…","updated_at":"…"},
  {"kind":"turn_upserted","session_id":"…","turn_id":"…","content_hash":"…","prompt":"…","summary":null,"created_at":"…","updated_at":"…"},
  {"kind":"status_changed","session_id":"…","stream_epoch":"…","seq":1,"status":"pending","active_subagent":null,"at":"…"}
]}
```

`status_snapshot` has the fields of `status_changed`; `session_moved` has `session_id` and `project_id`; the deletes have only their id. Events name projects by the store's `project_id`.

## Verification

**Commands:**
- `cargo test --manifest-path crates/session-store/Cargo.toml` -- expected: all pass.
- `cargo clippy --manifest-path crates/session-store/Cargo.toml --all-targets -- -D warnings` -- expected: no warnings.
- `cargo fmt --manifest-path crates/session-store/Cargo.toml -- --check` and `pnpm run format` -- expected: clean.

**Manual checks:**
- Run the server binary on a free port (not 8090) with throwaway config outside git, and post project, session, turn, status, move and delete events with curl.
