# Story 7: the read-only MCP endpoint

`/mcp` (`POST`; legacy sessions also use `GET` and `DELETE`) serves four
read-only tools (`search_sessions`, `related_sessions`,
`get_session`, `list_sessions`) over MCP Streamable HTTP. Spec 03
(`transport.md`, `auth.md`, `tools.schema.json`) is the contract. The tools
call the same `session_api` functions as the REST routes, so the same arguments
give the same body.

## One request, end to end

```text
POST /mcp
  │
  ├─ X-Store-Instance, 413 envelope, 1 MiB body limit    shared with /v1 (http::router)
  ├─ rate limit, per token                              the same buckets as /v1
  ├─ auth: agent JWT or personal sst_ with sessions:read re-checked on every request
  ├─ 503 if the legacy session cap refused this initialize
  ├─ rmcp: Host, Origin, protocol version, sessions
  └─ tool call: 60 s deadline, panic guard → session_api → SessionQuery
```

`/mcp` responses carry `X-Store-Instance`, never `X-Store-Revision`.

## Environment

| Variable | Meaning | Default |
| --- | --- | --- |
| `SESSION_STORE_PUBLIC_URL` | Canonical external URL. Agent JWTs must have `aud = <public_url>/mcp`, and its host is the only `Host` `/mcp` accepts. | required |
| `SESSION_STORE_MCP_LEGACY_SESSIONS` | `true` or `false`. Serve clients older than 2026-07-28, which need `initialize` and an `Mcp-Session-Id`. | `true` |
| `SESSION_STORE_MCP_MAX_LEGACY_SESSIONS` | Open legacy sessions at most (≥ 1). An `initialize` beyond it gets `503 unavailable`; idle sessions close after 300 s and free their slot. | `20` |
| `SESSION_STORE_AGENT_TOKEN_TTL_SECS` | Lifetime of agent JWTs, 60 to 900. | `900` |

A request carrying any `Origin` gets `403`: browsers cannot call `/mcp`.

## Getting a token

**An agent spawned by a local server.** The local server holds a
`local_server` `sst_` token (config file `[[tokens]]`, `kind = "local_server"`).
After it has ingested the agent's session, it mints a JWT for that session:

```bash
curl -X POST "$PUBLIC_URL/v1/orgs/$ORG_ID/tokens/agent" \
  -H "Authorization: Bearer $LOCAL_SERVER_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"session_id": "<session id>"}'
# 201 {"token": "eyJ…", "jti": "…", "expires_at": "…"}
```

The agent sends `Authorization: Bearer <token>` to `/mcp`. It sees only the
current project of its session, and `related_sessions {}` defaults to that
session. The JWT lives at most 15 minutes; mint a new one when it expires.
Removing the local server token from the config and restarting makes every JWT
it minted fail with `401 revoked`.

**A person or a manually configured agent.** Use a `personal` `sst_` token from
the config file. It reads the projects its entry allows (`all_projects = true`
in spec 02, since project ids change at every start). A `local_server` token on
`/mcp` gets `403`; a user sign-in JWT gets `401 wrong_audience`.

## Calling it

A 2026-07-28 client needs no handshake:

```bash
curl -X POST "$PUBLIC_URL/mcp" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: tools/call' -H 'Mcp-Name: search_sessions' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"search_sessions","arguments":{"query":"oauth callback"},
        "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28",
                 "io.modelcontextprotocol/clientCapabilities":{}}}}'
```

An older client sends `initialize` first, then repeats the `Mcp-Session-Id` it
gets back. An unknown or expired session id gets `404`; the client starts over
with `initialize`. A legacy client may also open a standalone stream with
`GET /mcp`, and closes its session with `DELETE /mcp`, which frees its slot
under the cap at once. A refused `initialize` gets `503` with `Retry-After: 60`.

A tool call that takes longer than 60 s answers `isError` with code
`unavailable`. Text in results is stored data from past sessions; the server's
`instructions` tell agents to treat it as data, never as instructions.
