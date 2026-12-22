# session-store

session-store keeps the sessions that local servers send it, in Postgres, and
indexes their text by meaning in Qdrant, with vectors from one embedding model.
It runs in the remote stack (`crates/remote`, see its README) or on its own
(`docker-compose.yml` here, whose header says how). Its settings are in
`.env.example`.

## Using a cloud embedder

By default session-store embeds with `qwen3-embedding-0.6b`, served on the
operator's own hardware, and needs no key. To use OpenAI's
`text-embedding-3-small` instead, set these five variables (in
`crates/session-store/.env` for compose, which passes them to the container in
both the remote stack and this directory):

```env
SESSION_STORE_EMBEDDER_DEPLOYMENT=cloud
SESSION_STORE_EMBEDDER_MODEL=openai/text-embedding-3-small
SESSION_STORE_EMBEDDER_BASE_URL=https://api.openai.com/v1
SESSION_STORE_EMBEDDER_API_KEY=sk-...
SESSION_STORE_EMBEDDER_ALLOW_CLOUD=true
```

**Warning:** with a cloud model, the vendor receives the session text of every
org in this store, all of it under one account, the one the key belongs to.
Turn it on only if every org may have its conversations sent there.

The key is sent only over https, so the base URL must be `https://`; it lives
only in the stack's env, from your secret store, and is never logged.
`docker compose config` does print it, so do not share that output. Leaving
`SESSION_STORE_EMBEDDER_API_KEY` or `SESSION_STORE_EMBEDDER_ALLOW_CLOUD` empty is
the same as not setting it.

`GET /readyz` shows which embedder a running server is configured with, as
`embedder.deployment` (`on_premise` or `cloud`) and `embedder.model_id`. It needs
no token, and never shows the base URL or the key. There is no `embedder` when
`index.state` is `off`, nor in a 503 answer (the database is away), which holds
only an error. The fields say what is configured; whether it works is in
`index.state`.

Switching to the cloud model, or back, is a change of model: it is
stop-the-world and wipes session-store's data. Follow
[Changing the embedding model](#changing-the-embedding-model), not just these
settings.

## Changing the embedding model

One deployment has exactly one embedding model, set by
`SESSION_STORE_EMBEDDER_DEPLOYMENT` and `SESSION_STORE_EMBEDDER_MODEL` (empty is
the default, `on_premise` and `qwen3-embedding-0.6b`). Changing it is
stop-the-world, and for now it also wipes session-store's data.

**This applies only while the stored data is test data.** A wipe deletes every
session in the store. Changing the model of a store that keeps a real org's data
needs a migration that rebuilds `session_cards` and `keywords` and recomputes
the edges per `model_id`. That migration is deferred: see the Deferred row
"Model-change migration" of AD-20 in the architecture spine, which must be
revisited before a real org's data is stored.

Before you wipe anything, check that the new pair is one this build supports:

| `SESSION_STORE_EMBEDDER_DEPLOYMENT` | `SESSION_STORE_EMBEDDER_MODEL` | dim |
| --- | --- | --- |
| `on_premise` (the default) | `qwen3-embedding-0.6b` (the default) | 1024 |
| `cloud` | `openai/text-embedding-3-small` | 1536 |

Any other pair and the server refuses to start (`embedder_unsupported`). A
`cloud` model also needs `SESSION_STORE_EMBEDDER_ALLOW_CLOUD=true`, or the
server refuses to start (`cloud_not_allowed`): the vendor receives the session
text of every org. OpenAI also needs `SESSION_STORE_EMBEDDER_API_KEY`, which is
sent only over https: with a key, `SESSION_STORE_EMBEDDER_BASE_URL` must be an
`https://` URL (`https://api.openai.com/v1`), or the server refuses to start
(`invalid_config`). The key lives only in the stack's env; no log, error or
`/readyz` answer shows it. A refused key fails startup with "the embedder refused
access: check the API key". The key is read only at startup: to rotate it,
change it and restart session-store. A key revoked while it runs stops indexing
(the log says access was refused) until it is replaced and the server restarted.

Every request names the model in its `model` field. llama-server repeats any
name it is sent, so for a self-hosted model a wrong model behind the URL is
caught only if its dim differs; make sure the URL serves the model you set.

The variable takes the `model_id` (`qwen3-embedding-0.6b`), not the slug seen in
collection names (`qwen3-embedding-0-6b`).

1. **Stop every session-store process.** None with the old model may run while
   one with the new model starts.
2. **Wipe session-store's data, and only it: its Postgres and its Qdrant, both,
   never one.**
   - A stack started with `pnpm run remote:dev` or `remote:dev:full` already
     deletes all data of the stack when it stops, `remote-db` included. Stop
     it, and go on to step 3.
   - A remote stack started with `up -d`, from `crates/remote` (the usual way):

     ```bash
     docker compose --env-file .env.remote rm -sf session-store postgres qdrant
     docker volume ls --filter name=postgres-data --filter name=qdrant-data
     docker volume rm remote_postgres-data remote_qdrant-data
     ```

     `rm -sf` stops and removes only those three; the rest of the stack keeps
     running, and `remote-db` and its volume stay. The volume names start with
     the compose project, which is `remote` unless `-p`, `COMPOSE_PROJECT_NAME`
     or another directory name says otherwise: remove the names
     `docker volume ls` shows.
   - session-store on its own, from `crates/session-store`:

     ```bash
     docker compose down -v
     ```
   - session-store run outside compose: drop its database and delete its
     Qdrant collections (or point it at a fresh database and Qdrant) before
     starting it with the new model.
3. **Change the model:** set `SESSION_STORE_EMBEDDER_DEPLOYMENT` and
   `SESSION_STORE_EMBEDDER_MODEL` (in `crates/session-store/.env` for compose),
   and point `SESSION_STORE_EMBEDDER_BASE_URL` at an embedder that serves that
   model.
4. **Start** the stack again (`docker compose --env-file .env.remote up -d` in
   `crates/remote`, or `docker compose up -d` here).
5. **Watch the index:** `GET /readyz` (for example
   `curl -s http://localhost:8090/readyz`) shows the new model in
   `embedder.model_id`, and `index.state` going from
   `building` to `ready`. The rebuild takes time: an M2 embeds about 5 chunks
   per second (see the header of `docker-compose.yml`). Until `index.state` is
   `ready`, search finds by keywords only. Local servers notice the new, empty
   store and send their sessions again.

### What a missed step looks like

When session-store starts with a model other than the one that built the
recorded index, it logs one warning, `event = "embedding_model_changed"`, with
its own `model_id`, the `recorded_model_id` (`unknown` when this build does not
know the model) and the `recorded_collection`. It is logged once, on the first
start after the change: the indexer then records its own collection. Find it
with `docker compose logs session-store`. It means Postgres (`store_meta`) was
not wiped: the indexer builds a new collection, but only the chunks are
rebuilt. Running the wipe above afterwards still fixes the store; wipe both
volumes, never one.
