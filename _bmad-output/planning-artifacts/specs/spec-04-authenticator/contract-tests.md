# Contract and acceptance tests (spec 04)

Run against both adapter sets unless marked *PG only*. Spec 03's CT-A-* rows must also pass unchanged against `AuthService`.

## Fixtures

| Name | Definition |
| --- | --- |
| Org A, Org B | Org A projects `PA1`, `PA2`; session `SA1` in `PA1`. Org B project `PB1`, session `SB1`. |
| `U_admin`, `U_member`, `U_out` | Admin of A; member of A; member of B only. |
| `J_admin`, `J_member`, `J_out` | Their user access JWTs. |
| `L_A` | Local-server `sst_` of A. |
| `P_all`, `P_pa1` | Personal `sst_` of A: `all_projects`; allowlist `{PA1}`. |
| `G` | Agent JWT minted by `L_A` for `SA1`. |
| Fake provider | Test `AuthorizationProvider` returning a fixed profile. |

## Handoff (CAP-1)

| ID | Case | Expect |
| --- | --- | --- |
| CT-H-01 | init → start → callback → redeem with matching verifier | 200 tokens; claims per tokens.md (`iss`, `aud`=`<public>/v1`, `kind=user`, `sid`, `jti`, `kid` header). |
| CT-H-02 | redeem with wrong `app_verifier` | 401, `handoff_invalid`. |
| CT-H-03 | redeem twice | second → 401, `handoff_invalid`. |
| CT-H-04 | redeem after 10 min | 401, `handoff_invalid`. |
| CT-H-05 | init with `return_to=https://evil.example/` | 400 `invalid_argument`, `field:"return_to"`. |
| CT-H-06 | init with `return_to=http://127.0.0.1:3000/cb` and with `SESSION_STORE_WEB_UI_ORIGIN` origin | 200. |
| CT-H-07 | init with unconfigured provider | 404 `not_found`. |
| CT-H-08 | callback with `error=access_denied` | 302 to `return_to?error=access_denied`. |

## Refresh and logout (CAP-2)

| ID | Case | Expect |
| --- | --- | --- |
| CT-R-01 | refresh with current token | 200 new pair; new refresh `jti` ≠ old. |
| CT-R-02 | refresh with previous token within overlap | 200, the current pair, no rotation. |
| CT-R-03 | refresh with previous token after overlap | 401 `revoked`; session revoked; `J` of that session → 401 `revoked`. |
| CT-R-04 | refresh with an access JWT | 401 `wrong_audience`. |
| CT-R-05 | logout, then same access JWT on `/v1/me` | 401 `revoked`. |
| CT-R-06 | **expired** access JWT (`exp` = now − 31 s) | 401 `expired`. |

## Org and role (CAP-3)

| ID | Case | Expect |
| --- | --- | --- |
| CT-O-01 | **cross-org path:** `J_out` on `/v1/orgs/A/sessions…` | 403 `forbidden_scope`; message identical to CT-O-02. |
| CT-O-02 | `J_out` on `/v1/orgs/<random uuid>/sessions…` | 403, same message. |
| CT-O-03 | **non-admin reindex:** `J_member` on `POST /v1/orgs/A/admin/reindex` (*PG only*) | 403, `scope="admin:reindex"`. |
| CT-O-04 | `J_admin` reindex; demote to member; same JWT again (*PG only*) | 2xx, then 403. |
| CT-O-05 | **cross-org path:** `L_A` on `POST /v1/orgs/B/events` | 403 `forbidden_scope`. |

## Token management (CAP-4, *PG only*)

