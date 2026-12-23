# Server and SQL retirement review

Recommend nine deletions now. Hold the three SQL cases until the stronger database proof fails explicitly on missing prerequisites.

Source audit of the current working files. Paths below are relative to `crates/wyrd/`. Twelve candidates, including two router cases already counted in [the Rust audit](rust.md). Ten are additional. Of these twelve, three start a WyrdTestServer and one more opens a Postgres pool and acquires a migration lease. The gRPC setup cases use stub snapshots or a local router, despite the file name. No elapsed time or test run is claimed.

## Three redundant server starts

| File and test to retire | Existing survivor and falsifiable proof |
|---|---|
| `wyrd-testing/tests/server_platform/platform_admin_e2e.rs:205` · `initialization_happens_at_most_once` | Same file, `initialization_has_exactly_one_winner_under_concurrency` (4467) requires exactly one success, every loser returning `AlreadyInitialized`, and one persisted root. `an_operator_initializes_the_deployment_through_the_shipped_binary` (263) separately repeats initialization sequentially, checking refusal and absence of a second disclosure. Both use the same database uniqueness decision at `wyrd-server/src/boot/init.rs:97–111`. Keep both survivors, including the real binary. |
| `wyrd-testing/tests/server_transport/pg_router_smoke.rs:142` · `request_with_missing_header_returns_401_unauthenticated` | Strict subset of `unauthenticated_v1_request_returns_problem_json` (74). Same anonymous empty POST to `/v1/tenants/test-tenant-1/cards/upload/init`. The survivor requires HTTP 401 and the exact unauthenticated code, plus the problem media type, body status and request ID. |
| Same file, line 583 · `valid_token_is_not_rejected_by_default_deny_layer` | Equal proof in `request_with_real_jwt_passes_extractor` (111). Same minted admin role, method, path, content type and body, with a different test username. Both fail on 401 and pass on 500. Retaining one preserves the current assertion. Tightening it to the expected handler result is a separate improvement. |

The router cases prove only that upload-init request. Keep the independent unknown path, other mounted paths, missing verifier, and composed security checks. The two health endpoint tests at 46 and 247 have different assertions and do not qualify for outright removal.

## Five gRPC smoke duplicates

Here `smoke` means `wyrd-testing/tests/server_transport/pg_grpc_smoke.rs` and `tonic` means `wyrd-tonic/src/server/mod.rs`.

| Retire | Keep |
|---|---|
| smoke:27 · `build_grpc_router_health_only_succeeds` | tonic:587 · `build_grpc_router_health_only`, identical router inputs and success assertion. The live client test at smoke:159 also requires this build. |
| smoke:45 · `build_grpc_router_with_reflection_succeeds` | tonic:603 · `build_grpc_router_with_reflection`, same reflection-enabled build and success assertion. |
| smoke:63 · `publish_initial_health_not_serving_on_cold_boot` | tonic:629 · `drive_health_status_exits_on_cancel` calls the same initial publication on a false snapshot and a fresh reporter before spawning the consumer. |
| tonic:618 · `publish_initial_health_not_serving_on_cold_boot` | The same tonic:629 setup. Neither cold test reads the resulting health status. Both prove only completion without panic. |
| smoke:82 · `drive_health_status_exits_on_cancel` | tonic:629 · `drive_health_status_exits_on_cancel` covers identical cancellation, two-second timeout and join-panic check. |

The survivor scope matters. The full Wyrd family selects both crates together, and `wyrd-testing/Cargo.toml:139` enables the tonic server feature. A standalone `server_transport` filter or a default-feature-only tonic selection does not guarantee those owner tests execute. Preserve server-feature selection for affected CI. Keep smoke:159 · `grpc_health_transitions_to_serving_when_snapshot_passes` for real gRPC observation. Its current assertion checks the final serving state. Neither it nor the cold tests proves an initial NotServing response. Keep the separate warm snapshot input and the post-tick cancellation test until that coverage exists elsewhere.

## Three SQL cases with stronger database proof

Keep `wyrd-sql/tests/integration/pg_migration.rs:2072` · `cloud_issuer_crud_write_path_conflict_and_cascade`. It commits real inserts with a tenant connection, requires both duplicate writes to produce `SqlError::UniqueViolation`, requires `SqlError::FkViolation` while a binding exists and checks removal after clearing the binding.

| Retire | Reason |
|---|---|
| `wyrd-sql/tests/integration/pg_migration.rs:1689` · `cloud_issuer_fk_rejects_delete_with_live_binding` | A raw owner-role delete accepts any database error. The surviving test requires the specific FK refusal through the production query on the same relation. This removes a separate pool, lease, seed and cleanup. |
| `wyrd-sql/src/queries/auth/trusted_issuers.rs:316` · `plain_insert_has_no_on_conflict_clause` | SQL substring assertions are weaker than observing the issuer insert and duplicate error. |
| `wyrd-sql/src/queries/auth/workload_bindings.rs:278` · `plain_insert_has_no_on_conflict_clause` | Same reasoning for the workload binding insert. |

Before retiring SQL coverage, ensure the surviving case runs with **both** DSNs. It currently returns early if either is missing (2073–2078). The full gate provisions both. A selected DB lane missing one must fail. Credential-free test runs will no longer include the two SQL spelling checks. Keep the distinct service-account deletion cascade at line 1760.

## One extractor subset

Retire `wyrd-server-http/src/extract.rs:359` · `extractor_passes_real_jwt`. Keep `bearer_without_extension_extracts_handles_once` (461). It verifies a real minted user token through the same generic `HttpPrincipal::from_request_parts`, checks tenant identity and adds an exact projection count. The counting state wraps the real auth handles (386–414). Keep the middleware path and previously authenticated extension path.

The CLI parsing pairs inspected in [the Rust audit](rust.md) exercise different command namespaces. No standalone CLI deletion is justified by that similarity.
