# Story 5: pseudocode for reading sessions

Written before the code. Story 5a is implemented in `src/services/search.rs`, and 5b in `src/session_api/` and `src/http/sessions.rs`. Where they differ, the code is right.

| File | Covers | Build spec |
| --- | --- | --- |
| [search-service.md](search-service.md) | Store reads, ranking, `search`, `related`, `get`, `list` | story 5a |
| [rest-routes.md](rest-routes.md) | Routes, arguments, cursors, response bodies, errors | story 5b |

## One request, end to end

```text
POST /v1/orgs/{org_id}/sessions/search
  │
  ├─ rate limit ─ authenticate ─ read revision      existing middleware (http::org_routes)
  │
  ├─ session_api::search                             5b: check arguments, decode cursor
  │     └─ AuthContext::narrow(project_id)           existing: org + projects the caller may see
  │
  ├─ Search::search                                  5a: the only SessionQuery
  │     ├─ lexical list   sessions with the query's words
  │     ├─ graph list     sessions sharing words with the best of those
  │     └─ RRF            one ranked list, one page
  │           └─ RecordStore                         5a: filters by project and retention inside the store
  │
  └─ session_api: snippets, cursor, JSON             5b: + X-Store-Revision read in the first step
```

Story 7 mounts `/mcp`, which already calls `SessionQuery`. It gets the same results because it calls the same `session_api` functions.
