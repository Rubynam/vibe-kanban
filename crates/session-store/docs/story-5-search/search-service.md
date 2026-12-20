# Search service (story 5a)

Pseudocode. Names marked *existing* are already in the crate.

## Constants

```text
DEPTH_CAP        = 100    existing SEARCH_DEPTH_CAP: no result past this rank
LEXICAL_WEIGHT   = 1
SEED_CHUNKS      = 5      chunks whose words the graph branch follows
GRAPH_MAX_CHUNKS = 200    a word in more visible chunks than this is too common to follow
GRAPH_MAX_HITS   = 20     most sessions the graph branch returns
SATURATION       = 1.2    how fast repeating a word stops helping
```

They are starting values. These can be changed without a build:

| Variable | Default | Meaning |
| --- | --- | --- |
| `SESSION_STORE_SEARCH_RRF_K` | 60 | `RRF_K` below |
| `SESSION_STORE_SEMANTIC_WEIGHT` | 1.0 | `SEMANTIC_WEIGHT` below |
| `SESSION_STORE_SEMANTIC_MIN_SCORE` | 0.5 | Lowest cosine similarity of a match |
| `SESSION_STORE_SEMANTIC_MAX_SESSIONS` | 10 | Most sessions the semantic branch returns |
| `SESSION_STORE_SEMANTIC_DEADLINE_MS` | 500 | For the embedder and Qdrant together |

`.env.example` says what each does to the results.

## What a caller may see

```text
trait Retention:                                   # domain/retention.rs, the seam for story 6
    keeps(payload) -> bool                         # payload has status and status_since
KeepAll: keeps(_) = true                           # story 5 uses this one

struct SessionFilter { projects, retention }       # ports/record_store.rs
    admits(record) = projects contains record.project_id AND retention.keeps(record.payload)
```

The org is not in the filter: every store call takes it as its first argument.

## Store reads

```text
# Changed: takes a filter and an optional limit.
lookup_keywords(org, keys, filter, max_chunks):
    under the read lock:
        for key in keys:
            chunks = []
            for mention in index[key]:
                if filter.admits(session of mention): chunks.push(mention)
                if chunks.len > max_chunks: skip this key     # counts visible chunks only
            if chunks is not empty: keep (key, chunks) and the sessions they are in
    return keywords, sessions                                  # all from one moment

# New.
project(org, id) -> project or none

# New.
list_sessions(org, filter, statuses, after, limit):
    under the read lock:
        take sessions where filter.admits(s) and s.status in statuses
        order by (status_since desc, session_id asc)
        skip everything up to and including `after`
        return the first `limit`
```

`max_chunks` must count visible chunks. If it counted all of them, a hidden project could change which words a restricted token's search follows.

## Ranking: one function for both branches

```text
rank(lookup) -> sessions, best first:
    all_chunks = every distinct chunk in lookup

    for key in lookup.keywords:
        rarity = ln(1 + count(all_chunks) / count(key.chunks))
        for mention in key.chunks:
            n = mention.count
            score[mention.chunk] += rarity * n * (SATURATION + 1) / (n + SATURATION)

    for session in lookup.sessions:
        best_chunk    = highest score; ties: turn_id asc, then part asc
        session.score = score[best_chunk]
        session.keys  = its matched keys, rarest first; ties: key asc

    sort sessions by (score desc, session_id asc)
```

Counts come from the filtered lookup, so hidden sessions cannot move visible ones.

## The graph branch

```text
follow(seed_chunks, skip_keys, org, filter) -> sessions, best first:
    keys   = distinct keys of mentions(chunk.text) for each seed chunk, minus skip_keys   # existing mentions()
             and minus pairs of one word, such as "test test"
    cap    = clamp(ceil(GRAPH_MAX_SHARE × store.visible_chunks(org, filter)), 200, GRAPH_MAX_CHUNKS_CEIL)
                                                              # AD-H16; count cached per (org, projects) for 60 s
    lookup = store.lookup_keywords(org, keys, filter, cap)
    drop keys that only one visible session has               # for related: that only the source has
    return rank(lookup), keeping sessions that match at least 2 keys
```