| ID | Case | Expect |
| --- | --- | --- |
| CT-T-01 | `J_member` creates `personal` with `project_ids:[PA1]` | 201 with `token`; DB holds SHA-256 only; `GET` never returns `token`. |
| CT-T-02 | create `personal` with neither `all_projects` nor ids | 400 `field:"project_ids"`. |
| CT-T-03 | create `personal` with `PB1` | 400 `field:"project_ids"`. |
| CT-T-04 | create `local_server` with `project_ids` | 400. |
| CT-T-05 | `J_member` lists: sees own only; `J_admin` sees all | as stated. |
| CT-T-06 | `J_member` deletes another member's token | 404. `J_admin` deletes it → 204. |
| CT-T-07 | `L_A` calls `POST /v1/orgs/A/tokens` | 403 `scope="tokens:manage"`. |
| CT-T-08 | `expires_at` passed, then use token | 401 `expired`. |

## Agent issuance (CAP-5)

| ID | Case | Expect |
| --- | --- | --- |
| CT-AG-01 | `L_A` mints for `SA1` | 201; `exp − iat` = configured TTL ≤ 900; claims `org_id`=A, `project_id`=PA1, `session_id`=SA1, `parent_jti`=`L_A.id`, `aud`=`<public>/mcp`, `scope`. |
| CT-AG-02 | `L_A` mints for `SB1` or a random id | 404 `not_found`, same message. |
| CT-AG-03 | `J_admin` or `P_all` mints | 403 `scope="tokens:agent"`. |
| CT-AG-04 | body adds `project_id`, `org_id` or `ttl` | 400 (unknown field); never honoured. |
| CT-AG-05 | `G` on `/v1/orgs/A/sessions…` | 401 `wrong_audience`. |
| CT-AG-06 | Startup with `SESSION_STORE_AGENT_TOKEN_TTL_SECS=901` | process exits non-zero. |

## Matrix (CAP-6)

| ID | Case | Expect |
| --- | --- | --- |
| CT-M-01 | Every cell of endpoints.md scope matrix | status as in the cell. |
| CT-M-02 | **wrong scope:** `P_all` on `POST /v1/orgs/A/events` | 403 `scope="sessions:write"`. |
| CT-M-03 | **wrong scope:** `L_A` on `/mcp` | 403 `scope="sessions:read"`. |
| CT-M-04 | **personal outside allowlist:** `P_pa1` reads with `project_id=PA2` (REST and MCP) | 403 `forbidden_scope`. |
| CT-M-05 | **personal outside allowlist:** `P_pa1` gets a session in `PA2` | 404 `not_found`, same as a random id. |
| CT-M-06 | `P_pa1` list without project filter | only `PA1` sessions. |
| CT-M-07 | JWT with `alg: none`, with `HS512`, and with wrong `kid` | 401 `bad_signature`. |
| CT-M-08 | Token in `?access_token=` only | 401 (`Missing`). |
| CT-M-09 | Store unreachable during an `sst_` lookup | 503 `unavailable`. |

## Revocation (CAP-7)

| ID | Case | Expect |
| --- | --- | --- |
| CT-V-01 | **revoked parent:** revoke `L_A` (PG: `DELETE`; RAM: remove from config + restart), then `G` on `/mcp` | 401 `revoked`. |
| CT-V-02 | `session_moved` SA1 → PA2, then `G` lists | only `PA2` sessions. |
| CT-V-03 | `session_deleted` SA1, then `G` | 401 `session_gone`. |
| CT-V-04 | Member `U_member` removed from A (*PG only*, via repository fn) | `J_member` → 403 on A; their `sst_` → 401 `revoked`; agent JWTs from those → 401 `revoked`. |
| CT-V-05 | Restart with a new `SESSION_STORE_JWT_SECRET` | `J_admin`, `G` → 401 `bad_signature`; `L_A`, `P_all` still 200. |
| CT-V-06 | `project_deleted` PA1 (*PG only*) | `P_pa1` lists nothing; never sees PA2. |

## Unit

| ID | Case |
| --- | --- |
| CT-U-01 | Reason precedence in errors.md, one test per adjacent pair. |
| CT-U-02 | `AuthContext::narrow` table (spec 03 CT-U-02). |
| CT-U-03 | `sst_` generator: prefix, length 47, base64url alphabet, SHA-256 matches `shasum -a 256` of the string. |
| CT-U-04 | No bearer, app code or verifier in captured `tracing` output across the suite. |
