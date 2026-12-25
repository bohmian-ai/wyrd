---
id: TASK-012
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [REG-1, WF-1, WF-2, ADM-1, STORE-1, STORE-2, AC-3, AC-4, AC-5]
depends_on: [TASK-004]
---

# Promote and run versioned bindings

Keep the existing declaration, grant and dispatch readers and writers compatible in one cutover. Extend `EffectiveSpecs`, the grant compiler, `VerificationControl::get_binding` and both creation and consumption of dispatch snapshots in the same cutover. Keep the scheduler and group poller. Own the STORE-1 destination configuration, reference and connection-scope persistence needed by registration. 016 uses that same owner for public management.

**[Focused proof](README.md#focused-checks)** — Library checks in `wyrd-spec` for inventory and grant algebra. Focus `server_registry/pg_card_declaration_route`, `server_platform/pg_principal_roles`, `server_verification/pg_verification_runtime` and `pg_verification_groups` on changed behavior. Reuse the existing two-schedule and restart fixtures. For the worker, extend only the retry and refusal cases in [server_verification/pg_operator_delivery](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L843). Exercise promotion through migration and serving boot before scheduler startup with the shipped binary. Check the served OpenAPI document and affected generated consumers.

## Acceptance

1. **STORE-2, ADM-1** — At promotion, accept clean and compatible state. Refuse each unsupported kind, activation, reference or grant before takeover. Compare jobs, grants and selected versions before and after. Retain explicit access and authorized history after definition removal.

2. **REG-1, WF-1** — Register two schedules on one Agent. Reopen by UID and read actual cadence and zone, missing from the current status response. Change one in a new version. Compare digests, sibling and prior version. Reject invalid declarations before writes.

3. **REG-1, ADM-1, WF-2** — Switch the ten kinds, inline activation, scoped operations, generated contracts and existing authoring surfaces together. Reject retired forms. Seed reusable destination configuration through its persistence owner. Register the reference and verify that dispatch freezes the resolved non-secret target, template and provenance. Preserve HTTP actions and fan-out.

4. **WF-2, ADM-1** — After a retryable provider failure, change the stored target and template through the same persistence owner. Match the retry receipt to the original dispatch ID, target and rendered message. In the refusal case revoke authority between attempts. Observe the worker refusing that dispatch with no further provider request. Neither case needs 016’s public editor.

5. **WF-1** — Across tick and restart compare executions by exact binding, version and occurrence. Omission stays manual. Only Repository accepts pull requests. Acknowledged activity extends the group deadline and produces one retained result.

## Candidate evidence (base `576cc7bd400311849399010beb42a27482bddd1a`)

One migration: `20261203100000_versioned_bindings.sql` (STORE-1, "Registry and delivery").

1. **Promotion** — `pg_migration::pg_tests::versioned_binding_upgrade_refuses_retired_state_and_preserves_the_rest` seeds one earlier-release tenant, refuses nine retired forms one at a time (Card, reference, reaction, binding, role, grant scope, dispatch, execution reaction, execution authority) with nothing changed, then upgrades and compares Cards, bindings, roles, grants, keys, executions and dispatches. `platform_admin_e2e::promotion::an_upgrade_refuses_retired_state_before_serving_and_keeps_the_rest` does the same with the built `wyrd-server`: `migrate` names the Card, serving boot exits `WYRD_SQL_503_SCHEMA_NOT_READY`, and after removal the binary migrates, reaches `/readyz` and holds the same state.
2. **Two schedules** — `pg_card_declaration_route::console_schedule_belongs_to_binding`.
3. **Cutover** — `console_retired_declarations`, `reactions_require_destinations_invoke`, `referenced_binding_refusals_leave_no_writes`, `pg_operator_connection_routes::{registration_binds_exact_connection_authority,connection_grants_reach_one_connection}`, `pg_principal_roles::console_permission_catalog`, `pg_openapi_contract`, `pg_operator_connections::destinations_fence_edits_and_isolate_tenants`.
4. **Retry and refusal** — `pg_operator_delivery::{retry_delivers_the_frozen_destination_after_an_edit,revoked_owner_stops_the_retry_before_the_provider}`.
5. **Occurrences** — `pg_verification_runtime::schedulers_create_one_run_per_occurrence_across_ticks_and_restart` (binding, owner version, occurrence), `console_schedule_belongs_to_binding` (omission projects nothing; an Agent refuses `pull_request`), `pg_verification_groups::pending_groups_debounce_and_stop_after_handoff`.

**Read budget** — `pg_verification_routes::binding_read_costs_the_same_however_many_bindings_exist` compares the captured statements of one binding read before and after 50 more bindings. `verifier_executions::pg_tests::binding_status_seeks_its_binding_and_newest_execution` explains it over 5,000 bindings and 100,000 executions: index only, no sort. The newest-execution lookup now orders by identity, which `verifier_runs_by_binding` serves; it previously sorted by creation time.

**Hot paths** — no wait on PostgreSQL, Scribe, object storage or Vault is added or moved. Destination, authority and connection reads run in the background delivery worker and the declaration command.

**Known limit** — a caller holding only single-object `destinations:invoke` or `connections:use` grants costs one lookup per distinct name when it declares a reaction. Workspace-scoped callers cost none.

**Checks** — run on the candidate commit: `mise run` `fmt:check`, `lints`, `codegen:check`, `ui:check`, `check:deps`, `check:tenant-isolation`, `check:examples`, `docs:check`, `ts:typecheck`, `ts:napi:check`, `ts:pack:check`; `cargo nextest` over the `wyrd-sql` library and integration targets and the touched crates' libraries; the `server_registry`, `server_platform`, `server_verification` and `server_transport` journeys above; and `git diff --check`. The Rust, Python and TypeScript SDK journeys and the CLI suite ran on the same product code; corrections after them touched only tests and fixtures, and each corrected test was rerun.
