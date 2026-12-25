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

## Candidate evidence (base `576cc7bd400311849399010beb42a27482bddd1a`, code `eb1e1f5ca86b445925406a8a1fb5791332906115`)

One migration: `20261203100000_versioned_bindings.sql` (STORE-1, "Registry and delivery").

1. **Promotion** — `pg_migration::pg_tests::versioned_binding_upgrade_refuses_retired_state_and_preserves_the_rest` seeds one earlier-release tenant, refuses each retired form one at a time with nothing changed, built-in grants included, then upgrades and compares Cards, bindings, roles, grants, keys, executions and dispatches. `platform_admin_e2e::promotion::an_upgrade_refuses_retired_state_before_serving_and_keeps_the_rest` does the same with the built `wyrd-server`: `migrate` names the Card, serving boot exits `WYRD_SQL_503_SCHEMA_NOT_READY`, and after removal the binary migrates, reaches `/readyz` and holds the same state. The API key the earlier release issued then lists both Card versions and reads the binding, the finished execution and its Operator dispatch.
2. **Two schedules** — `pg_card_declaration_route::console_schedule_belongs_to_binding`.
3. **Cutover** — `console_retired_declarations`, `reactions_require_destinations_invoke`, `referenced_binding_refusals_leave_no_writes`, `pg_operator_connection_routes::{registration_binds_exact_connection_authority,connection_grants_reach_one_connection}`, `pg_principal_roles::console_permission_catalog`, `pg_openapi_contract`, `pg_operator_connections::destinations_fence_edits_and_isolate_tenants`.
4. **Retry and refusal** — `pg_operator_delivery::{retry_delivers_the_frozen_destination_after_an_edit,revoked_owner_stops_the_retry_before_the_provider}`.
5. **Occurrences** — `pg_verification_runtime::schedulers_create_one_run_per_occurrence_across_ticks_and_restart` (binding, owner version, Agent, occurrence), `console_schedule_belongs_to_binding` (omission projects nothing; an Agent refuses `pull_request`), `pg_verification_groups::pending_groups_debounce_and_stop_after_handoff` (one retained result).

**Read budget** — `pg_verification_routes::binding_read_costs_the_same_however_many_bindings_exist` pins one binding read at three statements, its activity gate, its status and the commit, before and after 50 more bindings. `verifier_executions::pg_tests::binding_status_seeks_its_binding_and_newest_execution` explains it over 5,000 bindings and 100,000 executions: index only, no sort, newest execution by `created_at DESC, execution_id DESC` through `verifier_executions_by_binding`. A declaration naming 1 or 50 destinations costs two destination reads, two connection reads and one reference write; one naming 1 or 50 distinct authenticated HTTP connections costs two connection reads and nothing else. Both named reads are explained over 20,300 rows at 1 and 50 names: each seeks its tenant name key, with no sequential scan and no sort.

**Hot paths** — no wait on PostgreSQL, Scribe, object storage or Vault is added or moved. Destination, authority and connection reads run in the background delivery worker and the declaration command.

**Runtime accounts** — only a Service family holds one (`auth_service_accounts.restriction_kind = 'Service'`, unchanged here), and a schedule runs only for an active account. The restart journey therefore declares its two-schedule Agent as a Service component. A standalone Agent's schedules are stored and readable, but nothing activates them.

## Review closure

| Finding | Correction | Proof |
|---|---|---|
| F-01 | The upgrade checks the accepted authority of every execution that is unfinished or has an undelivered dispatch, Operator or inline HTTP, in grants and ceilings, by resource and by scope. API key ceilings are checked in their stored `resource:action` form, which the first candidate never matched. | `versioned_binding_upgrade_refuses_retired_state_and_preserves_the_rest`: authority text round-trips through the server's type, with one refusal per encoding |
| F-02 | Inspection covers only the reference, activation and reaction positions each Card kind's contract owns. | Same test: retired references are refused at each position, and the identical `{"kind":"Audit",...}` in an HTTP body upgrades |
| F-03 | `VerificationControl::get_binding` authorizes the exact owner Card from the stored row and gates `last_execution_id` on `executions:read` for the Card that execution judged. | `pg_verification_routes::binding_status_follows_owner_and_execution_scopes`: seven callers over HTTP and MCP |
| F-04 | Newest execution is by admission time, then identity, served by `verifier_executions_by_binding`. That index replaces `verifier_runs_by_binding`; its explicit STORE-1 approval is pending. | `pg_verifier_executions` inverted-order and tie cases, and the EXPLAIN test above |
| F-05 | `card_destination_references` holds every destination an accepted declaration names, keyed by owner Card. Manual bindings are referenced and not projected. `BindingProjector::freeze` iterates `Spec::binding_sites`; `site_subjects` is gone. | `pg_card_declaration_route::every_accepted_binding_holds_its_destination` |
| F-06 | `ReactionResources` loads all named resources in one batch, carries the authorized identities, and fences them before the write. | `reactions_cost_the_same_however_many_are_declared` (singly granted destinations, then singly granted distinct HTTP connections), `destinations::pg_tests::named_destinations_seek_the_tenant_name_key`, `operator_connections::pg_tests::connection_pages_read_the_tenant_connections_in_key_order`, `a_reaction_object_changed_while_declaring_is_refused` |
| F-07 | Seven assertion gaps closed in the existing fixtures: Card digest on an activation-only change; frozen revision, channel and message source across retry; the whole provider ledger with only `destinations:invoke` removed; a declared two-schedule Agent through restart; one retained group result; built-in grants, authority and an earlier-release key at promotion; an absolute read count. | The tests named above |

**Checks** — on `517ea37abfa2631c509462137ad4aa97098eef3a`: `mise run` `fmt:check`, `lints`, `codegen:check`, `ui:check`, `check:deps`, `check:tenant-isolation`, `check:examples`, `docs:check`, `ts:typecheck`, `ts:napi:check`, `ts:pack:check`; `cargo nextest` over the `wyrd-sql` library and integration targets and the touched crates' libraries; the `server_registry`, `server_platform`, `server_verification` and `server_transport` journeys; the Rust, Python and TypeScript SDK journeys and the CLI suite; and `git diff --check`.

**Second review, F-06** — `c0ca72e6d10f21d10c0a383895c7b2b1003953ab` changes tests only, so the results above still stand. Run for it: the two query-plan tests, the cost journey (unchanged since `08e45d88b`) and `fmt:check`.
