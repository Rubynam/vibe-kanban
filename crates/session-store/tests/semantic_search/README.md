# Scenarios of search by meaning

Each scenario of spec 05, story 4, is a pair of files with the same name:

- `expected_input/<scenario>.json`: what happens, step by step.
- `expected_output/<scenario>.json`: the answer of each search, and the log lines
  it must write.

The runner (`main.rs`) uses a real Postgres and a real Qdrant, both behind a proxy
that it can stop, and an embedder with fixed vectors. Without the two variables
the scenarios do nothing.

```bash
export SESSION_STORE_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/postgres
export SESSION_STORE_TEST_QDRANT_URL=http://127.0.0.1:6334
cargo test --manifest-path crates/session-store/Cargo.toml --test semantic_search -- --nocapture
```

With `--nocapture` it prints the input, the answer and the log of every step.

## Input

A step has a `step` name and one of these:

- `search`: `query`, and optionally `projects`, `statuses`, `limit` and
  `"page": "next"`, which goes on after the search before it.
- `events`: a batch, as for `POST /v1/orgs/{org_id}/events`. `save` names the ids
  of its projects, in order. Write `{{name}}` to use one later.
- `start` or `stop`: `indexer`, `qdrant` or `postgres`. The health check of Qdrant
  stops with the indexer.
- `embedder`: `up`, `away`, `other_model`, `slow` or `{"refuses": "word"}`.
- `drop_collection`: `true`.

`"org": "other"` is for another org. While an indexer runs, a step without
`search` ends when the index is ready and has every change, or is in the state
that `until` names.

The embedder knows a few topics (`TOPICS` in `main.rs`): "đăng nhập" and "sign-in"
are the same to it. The similarity of two texts is how far they are about the
same topics.

## Output

- `answer`: `hits` and whether there are `more`, or `unavailable`.
- `log`: all lines about search, in order, without `took_ms`.
  `output.complete` is whether the response would have `X-Store-Revision`.
  `output.graph_cache` is `none` if no session was found to start the graph from,
  `hit` if the same search ran before at the same revision of the org, else
  `miss`. Starting the indexer also starts an empty cache.
- `<number>` stands for a number that is not fixed.
