---
title: 'Add the in-memory record store and event ingest'
type: 'feature'
created: '2026-12-08'
status: 'in-review'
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
- **Verified:** 205 tests, clippy with `-D warnings`, `pnpm run format`. The release binary took real events on a free port; at `RUST_LOG=trace` its log held no session text or token.
- **Load (release, generated text):** 32 MB in 40 batches. The slowest batch took 250 ms. `memory_bytes` said 124 MB while the process grew by 204 MB, so story 6 must allow for about 1.6 times the estimate.
- **Review:** done by the implementing session itself. The three independent review layers of `bmad-build` have not run.
- **For story 8:** project ids change at every store start. After a new `X-Store-Instance`, send projects first and store the returned ids before sending anything queued: an old `project_id` gets a 404, which AD-5 treats as terminal. A new project and its sessions need two requests.

## Spec Change Log

## Review Triage Log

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
