# Indexer scenarios

Each scenario of spec 05, story 3, is a pair of files with the same name:

- `expected_input/<scenario>.json`: what happens, step by step.
- `expected_output/<scenario>.json`: the log lines each step must give, and
  what is in the index after it.

The runner (`main.rs`) uses a real Postgres and a real Qdrant, and an embedder
that it can switch off. At the end of each scenario it also compares every point
with the rows in Postgres. Without the two variables it does nothing.

```bash
export SESSION_STORE_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/postgres
export SESSION_STORE_TEST_QDRANT_URL=http://127.0.0.1:6334
cargo test --manifest-path crates/session-store/Cargo.toml --test indexer -- --nocapture
```

With `--nocapture` it prints the input and the log of every step.

## Input

A step has a `step` name and one of these:

- `events`: a batch, as for `POST /v1/orgs/{org_id}/events`. `save` names the
  ids of its projects, in order. Write `{{name}}` to use one later. A prompt
  `{"parts": ["a", "b"]}` makes a turn of two chunks.
- `turns`: adds that many turns, each with one chunk, to `session_id`.
- `start` or `stop`: `indexer`, `second_indexer` or `qdrant`.
- `embedder`: `up`, `away`, `other_model`, `{"refuses": "word"}` or
  `{"away_after": 32}`, which is the number of texts.
- `drop_collection`: `true`.

## Output

- `log`: all lines with an `event`, in order, without `took_ms`. Left out, they
  are not compared.
- `index` (optional): the state and the changes that wait, as in `/readyz`.
- `points` (optional): how many there are.
- `outbox` (optional): how many rows of each kind.
- `<uuid>`, `<uuids>` and `<number>` stand for a value that differs each time.
