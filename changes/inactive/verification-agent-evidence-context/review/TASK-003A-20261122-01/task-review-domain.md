# TASK-003A domain review

Subject: base `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5` → candidate `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`. Independent discovery; no other reviewer reports consulted. Reviewed source remained immutable. No `.codegraph/` exists.

## Scope and grounding

Reviewed tenant/trust/persistent-data boundaries under approved spec revision 8, especially REQ-006 and REQ-009, TASK-003A scenarios 1/4/5/6/8, root and SQL AGENTS.md, changes/spec-driven-development.md, TESTING.md, maintainer/Rust/error/agent-surface guides, architecture/wyrd-design.md Experiment, architecture/bifrost-design.md Experiment tracking history, and architecture/wyrd-security-posture.md Tenant and data isolation/Postgres tenant binding.

Traced `RecordRunRequest`/`TableOutputRows` → HTTP `Tracking::record` → `RunState`/`BoundOutput` → SQL coordination and Bifrost revisions → `HistoryReader::recorded`/output counts → `get_run`/complete-only search. Also inspected the shared client's schema/layout/identity stamping, existing Arrow sender and Scribe ingress tenant/attribution checks, and existing `SystemReadAuthority::resolve` table-UID grants. Cross-tier consumer and lifecycle completeness beyond these boundaries are assigned elsewhere.

## Boundary coverage

| Existing reference | Implementation and proof inspected | Assessment |
|---|---|---|
| REQ-009; scenario 1; SQL authority | `experiment_runs.rs` accepts `&mut TenantConn`, uses bound data, caller-owned commit; no raw pool or new manual tenant predicate. Existing creation migration forces RLS/composite tenant FK. New forward migration adds only nonnegative `hardware_rows` and drops the expressly approved unused index; source search finds index only in creation/drop migrations. Task records SQL lane and migration idempotence PASS. | PASS |
| REQ-007/009; scenario 4; tenant authority | `Tracking::conn` binds authenticated caller tenant; history opens SYSTEM authority for that same tenant. `SystemReadAuthority::table_uid` resolves within tenant catalog or tenant SQL connection, grants exact catalog table UIDs and no writes. Output query values are typed binds; FQNs pass `TableRef::parse_fqn` and datasets namespace restriction before interpolation. SDK `quoted_values_stay_data_and_tenants_stay_apart` asserts SQL-looking values, separate tenant results, foreign Run get/history refusal and Bifrost isolation; task reports execution PASS. | PASS |
| REQ-006; scenarios 5/6 | Client `register_output` rejects protected Experiment/sequence columns, ordinary `TableConfig::from_arrow` rejects reserved `run_id` and unsupported Arrow types, identity Blooms are retained with supplied layouts. Existing catalog owns schema/layout identity. `table_outputs_append_to_one_destination_per_experiment_output` and `incompatible_table_outputs_are_refused_without_forks` assert actual resolved identities, tenant separation, explicit error codes, no forks, concurrent idempotent registration; task reports PASS. | PASS for shared-client path; HTTP binding identity gap below |
| REQ-006/009; scenarios 5/8 | Output metadata stores caller strings without resolving their pairing. Completion discards the retained UID and counts the named table using its independently resolved grant. Existing positive tests use correct UID/name pairs; forged claim in server completion journey changes only row count, retaining valid UID/name. | FAIL: DOMAIN-1 |
| REQ-009 recorded-read ownership | `get`/`read`/`metric_history` use Bifrost, with only tenant SYSTEM resolution/catalog authority SQL reads, not coordination fallback. `completion_is_established_from_bifrost_alone` deletes the coordination row and asserts readback survives. Task reports PASS. | PASS within domain scope |

Execution evidence is the candidate's per-scenario command/result records, checked against actual assertions and dependency boundaries. I did not rerun runtime suites or claim new runtime proof. Source inspection establishes the concrete identity flow below. No benchmark target is added by this review.

## Proposed blocking finding

### DOMAIN-1 — INCORRECT: output bindings and completion do not preserve the resolved table UID

**Authority:** REQ-006 requires the ordinary resolved Bifrost table reference and reuse of existing catalog registration; REQ-009 requires one logical output and *resolved table identity*, with complete recording established for every listed output. TASK-003A agreed flow 4–5 repeats those promises. Architecture's Experiment/native-output contract retains resolved identity, and the root client/server rule makes wire contracts/server validation authoritative for direct HTTP clients too.

**Location:** `crates/wyrd/wyrd-server/src/components/experiments/service.rs:1007–1023` (`Tracking::recorded`), reached by `Tracking::record:828`; `crates/wyrd-spec/src/experiment.rs:780–790` (`TableOutputRows::validate`); `crates/wyrd/wyrd-server/src/components/experiments/history.rs:482–492` and `1032–1053`.

**Starting condition/trigger:** A tenant has a registered native output dataset T (including the required identity/sequence schema), created through ordinary `log_table`. A plain HTTP tracking client starts another Run R and reports an output using T's correct `table_name`, an unrelated well-formed UID (or simply a nonempty invalid UID), and `rows: 0`; it then ends R. This uses the supported records wire surface, not a second writer, administrative warehouse mutation, a hidden endpoint or a cross-tenant query. A mixed-up UID/name pair is invalid input at an existing trust boundary.

**Expected:** A binding represents a table resolved in the authenticated tenant, and its UID/name pair must agree. Invalid identity must not be persisted as a valid output or later certified complete. At a minimum, completion must never certify the named table as the retained different UID.

**Actual/source proof:** The decoder accepts strings; `TableOutputRows::validate` checks only bounded nonempty strings/name/count. `Tracking::recorded` copies the first UID/name pair into `BoundOutput` and subsequent checks compare only against that first unverified pair. `Run::revision:188–197` retains the supplied UID. `output_checks` parses/restricts `table_name` but does not read `table_uid`; `SystemReadAuthority::resolve` resolves/grants the catalog UID for the *name*, without comparing to the output's retained UID. `output_sql` counts T for exact R/Experiment/sequence. With no rows for R, `settle_outputs` substitutes zero and matches the zero expected total. Thus the terminal Run can read `Complete` while its output advertises an identity which was never resolved and is not the table that established completion.

**Consequence:** Consumers discover an incorrect resolved table reference from an accepted completed Run; a consumer following its UID and a consumer following its name refer to different destinations or one nonexistent destination. This violates explicit output identity/completeness semantics even for typed-empty outputs, without alleging a cross-tenant escape. The existing SYSTEM grant mechanism itself remains tenant-bound and correctly scopes the table it actually resolves.

**Smallest testable correction:** At the server's existing output-binding admission owner, resolve/validate the reported table reference through the existing tenant catalog and refuse a UID/name mismatch before accepting coordination state. Preserve the bound exact identity when granting/counting its output at read time, so an unresolved or mismatched retained identity cannot establish completion. Reuse catalog authority; no new registry, publication ledger, endpoint or client-only check. Add a focused real HTTP/server journey variant sending a mismatched output UID/name pair and asserting refusal/no new binding, plus a completeness assertion that a retained mismatch cannot become Complete. Preserve valid typed-empty outputs, same-table appends and existing tenant-isolated reads.

The finding is source-proven; its exact malformed-pair journey has not been executed during discovery. It requires fresh source validation before retention.

## Process and limits

No additional domain defect retained. This report makes no claim of exhaustive hostile-input search or broad performance qualification. TDD violations for scenario 7 re-splitting and scenario 8 refill/coordination-row removal remain as disclosed; this domain audit does not repair or erase them. No source, tests, authority, commits or running services were changed.
