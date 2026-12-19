# Console task handoff · revision 4

## Before starting a task

Follow the [eleven assignments in order](design/delivery-sequence.md#execution-target-after-approval).
The maintainer approved Tasks 001–003 on 2026-12-18 for sequential
implementation against spec revision 4. Their status remains `ready` until
each task starts. Tasks 004–011 remain proposed. Use the
[repository workflow](../../spec-driven-development.md#implementation-and-verification).

1. Check the task against the spec, design and actual predecessor output.
   Start 001 with the existing server and clients. A requested readiness
   review checks decisions, dependencies and assertions only.
2. Reuse or write a focused test at the required boundary. Observe the
   expected failure where practical, implement, rerun and refactor. Repeat
   within the task. Seed independently through real owners. Preserve planned
   outcomes, negative cases and ceilings.
3. Record assertions, commands, results, revision and limitations in the owning
   journey. Run affected checks. Return the whole candidate for independent
   review initiated by the maintainer. Require PASS before the next assignment
   and integrated review after 011.

### Orchestrator handoff for 001–003

The independent readiness review found all three tasks executable in order.
Readiness authorizes no edits by itself. When instructed to execute this
batch, use `$wyrd-implement` on one complete task, then `$wyrd-task-review`
in candidate mode with a fresh independent reviewer. Include `$wyrd-ui` for
UI work. Preserve the existing working tree, including authored tests. Record
the starting revision and local changes so the reviewer can distinguish the
task delta from inherited work. Keep results and verdict references with
the task. No separate test approval or parallel task starts.

| Task | Required input | Output required for independent PASS |
| --- | --- | --- |
| [001](tasks/TASK-001-transport-host.md) | Current server, clients and listeners | Scoped product API, verified route selection, real SDK and TLS journeys, public origin and cancellation |
| [002](tasks/TASK-002-identity-authorization.md) | Passed 001 transport and ingress | Human-only browser sessions, working administrator recovery, permission catalog and explicit enforcement |
| [003](tasks/TASK-003-spa-shell.md) | Passed 002 session and access operations | Rust-served SPA, approved shell, session isolation and real Account journeys |

For `FIX_REQUIRED`, implement the review's bounded correction and recheck
closure before advancing. On `BLOCKED` or `SPEC_REVISION_REQUIRED`, return
the exact unresolved dependency or decision. Stop after 003 passes and
report each candidate, verdict, evidence and remaining limitations. Leave
004 and integrated change review for their assigned stages.

### Focused checks for the first three tasks

These commands isolate the reconciled cases. Run each after its prerequisites
and alongside the other journeys in its task. The combined historical filters
below cross task boundaries and are not per-task gates.

```bash
# 001 — directory, grants and warm routing. Use 001's identity-provider command for human renewal.
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --no-fail-fast -E "test(/pg_principal_roles::console_(directory_controls|transport_controls|bearer_discovery|known_workspace|changed_workspace|machine_grant|rejects_undiscoverable_bearer)$/)"'

# 002 — independent grants, human sessions and current vocabulary. Delivery replacement runs in 005.
mise exec -- cargo nextest run --locked -p wyrd-spec --lib --no-fail-fast -E 'test(=auth::access::tests::console_independent_reads) | test(=auth::access::tests::compile_applies_operations_at_the_binding_scope)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --no-fail-fast -E "test(=pg_principal_roles::console_permission_catalog) | test(=pg_browser_sessions::console_service_key_is_headless_only) | test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) | test(=pg_browser_sessions::local_signup_login_and_password_lifecycle) | test(=pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle)"'

# 003 — after embedding the SPA, exercise Account without starting the Node host.
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && WYRD_UI_BOARD_FILTER="^Workspace shell keeps" cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(=pg_router_smoke::console_deep_link) | test(=identity_ui_e2e::board_ui_journey)"'
```

Keep the populated `Rust deep link` Verify case in the board file for 004.
The Rust fixture seeds existing records through public APIs. No Verify or
Home page is needed to complete the Account journey.

**Starting observations before implementation.** Both measurement controls
passed. At 1 and 50 workspace entries, after client warmup, inventory used
one HTTP request, one grouped count and one recent page, with no directory
lookup or Bifrost submission. Adding a captured directory read or removing
the inventory work failed the comparison. This measures the existing route.
The client still attempted unscoped inventory and typed human and machine
grants lacked `tenant`. Recheck the budget on the scoped route after
discovery succeeds.

The 002 selectors ran seven cases. Binding scope, Origin and bearer
precedence, and password lifecycle passed. Card read still implied execution
read, both personal and Service keys obtained browser access, and the
catalog case stopped at 001's missing scoped access route (404).
The focused Chromium
case reached the Rust Account URL (401) without starting the Node host.
After each predecessor passes, require the next case to reach its own
assertions. These observations do not establish candidate acceptance.

### Existing tests

Keep distinct coverage even where the old product fails. Use the command key
selectively. Earlier verdicts record historical observations. Close applicable
gaps during implementation without separate test submissions.

- **001** retains client precedence, SDK round trips, routes, grants, cache,
  origin, directory and Oracle measurements and deployment controls. Rust
  endpoint cases share one test. Gateway health checks prove upstream TLS
  only. The removed SDK loop shared proxy connections across HTTPS cases.
- **002–004** retain session, grant, asset and browser assertions. Port them
  to the SPA with each page. Test Account entry in 003 and populated Verify
  entry in 004.
- **005–008** retain wire and registration, exact Run, review, delivery,
  platform isolation and Gateway pressure tests. Preserve the measured
  Overview owner counts for 009.
- **009–011** retain storage, replay, outage, capacity and pricing checks
  and existing onboarding and deployment journeys. Use the independent
  [pricing amounts](design/new_style/usage/pricing-cases.csv) for billing.
  Arithmetic and fixture checks alone cannot establish integrated billing.

## Historical baseline and evidence

The following evidence predates revision 4. It records measured behavior and reusable selectors. Recheck paths and inputs against the actual predecessor. The original review IDs below are immutable finding identifiers. Route the outstanding evidence as follows.

| Prior findings | Current owners |
| --- | --- |
| 001-1 | 001 transport and 011 image and distribution checks |
| 001-2 | 002 human authentication, 003 host and Account, 004 populated identity changes |
| 001-3 | 001 Oracle submission observation, 003 browser recorder, 004 cancellation, each affected server owner for its statements and waits |
| 002-1 | 004 typed reads and investigation |
| 003-1, 004-1 | 005 coordinated declaration change, 006 selected version and binding |
| 003-2 | 006 Run comparison |
| 004-2, 004-3 | 005 dispatch, 007 history and GitHub review, 002 existing enforcement |
| 005-1 | 002 compiler and catalog, 004 retained reads, 005 resource scopes, 008 assignment UI |
| 005-2, 005-3 | 008 administration, platform and Gateway |
| 005-4 | 008 owner counts and 009 composed Overview |
| 006-1, 006-2, 006-3 | 009 meter and policy, 010 hosted transitions and simulation |

`WORKING_TREE` at HEAD `72a548213f7b9a7476c654f0959038dda77a04fe`. Starting Git tree `3c749f7b067f3d2a576795e57ee9b1ee26706a7b` includes the uncommitted approved spec, designs, guidance and removals. The requested palette, generator, projection tests, font wiring and skill clarification are a separate baseline change. Review them with `git diff 3c749f7b 95fb880c`. The original baseline checks preceded that change. The production build, theme checks and focused Chromium rerun followed it.

Compare the palette baseline `95fb880c4708288bbd06eef5e348078160d38adb` with test-only tree `d341f096f50d0226cab0fccf7a1e90c5a6720804` using `git diff --binary`. SHA-256 `fe195e62461c4ebab430a03c3ea74a7b5e43b3d2dbf43115196bfa597afa8ee9` covers 20 files. To inspect only the correction after [review 01](review/acceptance-01/verdict.md), compare its frozen test tree `543bef88502f1c7afe0d044cb2a5d12280f5aabd` with the same candidate. SHA-256 `ff6a7fbf17c94e4bcf015f664906bb95bee448db014ec58bf95f7dbdddd62465` covers 18 files. These local trees use an isolated index. The tasks, this handoff and the immutable review sit outside the test diff.

**Acceptance is incomplete.** The checks below exercise existing entry points. Only entries with named executable proof have that baseline. Every uncovered case stays open in its task.

### Command key

Run from the repository root. Server paths in tasks are relative to `crates/wyrd/wyrd-server/src`, integration modules to `crates/wyrd/wyrd-server/tests/integration`, UI paths to `crates/wyrd/wyrd-server/wyrd-ui` and sibling crate names to their family directory. Each command below selects the test sites in the tasks. C3, C4 and C5 share one nextest selection. E includes the shared inline declaration. R separates supported and retired declarations from that positive case.

```sh
# C1
mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=config::tests::file_values_beat_environment_values) | test(=config::tests::missing_file_values_fall_back_to_environment) | test(=config::tests::grpc_endpoint_derives_from_server_url_unless_overridden) | test(=config::tests::wyrd_grpc_url_overrides_default_endpoint)'
# C3, C4, C5
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=foundation_contracts_tests::console_card_inventory) | test(=auth::access::tests::console_independent_reads) | test(=auth::access::tests::compile_applies_operations_at_the_binding_scope) | test(=card::verifier::tests::console_binding_activation)'
# C6
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::usage::service::tests::console_storage_minute) | test(=components::usage::service::tests::console_ingress_prices)'
# E and S, in one isolated repository PostgreSQL lifecycle
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
mise run db:migrate:all:inner || exit 1
cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_verification_routes::local_publication_downloads_redeem_under_verifier_read) |
  test(=pg_router_smoke::console_deep_link) |
  test(=pg_principal_roles::console_permission_catalog) |
  test(=pg_principal_roles::console_overview_owner_costs) |
  test(=pg_card_declaration_route::console_schedule_belongs_to_binding) |
  test(=pg_openapi_contract::the_served_document_describes_the_composed_surface) |
  test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) |
  test(=pg_verification_routes::details_preserve_retained_execution_evidence) |
  test(=pg_analytics::dashboard_panels_run_independently_as_the_viewer) |
  test(=pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count) |
  test(=pg_experiment_tracking::recorded_reads_survive_a_missing_coordination_row) |
  test(=pg_experiment_tracking::run_files_list_current_completed_outputs_in_path_order) |
  test(=pg_operator_connection_routes::admin_manages_redacted_encrypted_connections) |
  test(=pg_github_pull_requests::retained_reads_resolve_current_and_history_membership) |
  test(=pg_github_pull_request_extraction::successive_heads_extract_the_full_then_the_incremental_change) |
  test(=platform_admin_e2e::console::platform_console_sessions_end_on_every_replica) |
  test(=platform_admin_e2e::tenant_policy::policy_reads_cost_fixed_statements_however_many_rules)"
edge=$?
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E "test(=usage::console_capacity_is_not_history) |
  test(=usage::a_read_resolves_its_principal_state_and_accounting_start_once)" || exit 1
exit "$edge"'
# B, focused board case through identity_ui_e2e::board_ui_journey
WYRD_UI_BOARD_FILTER='^(Rust deep link|Verify loads the seeded|Verify opens the one|Workspace shell keeps)' mise run test:board:ui
```

For adjacent browser regressions B uses `mise run test:board:ui` with `WYRD_UI_BOARD_FILTER` set to the case under review. I uses `mise run test:identity:ui` with real providers, mail and Chromium via `identity_ui_e2e.rs` and `app/lib/server/{auth/*.integration.test.ts,usage.integration.test.ts}`. For added Rust integration cases use E’s lifecycle with `-E "test(=module::case)"` for the actual module and function. Record concrete selectors in the corresponding task during implementation. Never count an empty selection, compilation error or setup failure as RED.

### Original results at 543bef88

- C6 passed. The existing estimate returns $0.01 for the supplied byte-time and withholds the total on a gap. This proves arithmetic only. S exercises the worker separately.
- The UI type check passed with `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec tsc --noEmit`. Rust formatting and test-diff whitespace checks passed.
- C1 reached `config.rs:387`. Local HTTP passed and HTTPS incorrectly derived 50051 for an explicit 8443.
- C3, C4, C5 ran together. All three reached the intended failing assertions at `lib.rs:101` (15 kinds), `card/verifier/mod.rs:1212` (retired reference accepted) and `auth/access.rs:443` (extra executions grant on a Card family). No change to the current owners.

- E ran 17 tests against migrated PostgreSQL. Eleven passed, including the eight individual Overview counts and retained Experiment reads after coordination cleanup with a stored file. The initial asset refusal stopped the shell check. X now exercises them separately. The access catalog returned 404. Inline scheduling succeeded but standalone Trigger registration also succeeded.
- Three more E failures need explicit resolution. The definition-only reader received HTTP 200 for a report at `pg_verification_routes.rs:2920`. The table-only reader received review generations at `pg_github_pull_requests.rs:3578`. The Run file list matched ordered paths but did not supply the expected recording status at `pg_experiment_tracking.rs:587`. The status assertion now runs after byte hash, cursor, filtering and post-delete checks, all of which passed. Later assertions after either authorization failure remain unproven.
- S ran both tests. The four-statement control passed. At `usage.rs:2045` the worker attributed 360,000,000,000 byte-microseconds to an already closed hour that should have had zero. This is an accounting defect even though the isolated price calculation passed.
- B at `board.integration.test.ts:3435,3480,3503` ran through the built host. Exact WHERE selected one real execution and navigation opened that ID. The proxy detected raw SQL before the parallel POST check. The second run saw eight calls including any other concurrent activity. This is a presence check, not an analytical count. The new test holds product POSTs before forwarding any, preventing fast replies from hiding a sequential dependency. After release it requires three distinct successful paths, 50 rows and no duplicate traffic. Chromium loaded all three faces, 14px body and all eight destinations. The full rail measured 52px at both desktop widths against 56px. Narrow overflow passed.
- Template and palette verification used `mise run codegen:check` and `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build`. All eight theme cases passed, including both modes, the deliberately faded contrast control, mark geometry and separate docs font ownership. Check every assigned route during the actual cutover.

### Original additional focused selections

Use the same server test paths as E, S and B. X follows task order, then uses Scribe for the last seven. Y selects Gateway, identity, Run files and tenant policy, then repeats the two failed accounting cases serially. Run each nextest line separately when checking its exit status. Each selection must discover the stated count. The names below identify the assertion functions in the modules alongside the tasks. Keep the same tests when replacing their superseded setup and internal assertions.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
mise run db:migrate:all:inner || exit 1
# X
cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E "test(=pg_router_smoke::console_resource_miss) |
  test(=pg_router_smoke::console_deep_link) |
  test(=pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable) |
  test(=pg_browser_sessions::local_signup_login_and_password_lifecycle) |
  test(=pg_browser_sessions::scoped_invitations_enroll_exactly_their_assignments) |
  test(=pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle) |
  test(=pg_grpc_ingest_smoke::embedded_ingest_resolves_catalog_and_durably_acknowledges_arrow) |
  test(=pg_analytics::home_points_each_user_at_an_ordinary_dashboard_of_their_own) |
  test(=pg_analytics::a_list_page_reaches_readable_assets_past_unreadable_ones) |
  test(=pg_analytics::an_abandoned_or_overdue_family_run_stops_on_the_server) |
  test(=pg_approvals::a_pending_approval_is_decided_once_and_resumes_the_same_execution) |
  test(=pg_approvals::a_decision_made_while_stopped_finishes_after_a_restart) |
  test(=pg_card_declaration_route::family_versions_list_by_semver_precedence_through_the_public_client) |
  test(=pg_card_declaration_route::card_reads_list_latest_and_delete_are_tenant_safe) |
  test(=pg_card_declaration_route::versionless_targets_bind_exactly_or_refuse_before_writes) |
  test(=pg_experiment_tracking::previews_read_published_files_through_the_artifact_reader) |
  test(=pg_hosted_artifacts::artifact_reads_refuse_before_use) |
  test(=pg_hosted_artifacts::evidence_metadata_is_resolved_once) |
  test(=pg_verification_runtime::schedulers_create_one_run_per_occurrence_across_ticks_and_restart) |
  test(=pg_verification_groups::pending_groups_debounce_and_stop_after_handoff) |
  test(=pg_operator_delivery::failed_verdict_fans_out_to_every_provider_independently) |
  test(=pg_operator_delivery::next_attempt_on_another_replica_uses_the_rotated_credential) |
  test(=pg_operator_delivery::revoked_connection_fails_closed_and_key_outage_retries) |
  test(=pg_operator_delivery::ambiguous_pagerduty_retry_reuses_the_dedup_key) |
  test(=pg_github_delivery::a_code_review_report_becomes_one_check_and_one_comment_review) |
  test(=pg_github_delivery::each_execution_selects_its_report_from_its_accepted_final_outputs) |
  test(=pg_github_delivery::a_delivered_execution_reads_the_same_after_queue_cleanup) |
  test(=pg_principal_roles::console_overview_owner_costs) |
  test(=pg_principal_roles::direct_service_bindings_are_idempotent) |
  test(=pg_principal_roles::exact_card_grants_must_name_a_registered_version_of_their_family) |
  test(=pg_principal_roles::access_changes_reach_another_replica_within_the_bound) |
  test(=pg_principal_roles::directory_projects_names_methods_roles_and_counts) |
  test(=platform_admin_e2e::console::removing_platform_oidc_refuses_a_callback_already_exchanging_its_code) |
  test(=platform_admin_e2e::console::destructive_console_changes_need_fresh_password_proof) |
  test(=platform_admin_e2e::signup::signup_cannot_claim_a_reserved_slug) |
  test(=platform_admin_e2e::signup::completion_consumes_either_proof_and_recovers_its_own_claim) |
  test(=pg_card_declaration_route::measured_capacity_refusal_clears_after_explicit_deletion) |
  test(=pg_card_declaration_route::compensation_records_inventory_deletion)"
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E "test(=usage::accepted_rows_are_counted_once_and_read_by_their_tenant) |
  test(=usage::a_resent_or_taken_over_delivery_counts_once) |
  test(=usage::staged_summaries_survive_restart_and_an_ambiguous_publication_once) |
  test(=usage::late_summaries_update_their_original_hours_and_days) |
  test(=usage::a_read_issues_three_queries_whatever_its_range_sources_or_inventory) |
  test(=usage::storage_reconciler_heals_unrecorded_standalone_creates_and_deletes) |
  test(=usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage)"
# Y
cargo nextest run --locked -p wyrd-server --lib --run-ignored=all -E "test(=components::gateway::pg_invocation_tests::console_capture_pressure_preserves_dispatch_and_spend) |
  test(=components::gateway::pg_invocation_tests::gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call) |
  test(=components::gateway::pg_invocation_tests::gateway_budgets_charge_every_subject_and_target_combination) |
  test(=components::gateway::pg_invocation_tests::report_only_budgets_leave_unpriced_cost_unknown)"
cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E "test(=pg_browser_sessions::console_service_key_is_headless_only) |
  test(=pg_experiment_tracking::run_files_list_current_completed_outputs_in_path_order) |
  test(=platform_admin_e2e::tenant_policy::tenant_and_operator_sources_compose_at_one_revision) |
  test(=platform_admin_e2e::tenant_policy::member_limit_refuses_users_and_pricing_is_operator_scheduled)"
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --test-threads=1 --run-ignored=all -E "test(=usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage) |
  test(=usage::staged_summaries_survive_restart_and_an_ambiguous_publication_once)"'
# Retained board cases
WYRD_UI_BOARD_FILTER='^(metrics isolates|only Account|either sign out|account pages|execution opens|board support|verify searches|verify holds|trace selection|explorers preserve|home streams|home retries|10: an execution|review opens|gateway streams|05: the next request|05: Gateway Overview|07 dashboard|graph keeps|09: Older)' mise run test:board:ui
# Focused Chromium checks using the existing built host
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
mise run db:migrate:all:inner || exit 1
export WYRD_UI_BOARD_FILTER="^(Verify loads the seeded|Verify opens the one|Workspace shell keeps)"
WYRD_UI_INTEGRATION=1 cargo nextest run --locked -p wyrd-server --test integration --test-threads=1 --run-ignored=all --no-capture -E "test(=identity_ui_e2e::board_ui_journey) | test(=pg_experiment_ui_e2e::experiment_ui_journey) | test(=identity_ui_e2e::usage_ui_journey) | test(=identity_ui_e2e::onboarding_ui_journey)"'
```

- X passed 36 of 38 integration cases. Both the deep link and the missing chunk returned 401. The app script and API miss checks require a second run after the host changes. Overview access counts grew from 1 to 50 active people while the eight owner counts remained fixed. Other collections did not grow. The composed page, SQL plans and cancellation still require their own proof.
- X passed five of seven Scribe journeys. The cross-tenant outage assertion at `usage.rs:1794` and WAL retirement at `recovery.rs:127` failed. Both failed again when run serially. Treat these as unresolved recovery checks. Neither establishes an invoice amount.
- Y passed three of four Gateway checks. With all reservable slots held the provider call returned `GatewayCaptureStagingFull`. Its dispatch and $0.0006 settlement assertions remain unreached. Two of four integration checks passed. A working Service key minted a browser cookie and Run file recording status was absent. Both policy journeys passed.
- The earlier BFF build passed 20 selected board cases, 12 onboarding, three usage and four Experiment browser cases. These observations establish pre-cutover user outcomes only. The three new cases were rerun on the palette build. The provider-dependent production SSO group remains separate.

### R · Corrections after review 01

Run C1, C3–5 and B above. The direct Rust page check uses the fixture server origin. The remaining browser checks use the production Node build until the host changes. Type-check with `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec tsc --noEmit`. The focused PostgreSQL selections below combine the filters run in separate migrated lifecycles. The Overview rerun replaced a fixture error by supplying an absolute invitation URI. A missing selector, incomplete run, leaky result or absent sample provides no passing evidence.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
mise run db:migrate:all:inner || exit 1
failed=0
cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) |
  test(=pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable) |
  test(=pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle) |
  test(=pg_browser_sessions::console_service_key_is_headless_only) |
  test(=pg_router_smoke::console_resource_miss) |
  test(=pg_router_smoke::console_deep_link) |
  test(=pg_card_declaration_route::console_schedule_belongs_to_binding) |
  test(=pg_card_declaration_route::console_retired_declarations) |
  test(=pg_experiment_tracking::run_files_list_current_completed_outputs_in_path_order) |
  test(=pg_verification_routes::local_publication_downloads_redeem_under_verifier_read) |
  test(=pg_github_pull_requests::retained_reads_resolve_current_and_history_membership) |
  test(=pg_operator_delivery::next_attempt_on_another_replica_uses_the_rotated_credential) |
  test(=pg_principal_roles::console_permission_catalog) |
  test(=pg_principal_roles::console_overview_owner_costs) |
  test(=pg_principal_roles::exact_card_grants_must_name_a_registered_version_of_their_family) |
  test(=pg_principal_roles::provisioning_a_services_roles_requires_tenant_administration)" || failed=1
cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E "test(=pg_experiment_tracking::console_zero_is_not_missing) |
  test(=pg_principal_roles::console_tenant_directory_cutover)" || failed=1
cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(=pg_card_declaration_route::console_supported_declarations)" || failed=1
cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-fail-fast -E "test(=platform_admin_e2e::tenant_policy::either_source_rejects_new_ingress_whatever_the_other_reports)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E "test(=platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace)" || failed=1
cargo nextest run --locked -p wyrd-server --lib --run-ignored=all -E "test(=components::gateway::pg_invocation_tests::console_ordinary_capture_saturation) |
  test(=components::gateway::pg_invocation_tests::console_capture_pressure_preserves_dispatch_and_spend) |
  test(=components::gateway::pg_invocation_tests::gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call) |
  test(=components::gateway::pg_invocation_tests::gateway_budgets_charge_every_subject_and_target_combination) |
  test(=components::gateway::pg_invocation_tests::report_only_budgets_leave_unpriced_cost_unknown)" || failed=1
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --test-threads=1 --run-ignored=all -E "test(=usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage) |
  test(=usage::staged_summaries_survive_restart_and_an_ambiguous_publication_once) |
  test(=usage::console_ambiguous_publication) |
  test(=usage::console_storage_lifetime) |
  test(=usage::console_capacity_is_not_history) |
  test(=usage::storage_reconciler_replaces_disappeared_origins_and_only_finalizes_completed_hours)" || failed=1
exit "$failed"'
```

Across the focused reruns, 22 of 44 distinct cases passed and 22 failed. Count each final result once, including the standalone Overview rerun and four individual Chromium cases. The client ran five, the spec ran three, the server integration binary ran twenty, the Gateway library ran five, the server telemetry journey ran one and Scribe ran six. C4 and C6 retain their original evidence. Rust formatting, test-diff whitespace and UI type checking passed.

The catalog and typed page responses have no working producer yet. The provisional JSON checks for catalog fields, page items and facet fields and the row link selector have not run against those responses. Bind them to the actual typed contracts and rendered navigation when those predecessors exist. Preserve independent expected values. A particular response wrapper, label or HTML element is not a product requirement.

The following observations supersede the earlier results for these selectors only. Paths and assertion sites are in the task journeys and command key. The last column identifies work that still needs executable evidence. No row grants a deferral or releases implementation.

| Finding | Observed at the corrected tests | Still unproved |
|---|---|---|
| 001-1 | C1 checks override precedence and both hosted URL spellings. Both human and Service directory requests returned 404 on their own tenant mount and 200 on the old path. | Cold slug coalescing, token and origin change, TLS, SDK, MCP, image and removal journeys. |
| 001-2 | Both human cookie journeys passed. Both excluded key classes still issued cookies. Rust navigation, the missing script and API miss returned 401 without HTML. Chromium reached both themes and narrow keyboard navigation. The rail measured 52px against 56px at both desktop widths. | Successful Rust boot, chunk recovery, proof-bound recovery, cross-tab teardown, Back and same-viewer reentry on the new host. |
| 001-3 | The browser hold, handler captures and Oracle profiles remain separate observations. The Scribe selector named `a_read_issues_three_queries_whatever_its_range_sources_or_inventory` checks **two** profiles at usage.rs:987, no warm metadata reads and at most two cuts. | Joined request, statement, wave and cancellation evidence with omitted, extra and serial controls. Repeat the assigned visual and plan checks. |
| 002-1 | The exact WHERE journey passed. The independently seeded first-page case found six raw queries. The guard recognizes both mounts. The response and ordered DOM checks after this failure did not run. | Typed page, summary, facets, delayed or failed support, predicates, cursor, Live, Share, mutation readback, Trace and Home joins. |
| 003-1 | All ten declarations reopened by exact UID. Schema and inventory both expose 15 kinds. Trigger, Operator, Audit and Policy returned 201. Source and External were refused with no declaration writes. | Authoring surfaces, promotion with existing jobs and grants, historical access, two-version browser navigation and chart selection. |
| 003-2 | The Run test passed after waiting for the current output paths and replacement UID separately from Finished. The zero point and missing series returned distinct histories. | Provisional UI, linked artifact denial, comparison batching, table/file replacement and stale preview refusal. |
| 004-1 | Two inline bindings preserved distinct digests, Verifiers, schedules and zones. | Scheduler occurrences through restart and a one-binding edit, omission and rejection controls. |
| 004-2 | A successful sibling sent once. Slack retried with the same dispatch ID, channel and text and the rotated token on another replica. | Mutable destination edit, permission combinations, synthetic-send ambiguity and scoped history. |
| 004-3 | Three generations on one head and six members were checked. Both sibling-family and table-only readers saw three generations. | Pinned browser selection, report, feedback, incomplete and zero findings. |
| 005-1 | C5 exposes inherited access. The catalog returned 404. Definition-only access returned 200 for both plan and content on both publications. Both allowed readers fetched the correct bytes. | Typed catalog parity with compiler eligibility and scopes, built-ins, ceilings, revocation and promotion. |
| 005-2 | Scoped, refused and bare principal creation passed. Raw platform trace search and detail contained the operational trace and excluded the supplied tenant sentinels. | Competing enrollment proofs, rollback and customer Gateway payload isolation through browser and headless boundaries. |
| 005-3 | Four of five Gateway checks passed. Ordinary saturation lost exactly one successful call and one refusal, preserved spend and recovered. Reserved saturation still refused before dispatch. | Reserved-pressure success, payload transitions and integrated panel and pricing cases. |
| 005-4 | The eight handlers used 15 metadata reads at each size. The fixture grew people, invitations and deployments together. Both Gateway views returned the expected names. | Other variable collections, out-of-span work, runtime depth, composed 10/19/2 counts, refusal and cold start. |
| 006-1 | Confirmed 100 bytes were charged 360,000,000,000 byte-microseconds before creation. The positive lifetime returned zero. The disappearance test reached its historical check after capacity and partial-hour checks. | Coherent corrections, unknown and idle coverage, ambiguous object effects, replay after a correct positive charge and retention boundaries. |
| 006-2 | Lost acknowledgement without restart passed. The separate restart case timed out retiring WAL. The outage case reached both recovered totals and cleared its watermark. The blocked emitter fired, but the unaffected tenant had no acknowledgement and reported zero during the outage. | WAL recovery and independent delivery during outage, acceptance across plan boundaries. |
| 006-3 | The real policy update rejected a stale operator revision and retained the tighter tenant refusal. C6 is arithmetic evidence only. | Stale deletion, exact counters, priced OSS isolation, hosted simulator transitions, recovery, deletion, normal-lane and dev startup. |

### Preserve the browser journeys

Use these existing Chromium assertion sites when converting the harness. Keep the user-visible outcomes and replace checks of the removed SSR internals. Rerun B with the matching filter below and I for the authentication and usage cases. The original assertions provide regression coverage only for behavior they exercise.

| Task | Browser selection and assertion sites | What to retain |
| --- | --- | --- |
| 003, 004 | B `^(metrics isolates\|only Account\|either sign out\|account pages)` at lines 1045, 2951, 3105, 2559. I in `auth/onboarding.integration.test.ts:215–445`, `auth/production-auth.integration.test.ts:407–926` | Tenant change, tab isolation, keys, signup, recovery, invitations, provider ordering and SSO |
| 004 | B `^(execution opens\|board support\|verify searches\|verify holds\|trace selection\|explorers preserve\|home streams\|home retries)` at lines 1187, 1380, 1538, 2761, 2092, 2277, 1747, 1924 | Progressive evidence, independent support, exact WHERE result set, Live, correlated logs, saved work and partial Home |
| 006 | `app/lib/experiment.integration.test.ts:412,558,642,883` through `pg_experiment_ui_e2e.rs:771` | Real SDK seeds, all tabs, file bytes, bounded reads, unauthorized and second-tenant denial |
| 007 | B `^(10: an execution\|review opens)` at lines 638, 1252 | Pinned version, generation, report and fresh history reuse |
| 008 | B `^(gateway streams\|account pages\|05: the next request)` at lines 2439, 2559, 584. I in `auth/onboarding.integration.test.ts:185` | Independent panels, credentials, grant change, platform entry |
| 009, 010 | I in `usage.integration.test.ts:68,117,132` | Exact month, export, refusal and unavailable state |

For 006 run the following with the UI built and Chromium installed as in B.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && WYRD_UI_INTEGRATION=1 cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E "test(=pg_experiment_ui_e2e::experiment_ui_journey)"'
```

## Proof applied to each task entry

Use the [performance and interaction cases](spec.md#evidence) and [counting rules](design/backend-reads.md#counting-rules) with each corresponding operation. Copy measured results and revisions into the owning task entry alongside its baseline. Do not add another checklist.

- 003 owns Chromium timing and request events. Start before route preload. Capture first useful data and final settlement or cancellation, including retries and failures. Hold one real response to prove independent starts. Compare cold, pending rerender, fresh return, stale return and one changed input. Check control traffic appears and an extra request or serial dependency trips the limit.
- Each server owner captures SQLx statements at 1 and 50 populated records using `wyrd_testing::StatementCapture`. 001 owns the shared Oracle submission observation. Reuse it from 002 onward. 004 owns stream-drop and analytical cancellation proof. Separately label authorization, metadata, catalog and analytical work. Require a known statement and submission on the same probes, then test omission and extra work. Compare exact IDs with independent source data. Test denied records before aggregation and pagination. Exercise a large seeded EXPLAIN with the intended access path declared before edits. Check tenant-leading lookup, cursor order without full scan or sort on indexed reads, analytical pruning, bounded top-k and actual files for trace joins. Cancel before dispatch and during collection and check resource release.
- Recheck affected warm direct verification and Oracle with listeners connected and misses separately. Account for each moved or added wait against PERF-2. Delay recording and prove caller success. No benchmark requested. Apply STORE-1 only to named changes, with append-only migrations, PostgreSQL time and tenant-leading forced RLS. Preserve all supported language and headless journeys.
- Use the assigned [visual studies](design/new_style/references.md#selected-designs) on the real route at 1280, 1440 and narrow widths in both modes. Verify keyboard, focus, local scrolling, browser errors, failure states and no unintended page overflow. Record screenshot differences. Old BFF traffic, CSS classes and React Router internals cannot prove SPA behavior.
- Repeat affected prior cases after each related change. Run `mise run ui:check`, `mise run fmt:check`, `mise run lints` and as applicable `mise run check:tenant-isolation`, `mise run check:deps`, `mise run codegen:check`, `mise run py:format:check`, `mise run py:lints`, `mise run py:typecheck`, `mise run ts:format:check`, `mise run ts:lints`, `mise run ts:typecheck`, `mise run docs:check` and `mise run check:examples`. Preserve actual example execution including `mise run test:examples`. Reserve full integrated lanes for change review.