The "at least 2 keys" rule stops one ordinary shared word from linking two sessions. A shared word pair counts as three keys: the pair and its two words.

## search

```text
search(scope, request):
    check_project(scope)
    filter = SessionFilter(scope.projects, retention)

    keys = query_keys(request.query)                         # existing, same Normalizer as ingest
    # With no keys, lexical and graph are empty: only stopwords or punctuation.

    at the same time: semantic = by_meaning(scope.org, filter, request)
                      lexical  = rank(store.lookup_keywords(org, keys, filter, no limit))
    if request.lists.graph (MCP only):                       # AD-H14, after both lists
        seeds = best chunk of the first SEED_CHUNKS sessions of lexical (any status)
                + of the first GRAPH_SEMANTIC_SEEDS sessions of semantic (status filter applied)
        key   = (org, projects, keys, those semantic sessions and best chunks,
                 store revision read before the lists)                          # AD-H17
        cached: the first 500 graph sessions; status is applied after the cache
        graph = cached[key] or follow(seeds, skip_keys = keys, org, filter), kept for GRAPH_CACHE_TTL
        drop every session of lexical or semantic from graph
    if request.status is set:                                # after seeding, before ranks are given
        drop sessions with another live status from lexical and graph
    graph = first GRAPH_MAX_HITS of graph

    fused = fuse(lexical, graph, semantic), first DEPTH_CAP
    page  = fused[offset .. offset + limit]
    next  = offset + limit if more of fused is left, else none
    return hits(page), next
```

```text
fuse(lexical, graph, semantic):            # a session in several lists gets the points of each
    for (rank, session) in lexical, counting from 1:  score[session] += LEXICAL_WEIGHT / (RRF_K + rank)
    for (rank, session) in graph,   counting from 1:  score[session] += GRAPH_WEIGHT   / (RRF_K + rank)
    for (rank, session) in semantic, counting from 1: score[session] += SEMANTIC_WEIGHT / (RRF_K + rank)
    sort by (score desc, session_id asc)
```

**Direct matches come before linked ones.** With `RRF_K` = 60, the direct match at rank 100 has at least 1/160, and the best session that is only linked has (1/3)/61 = 1/183. So within the depth cap, a session with a query word is above one that only shares words with such a session. `GRAPH_WEIGHT` is 1/3, or less if a small `RRF_K` needs that to keep the order (below 49).

**A match by meaning can come before a direct one,** since its list counts as much as the keywords.

**Direct matches get no graph points.** The first draft gave them some. Then a weak match that shares words with others could overtake the best match, if that one shares none.

## The semantic branch

```text
by_meaning(org, filter, request) -> sessions, best first:
    within SESSION_STORE_SEMANTIC_DEADLINE_MS:
        stop if the indexer or the health check knows of a problem
        # in this order, so the first code that applies is the one given:
        collection = the active collection:                     # embedder_mismatch, ...
            ready:   the one the indexer checked, without a read
            standby: read store_meta.index_collection (within half the deadline)
                     and the alias target, together;
                     stop with embedder_mismatch if either names another model or dim,
                     with record_store_failed / vector_index_* if a read fails,
                     with collection_missing if either names none;
                     else the alias target, even when the record names a newer own
                     version that is still being built
        vector = embedder.embed(request.query, with the model's instruction)   # embedder_*
        chunks = index.search(collection, org, projects, statuses, vector, min score, 10 per session)   # vector_index_*
    places = store.locate_chunks(org, chunks, filter, statuses)   # only those it admits
    return each session once, with its best chunk, first SESSION_STORE_SEMANTIC_MAX_SESSIONS
```

The response of a search that lacked something has no `X-Store-Revision`; see `rest-routes.md`.

