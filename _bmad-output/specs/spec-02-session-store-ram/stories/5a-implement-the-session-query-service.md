---
title: 'Implement the session query service over the record store'
type: 'feature'
created: '2026-12-08'
status: 'done'
baseline_commit: 'ea5a56a2459688db84921f341e8197ea0d2a88bb'
route: 'dispatch'
review_loop_iteration: 0
context:
  - '{project-root}/_bmad-output/specs/spec-02-session-store-ram/ad-disposition.md'
  - '{project-root}/crates/session-store/docs/story-5-search/search-service.md'
---

<frozen-after-approval reason="human-owned intent — do not modify unless human renegotiates">

## Intent

**Problem:** Sessions can be ingested but not read back. The `SessionQuery` trait that `/mcp` was built against has only fake implementations in tests.

**Approach:** Implement `SessionQuery` once, in `services/search.rs`, over the `RecordStore` port: search, related, get and list. This is part 1 of story 5. Part 2 (5b) exposes it over REST.

## Boundaries & Constraints

**Always:**
- One visibility filter (org, projects, retention) is applied before anything is ranked, counted or used as a graph seed. Keyword weights and displayed keyword forms come from visible chunks only.
- Search fuses two ranked lists with RRF: **lexical** (the query's keys) and **graph** (sessions sharing keywords with the best lexical hits). Within the 100-rank cap, a session that contains a query term ranks above every session that does not. Ties break on `session_id` ascending.
- The status filter compares the live status. It does not restrict graph seeds, and it applies before the rank cap.
- Query text uses the same `domain` Normalizer as ingest. A query with no usable keys (only stopwords or punctuation) returns an empty page.
- There is no embedder, and its absence is never an error.
- List order is `status_since` descending, then `session_id`. Turn order is `created_at` descending, then `turn_id`. Both page by keyset.
- Session text, names and queries are never logged.

**Never:**
- No HTTP route, argument parsing or change to `mcp/` (5b), no eviction (story 6).
- No second ranking path. `domain/` and `services/` never import `adapters`.
- No change to `NORMALIZER_VERSION` or to the keys the Normalizer produces.
- Session and project names are not searched: the index holds turn text only (AD-9).

## I/O & Edge-Case Matrix

| Scenario | Input / State | Expected Output / Behavior | Error Handling |
|----------|--------------|---------------------------|----------------|
| Vietnamese | "lỗi đăng nhập" or "loi dang nhap" | same sessions, same order | N/A |
| English | query "searching", text "search" | found | N/A |
| Graph hit | no query term, shares rare keywords with a hit | returned below every direct match | N/A |
| Hidden session | matches, but in another org, project or past retention | absent; changes no order, score or keyword of other hits | N/A |
| Status filter | status changes between two calls | second call follows the new status | N/A |
| After a delete or move | next call | gone, or visible under its new project only | N/A |
| Related | source outside `project_id`, inside the token's projects | hits from `project_id`, never the source | N/A |
| Unknown session | random, other org, out of scope or past retention | same error for all | `NotFound` |
| Unknown project | all-projects token narrowed to a project not in the org | nothing read | `ForbiddenScope` |

</frozen-after-approval>

## Code Map

- `src/services/query.rs` -- `SessionQuery`, its types and error rules. Implement as documented; do not change.
- `src/ports/record_store.rs` -- `lookup_keywords`, `session`, `SessionView`, `TurnRecord::{prompt, summary, chunks}`. No filter, list or project read yet. `KeywordHit.aliases` covers the whole org, so never show it.
- `src/adapters/in_memory/records.rs` -- `LexicalIndex::hit` copies whole mention lists under the read lock.
- `src/domain/{normalizer,keyword,payload}.rs` -- reuse `query_keys`, `mentions`, `Payload`.
- `src/domain/snippet.rs` -- `SnippetPolicy::Window` needs byte ranges, which nothing computes yet.
- `tests/ingest_contract.rs` -- event builders, and callers of `lookup_keywords` to adapt.

## Tasks & Acceptance

**Execution:**
- [x] `src/domain/retention.rs` -- `Retention` trait over `Payload`, and `KeepAll` -- the `retention_predicate` seam for story 6.
- [x] `src/domain/normalizer.rs` -- byte ranges of given keys in original text, sharing the tokenizer -- snippet windows.
- [x] `src/ports/record_store.rs`, `src/adapters/in_memory/records.rs` -- `SessionFilter`, filtered `lookup_keywords` that can skip too common keys, `list_sessions`, `project` -- filters run inside the store.
- [x] `src/services/search.rs` -- `Search` -- the one `SessionQuery`.
- [x] `tests/search_service.rs` -- every matrix row and the criteria below, on data ingested through `Ingest`.
- [x] `tests/search_load.rs` -- ignored test that fills a large store and prints latencies -- repeatable measurement.

**Acceptance Criteria:**
- Given equal scores, when a search is repeated or its data was ingested in another order, then the order is the same.
- Given sessions are added between pages, when a list is paged to its end, then each earlier session appears exactly once.
- Given a scope limited to some projects, when other projects change, then its search results do not.
- Given more than 100 matches, when search is paged to its end, then it stops at 100 with no session twice.
- Given a release build with about 400 MB `memory_bytes`, when searches run during ingest, with and without a project limit, then p95 is under 500 ms (the DW-07 trigger), and latency and lock hold time are reported.

## Implementation Notes

- **Change from the approved pseudocode:** sessions in the lexical list are removed from the graph list (B1). The frozen block is unchanged. The pseudocode was updated.
- **`related`:** a word links if any session other than the source has it. The source may be outside `project_id`, so "at least two visible sessions" would have dropped such words.
- **Chunk numbers** use a cheap hasher, which cut the time under the read lock by about 40% for a token with 1 of 50 projects.
- **Measured** on an Apple M2, release build, 400 MB `memory_bytes` (3160 sessions, 15800 turns of generated text), 4 concurrent searchers during ingest:

| Scope | Query | Search p50 / p95 | Read lock p95, at most |
|---|---|---|---|
| all projects | 3 words | 24 / 26 ms | 4.7 ms |
| all projects | 50 words | 61 / 66 ms | 8.0 ms |
| 1 of 50 projects | 3 words | 35 / 45 ms | 21 ms |
| 1 of 50 projects | 50 words | 51 / 53 ms | 19 ms |
| 25 of 50 projects | 3 words | 26 / 28 ms | 8.5 ms |
| 25 of 50 projects | 50 words | 54 / 60 ms | 8.4 ms |

The lock time is that of the whole lookup call, so it includes waiting for a commit.

## Spec Change Log

## Review Triage Log

B = Blind Hunter, E = Edge Case Hunter, V = Verification Gap. Run on 2026-12-08.

| # | Finding | Verdict | Route | Evidence |
|---|---------|---------|-------|----------|
| B1 | The best direct match can drop off the first page | medium | patch | Confirmed: rank 1 alone has 1/61, rank 2 with graph points 1/62 + 1/183. Test added. Direct matches no longer get graph points. |
| B2 | The two lookups can disagree on status | low | patch | Fixed with B1: a session of the lexical list can no longer return through the graph list. A session deleted between the lookups is shown as it was when the search started. |
| B3 | A long session makes its own words "too common" | low | reject | Needs one word in over 200 chunks (up to 2000 characters each). Rarer words still link the session. Counting sessions needs a set per key under the lock. |
| B4 | `max_chunks` does not limit work for restricted tokens | low | reject | Real, and measured: at most 21 ms under the lock (p95). Seeds are five chunks, which bounds the keys. An early exit would let hidden chunks count. |
| B5 | CPU work on the async runtime; load test has one searcher | low | patch | The load test now runs 4 searchers: p95 at most 67 ms. No `spawn_blocking` at that cost. |
| B6 | `matched_keywords` is long and has words not searched for | low | patch | Fixed for direct hits with B1. Callers already show at most 10. |
| B7 | `Retention::keeps` has no time argument | false | reject | A policy can hold the crate's `Clock`. Story 6 decides. |
| B8 | List paging when a status changes between pages | low | reject | Follows from the specified order by `status_since`. The session moves to the first page. |
| B9 | `last_summary` sorts all turns | low | reject | A list page takes under 0.1 ms at 400 MB. |
| B10 | `list_sessions` scans the org | low | reject | Same measurement as B9. An ordered index is state that can drift. |
| B11 | No test with several chunks | medium | patch | See V1. |
| B12 | Graph limits untested; weight rule is only a comment | medium | patch | Tests added. The rule is now checked at compile time. |
| B13 | Store errors untested | low | patch | See V6. |
| B14 | `Ranking::text` hides broken invariants | low | patch | It now indexes directly, like the code around it. |
| B15 | Design docs will go stale | low | patch | Docs updated; the README says the code decides. The user asked for both files. |
| B16 | No recorded latency | low | patch | Recorded in Implementation Notes. |
| E1 | A repeated word counts as two shared keys | medium | patch | Confirmed (`test` and `test test`). Pairs of one word are no longer followed. |
| E2 | Same as B3 | low | reject | See B3. |
| E3 | Same as B1 | medium | patch | See B1. |
| E4 | `related` finds nothing if the newest chunks say little | low | reject | A chunk joins prompt and summary, so "continue" comes with its summary. Needs five such turns in a row without one. |
| E5 | `get` during a move and delete of the old project | low | reject | Needs both between two reads that follow each other. A retry succeeds. |
| V1 | Search over several chunks untested | medium | patch | Tests added; the three mutants now fail. |
| V2 | `related` may follow the oldest turns | medium | patch | Test added; the mutant fails. |
| V3 | Direct-first tested with two matches only | medium | patch | Test with 90 direct and 30 linked sessions, plus the compile-time check. |
| V4 | Limits of the graph branch untested | medium | patch | Tests at 200 and 201 chunks and for 20 hits; the mutants fail. |
| V5 | Repeating a word has no tested effect | low | patch | Test added; the mutant fails. |
| V6 | Store error mapping untested | low | patch | Unit test added. |
| V7 | `updated_at` and `active_subagent` unchecked | low | patch | Both asserted. |
| V8 | The p95 criterion is checked only by hand | low | defer | The approved spec asks for an ignored test. A timing test of 400 MB is unreliable on shared CI runners. |

## Design Notes

The algorithm is in `crates/session-store/docs/story-5-search/search-service.md`. Its constants are starting values and may change after measurement.

- **Direct matches first:** with RRF `weight / (60 + rank)` and graph weight 1/3, the direct match at rank 100 scores at least 1/160 and the best graph-only hit 1/183.
- **Status after seeding:** spec 03 filters status after fusion. Dropping mismatches just before fusion gives the same direct matches and keeps ranks dense.
- **Two reads per search:** the lexical and graph lookups may see different revisions. Each hit comes from one view, so none mixes two states.

## Verification

**Commands:**
- `cargo test --manifest-path crates/session-store/Cargo.toml` -- expected: all pass; `two_boots_have_different_instance_ids` is known to be flaky.
- `cargo clippy --manifest-path crates/session-store/Cargo.toml --all-targets -- -D warnings` -- expected: no warnings.
- `cargo fmt --manifest-path crates/session-store/Cargo.toml -- --check` and `pnpm run format` -- expected: clean.
- `cargo test --release --manifest-path crates/session-store/Cargo.toml --test search_load -- --ignored --nocapture` -- expected: latencies printed, p95 under 500 ms.
