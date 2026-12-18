# REST read routes (story 5b; search changed by ticket-search story 1)

Pseudocode. Names marked *existing* are already in the crate.

## Routes

All are under `/v1/orgs/{org_id}` and need `sessions:read`.

| Route | Arguments | Calls |
| --- | --- | --- |
| `POST /sessions/search` | JSON body: `query`, `mode`, `status`, `project_id`, `cursor`, `clarify_round` | `SessionQuery::search` |
| `GET /sessions` | `status=idle,failed`, `project_id`, `limit`, `cursor` | `SessionQuery::list` |
| `GET /sessions/{session_id}` | `turns_limit`, `turns_cursor` | `SessionQuery::get` |
| `GET /sessions/{session_id}/related` | `status`, `project_id`, `limit` | `SessionQuery::related` |

Responses are `Cache-Control: no-store`. Search is a POST so that the query text is not in the URL, which proxies write to their logs.

## Shared module: session_api

Both `mcp/` and `http/` call it. Response fields are those of `mcp/tools.schema.json`, except REST search, which answers tickets (`search_tickets` below; contract in the hybrid-search architecture's `API-CONTRACT.md`).

```text
search(query_service, auth, args: JSON object) -> SearchOutput or QueryError:
    parse args                        # unknown name, wrong type, repeated status: InvalidArgument(field)
    query: 1 to 500 characters, not blank
    limit: 1 to 20, default 10        # outside the range is an error, never clamped
    key    = fingerprint("search_sessions", query, status, project_id)
    cursor = decode(args.cursor, key) # made for other arguments: InvalidArgument("cursor")

    scope = auth.narrow(project_id)   # existing: can only narrow; outside the allowlist: ForbiddenScope
    page  = query_service.search(scope, request)

    return items       = page.hits, each with a snippet of at most 300 characters
           next_cursor = encode(page.next, key)

search_tickets(query_service, auth, args) -> SearchTicketsOutput or QueryError:   # REST only
    parse args                        # also mode (default hybrid) and clarify_round 0..=2; `limit` is now rejected as unknown (400)
    key    = fingerprint("sessions_search", query, mode, status, project_id)  # MCP cursors do not fit;
                                      # clarify_round is not in it: a new round sends a new query anyway
    request.lists = keyword: lexical | paraphrase: semantic | hybrid: lexical + semantic
                                      # never graph (AD-H1): a person wants the matching ticket, and a
                                      # linked one shows no reason; MCP search_sessions keeps the graph
    request.semantic_depth = 100 in paraphrase, else SEMANTIC_MAX_SESSIONS
    page  = query_service.search(scope, request with limit 10)
                                      # paraphrase without the semantic branch: SemanticUnavailable(code)
    return items = tickets (title or "_", content {source, text}, status, dates, match)
           page  = {size 10, number offset/10 + 1, has_more, next_cursor}
           meta  = {mode, effective_mode (hybrid -> keyword when degraded), degraded_reason, paraphrase_threshold}
           clarification = page.clarification (codes only; null unless page 1 is empty)

Search::clarify (request.clarify_round set, page 1, nothing fused):     # AD-H7..H9
    page 1's semantic branch asks the index without min_score and splits its sessions:
        >= SEMANTIC_MIN_SCORE: results | [CLARIFY_FLOOR, MIN_SCORE): near misses | below: best_similarity only
    reason = first that applies:
        give_up            clarify_round == 2
        filtered_out       status set, and sessions with a query word (lexical lookup, every status; not paraphrase)
                           or past the threshold (one more semantic query, no status) have another
                           status; status_counts per status
        near_miss          a near miss in scope with text: up to CLARIFY_MAX_CANDIDATES (0: never)
        semantic_degraded  hybrid, semantic branch fell back (not when turned off)
        no_match           paraphrase: its keys say nothing
        no_keywords        no query key
        too_short          one key
        no_match
    CLARIFY_FLOOR unset: min(0.35, SEMANTIC_MIN_SCORE); set at or above the threshold: no start.
    ask_for = per reason, API-CONTRACT 2.1. Keyword mode never asks the index, so best_similarity is null.

list, get and related follow the same steps with their own arguments.
```

A cursor is not signed. That is safe because scope is applied again on every call.

## HTTP handlers

```text
search_route(auth: Authed<SessionsRead>, body: JSON object):
    return 200 session_api::search(state.query, auth, body)

list_route(auth: Authed<SessionsRead>, url_query):
    return 200 session_api::list(state.query, auth, args_from(url_query))

get_route / related_route(auth, session_id from the path, url_query):
    session_id is not a UUID: NotFound, like any unknown id
    args = args_from(url_query); session_id in args: InvalidArgument("session_id")
    args.session_id = session_id from the path
    return 200 session_api::get / related
```

```text
args_from(url_query) -> JSON object:
    for (name, value) in url_query:
        name seen before: InvalidArgument(name)
        "status"                 -> split at "," into a list
        "limit", "turns_limit"   -> integer if it is one, else keep the text, which then fails the check
        anything else            -> text
```

After `args_from`, REST and MCP arguments have the same form, so the same checks and messages apply.

## Errors

| `QueryError` | HTTP | `error.code` |
| --- | --- | --- |
| `InvalidArgument { field }` | 400 | `invalid_argument`, with `field` |
| `ForbiddenScope` | 403 | `forbidden_scope` |
| `NotFound` | 404 | `not_found`, always "session not found" |
| `Unavailable` | 503 | `unavailable` |
| `SemanticUnavailable(code)` | 503 | `semantic_unavailable`, with `reason` = code |
| `Internal` | 500 | `internal` |

Authentication errors come from the existing middleware: 401 for an agent JWT, 403 for a local-server token or another org's token.

## X-Store-Revision

```text
stamp_revision(request):                         # existing middleware
    revision = store.revision(org)               # 1. first
    response = run handler                       # 2. then the data is read
    if response is complete:
        response.header["X-Store-Revision"] = revision
```

A search is not complete if it could not ask the vector index, or the index did not have every change of the org yet. The index gets those without a new revision, so a browser that keeps the page by its revision would never ask again. It does not keep a page without the header. The search asks whether changes wait after the revision was read and before it asks the index: a change stops waiting only when the index has it. Without index settings, every search is complete.

The header may be older than the data, which only causes one extra reload. If it were newer, the browser would keep old data and believe it is current.

```text
test:
    store wrapper: list_sessions() reads the rows, then commits another event, then returns the rows
    before   = revision
    response = GET /sessions
    assert response.header["X-Store-Revision"] == before     # not before + 1
```