A search never compares the query vector with an index built by another model (AD-20). The active collection must be a version of this process's own: the same prefix, model slug and dim, so two 1024-d models (Qwen3 0.6B and bge-m3) are told apart. Otherwise the code is `embedder_mismatch`, which wins over any embedder error of the same search, in every index state, standby included. In standby the record store's `store_meta.index_collection` is read too: `record_store_failed` if it cannot be, `collection_missing` if it or the alias names none. The query and the vector lookup go to the checked collection by name, not to the alias, so what was checked is what is searched; if a rebuild of the same model drops it meanwhile, that one search says `collection_missing`.

The index only suggests. It can be behind the store, so the store decides what is shown, and the text comes from the store.

Any problem makes the list empty, and search answers from the other two. The log line `search_finished` then has `output.mode` = `keywords` and the reason in `code`: `off`, `building`, `vector_index_unavailable`, `vector_index_failed`, `collection_missing`, `embedder_unavailable`, `embedder_unsupported`, `embedder_mismatch`, `record_store_failed`, `query_refused` or `deadline`. `session_store_search_mode_total` counts them.

## Building a hit

```text
hit(session):
    # keys: the query's for a direct match, the shared ones for a linked session,
    # none for one found only by meaning
    matched_keywords = for each key: its first written form in this session's own matching chunk
    match_offsets    = byte ranges of those keys in best_chunk.text      # new in the Normalizer module
    best_chunk_text  = best_chunk.text
    score            = score from fuse
```

The written form ("nhập" for the key `nhap`) comes from the session itself. The index also has a list of forms, but that list covers the whole org and could show words from hidden projects.

## related

```text
related(scope, request):
    check_project(scope)
    source = store.session(org, request.session_id)
    if source is none
       or not SessionFilter(scope.token_projects, retention).admits(source): NotFound

    seeds = the SEED_CHUNKS newest chunks of source
    at the same time:
        graph    = follow(seeds, skip_keys = none, org, SessionFilter(scope.projects, retention))
        semantic = index.search near the vectors of the seeds (index.vectors), min score,
                   one entry per session, within the deadline                  # AD-H15
    drop source, and sessions with another status than asked
    return fuse(graph, semantic × SEMANTIC_WEIGHT), first `limit`
    # index down, or a seed chunk without a vector yet: not complete (no X-Store-Revision)
    # the index is asked for room for the source's own chunks, which are dropped
    # MCP related_sessions keeps its shape; items may have no matched keyword now
```

`project_id` limits the results, not the source (decided 2026-12-07).

## get

```text
get(scope, request):
    check_project(scope)
    session = store.session(org, request.session_id)
    if session is none
       or not SessionFilter(scope.projects, retention).admits(session): NotFound
    project = store.project(org, session.project_id), or NotFound if it was just deleted

    transitions = last 10 applied, newest first
    turns       = order by (created_at desc, turn_id asc), skip up to the cursor, take `turns_limit`
    return session, project.name, transitions, turns, cursor of the last turn if more are left
```

## list

```text
list(scope, request):
    check_project(scope)
    rows = store.list_sessions(org, filter, request.status, request.cursor, limit + 1)
    next = keyset of row number `limit` if there is one more row, else none
    return first `limit` rows, next
```

`last_summary`, in every result, is the summary of the newest turn that has one.

## check_project

```text
check_project(scope):
    # A token with an allowlist was already checked by AuthContext::narrow.
    if scope.token_projects is All and scope.projects names one project
       and store.project(org, that project) is none: ForbiddenScope
```

## Worked example

The query is "lỗi đăng nhập". Its keys are `loi` and `nhap`: without its accent, "đăng" equals the stopword "đang", so it is dropped.

| Session | Text | Lexical rank | Graph rank | Score |
| --- | --- | --- | --- | --- |
| A | "Lỗi đăng nhập OAuth callback" | 1 | – | 1/61 = 0.0164 |
| B | "Form nhập địa chỉ" | 2 | – | 1/62 = 0.0161 |
| C | "Refresh token cho OAuth callback" | – | 1 | 1/183 = 0.0055 |

C has no query word. It is found because it shares `oauth`, `callback` and `oauth callback` with A.
