# Integration tests

Each case is a pair of files with the same name:

- `expected_input/<case>.json`: the requests to send, in order.
- `expected_output/<case>.json`: the response each request must get.

The runner (`main.rs`) starts a new server for every case, on a real port and
with `config.toml`, and fails if a response differs. To add a case, add the two
files. A file without its counterpart is an error.

```bash
cargo test --manifest-path crates/session-store/Cargo.toml --test integration_test
```

## Input

```json
[
  {
    "step": "redeem",
    "method": "POST",
    "url": "/v1/oauth/web/redeem",
    "body": { "handoff_id": "{{handoff_id}}" },
    "save": { "access": "/body/access_token" }
  }
]
```

- `bearer` (optional) is sent as `Authorization: Bearer …`.
- `headers` (optional) are sent as they are, such as the MCP headers.
- `save` (optional) keeps values of the response, found by JSON pointer, for
  later steps. Write `{{name}}` to use one, in the input or the output.
  `{{base_url}}` is always set.

## Output

```json
[{ "step": "redeem", "status": 200, "body": { "access_token": "<jwt>" } }]
```

- `status`, `redirect` (the `Location` header, as `url` and `query`) and `body`
  must match in full. Leave `redirect` or `body` out when there is none.
- `headers` (optional) lists the headers to check. Others are ignored. A
  `save` can read one listed here, such as `/headers/mcp-session-id`.
- An SSE body (a legacy MCP session) is compared as its last `data:` line.
- For values that change on every run, write `<uuid>`, `<jwt>`, `<datetime>` or
  `<string>` (any non-empty string) in place of the whole value.

## Signing in

GitHub is a local stub. The `code` given to the callback is the GitHub id of the
user to sign in, such as `100`; any code that is not a number is refused.
