# Rust test audit outside SDK and Bifrost suites

Current working files, including the relocated server tests. These are source counts and proposed changes. No test execution or elapsed-time estimate. A scan for repeated Rust test bodies (ordinary multiline functions, whitespace and line comments stripped) across `crates/{wyrd,wyrd-spec,shared,skald}` excluding paths containing `bifrost` produced only three matching pairs above 35 normalized characters. They exercise different crates or command types. The more expensive duplication appears when comparing setup and assertions, even where bodies differ.

## First cuts

**Remove 24 server starts per full selection** in `crates/wyrd/wyrd-testing/tests/server_transport/`.

| Source | Current cost and replacement | Proof retained |
|---|---|---|
| `pg_openapi_contract.rs:248–2686` | 22 async tests each start an in-process server, fetch the same served document and shut down. Those are their only awaits. Fetch once via `served_document` (line 91), shut down, then run all 22 named checks against the borrowed JSON. | Real composed router and media type, inventory, security, status/code mapping and all response shapes. Preserve named failure context. Keep the eight other tests outside this consolidation, including live refusals and bound HTTP. |
| `pg_router_smoke.rs:46,247` | Two identical anonymous health requests. Combine into one. | 200, exact body, no request ID and no problem media type. |
| `pg_router_smoke.rs:74,142` | The latter missing-header test repeats a strict subset of the former. Retire the latter. | Same method, URI and empty body. The former also checks problem media type, request ID and body status alongside 401 and stable error code. |
| `pg_router_smoke.rs:111,583` | Same admin role, minted-token flow, upload path and body shape, differing username. Retain one minted-token scenario. | Both only exclude 401. Establish the expected downstream status and response for that input so the survivor rejects an arbitrary 500. |

The OpenAPI choice loses independent nextest selection and a panic can hide later checks. Keep labeled checks and collect defects where practical. If independent filtering matters, group by contract family and count actual starts again. Keep separate boots for mutated readiness, shutdown, storage faults, issuer configuration, and other cases relying on a fresh process or cold state. The serial selector in `mise.toml:654` is a standalone task. Full-gate execution comes from `test:wyrd` via `scripts/run-family-tests.sh` and default nextest groups.

**Remove one duplicated MCP journey execution.** The ignored gateway test in `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/gateway.rs:93` is explicitly selected in the gateway shard (`mise.toml:380`) and caught by the Bifrost shard's entire ignored MCP binary (lines 582–599). Keep the gateway owner, exclude this case from the Bifrost gate selector, and verify affected-path selection in `.github/scripts/select-ci.py`. Compare full and affected selections by package, binary and test name. Keep standalone commands complete. The CLI proxy in `wyrd-cli/tests/mcp_journey.rs` covers a real stdio child and the MCP HTTP tests in `wyrd-mcp/src/client.rs` cover headers and bounded retries. Neither substitutes for the gateway authorization journey.

## Reduce repeated SQL work at its owner

`crates/wyrd/wyrd-sql/tests/integration/pg_migration.rs:1045–2081` contains 15 calls to `migrate_under_lease(store.pool())` following the explicit idempotence test. Each takes a database-wide lease (lines 55–63). The full Wyrd family already migrates at lane startup (`mise.toml:156–165`). These calls are migration checks against an existing schema, not 15 proven full rebuilds.

* Keep the refresh-token and cloud-issuer index inspections (1045, 1629) until the migrated schema checks (947) fail closed on missing prerequisites and demonstrate equivalent coverage. Keep the behavioral same-tenant collision and cross-tenant acceptance case (1077), require the precise unique-violation result, and keep RLS exercised as the app role. A catalog assertion cannot prove either behavior.
* Keep isolated template clones for ordinary CRUD tests that need mutable isolation. The client-only Rust SDK exception does not extend to SQL fixtures. Cover the standalone `test:sql:inner` path (2394), which does not pre-migrate explicitly. Keep genuine upgrade, empty-install, failure, lease and idempotence scenarios independent. Check setup durations and lock waits before expanding this change.
* Twenty test bodies in this file return early if `database_url()` is absent. That helper also maps DSN resolution errors to absence (2387). Exclude DB cases by selection in credential-free jobs and fail explicitly on missing prerequisites in selected jobs. A faster green result from skipped setup is invalid.

## Smaller cleanup and deliberate keeps

* `crates/wyrd-spec/src/vala/trace/mod.rs:345–379` has five tests whose exact strings are checked again at 2229. Retain the latter. Three count-only checks at 382–394 duplicate the current lengths in the membership and length checks at 2113–2226. Keep the counters as independent checks on cardinality. The sync tests would allow both lists to grow together. Keep wire spelling, omissions, zero-ID rejection, and boundary values.
* `crates/skald/skald-spec/src/prompt.rs:2550–2590` can table-drive the three OpenAI placeholder spellings with labeled inputs. Keep the distinct Gemini projection at 3117. This is minor process and maintenance savings only.
* `crates/shared/wyrd-client/src/state.rs:3628,3891` checks pointer identity through typed Prompt and generic Card accessors. Use a single typed bundle with two aliases to check both accessors if fixture time warrants it. Keep divergent graph, digest and path-escape failures independent. Identical source for `no_sqlx_in_crate` in the auth issue and verify crates scans different directories. The dependency guard at `scripts/checks/deps.sh:48` explicitly targets only verify, so deleting both would drop coverage.
* Retain CLI subcommand parsing in each namespace. The similarly named credential revocation tests under `crates/wyrd/wyrd-cli/src/{principal,platform}/credential.rs` resolve different command types. Consolidated binaries already exist for CLI and MCP. Repacking them would not eliminate per-test nextest process setup.
