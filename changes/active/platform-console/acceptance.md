# Console acceptance and evidence

## Before starting a task

001–003 retain their revision 4 instructions and evidence. 003B and 004
retain revision 5. For work after 004, see the [specification status](spec.md#approval-boundary)
and [finalized design](design/remaining-tasks.md). The original task IDs
below identify evidence and coverage. Use the [task plan](tasks/README.md) and [transfer assignments](design/remaining-tasks.md#transfer-the-open-browser-cases)
for the remaining work.

For each authorized task, check the approved contract and landed inputs.
Reuse or write a focused test at the real boundary. Observe the expected
failure where practical, implement, rerun and refactor. Preserve negative
cases and ceilings. Record each covering result, revision and limitation
once. Follow the [repository workflow](../../spec-driven-development.md#implementation-and-verification)
for verification and [remediation](../../spec-driven-development.md#review-and-remediation).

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
the exact unresolved dependency or decision. Report 003’s candidate, verdict and limitations at the end of the original batch.

### Revision 5 cutover

Immediately after independent 003 PASS, [003B](tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md) supersedes 003’s temporary host retention. Use the passed SPA, Account journey and Rust host. Remove React Router, runtime SSR, Node BFF, bundled NGINX, external UI package and interactive MCP App together. Preserve server proof before deletion and run every available browser journey against the embedded application. Require independent 003B PASS before 004. No intermediate release. Earlier source links and browser filters in historical results and incorporated designs identify prior behavior only. Use the active [owner map](tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md#canonical-single-owner-map) and ledger for implementation.

### Focused checks for the first three tasks

These commands isolate the reconciled cases. Run each after its prerequisites
and alongside the other journeys in its task. The combined historical filters
below cross task boundaries and are not per-task gates.

```bash
# 001 — directory, grants and warm routing. Human renewal runs in the identity lifecycle, which must execute
# identity_e2e::{console_grant_and_refresh_workspace,tenant_callback_refusal_journey,tenant_human_login_journey,revoking_a_human_kills_the_session_refresh_authority}.
mise run test:identity:journey
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test server_platform --no-fail-fast -E "test(/pg_principal_roles::console_(directory_controls|transport_controls|bearer_discovery|known_workspace|changed_workspace|machine_grant|rejects_undiscoverable_bearer)$/)"'

# 002 — independent grants, human sessions and current vocabulary. Delivery replacement runs in 005.
mise exec -- cargo nextest run --locked -p wyrd-spec --lib --no-fail-fast -E 'test(=auth::access::tests::console_independent_reads) | test(=auth::access::tests::compile_applies_operations_at_the_binding_scope)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test server_platform --no-fail-fast -E "test(=pg_principal_roles::console_permission_catalog) | test(=pg_browser_sessions::console_service_key_is_headless_only) | test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) | test(=pg_browser_sessions::local_signup_login_and_password_lifecycle) | test(=pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle)"'

# 003 — after embedding the SPA, exercise Account without starting the Node host.
# The Board filter is for focused work only; final evidence runs the whole active suite unfiltered.
mise run dev:journey -- server_transport 'test(=pg_router_smoke::console_deep_link)'
WYRD_UI_BOARD_FILTER='^Workspace shell keeps' mise run test:board:ui
```

003B preserves interactive deep-link login. 004 restores populated Verify entry.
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
- **002–003B** retain authentication, grants, session isolation, assets, shell, Account and installed-host coverage. **004** adds populated investigation, Home and analytical identity transitions in the same harness.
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
| 001-1 | 001 transport, 003B distribution cutover and 011 release verification |
| 001-2 | 002 human authentication, 003 host and Account, 003B browser transfer, 004 populated identity changes |
| 001-3 | 001 Oracle submission observation, 003 browser recorder, 004 cancellation, each affected server owner for its statements and waits |
| 002-1 | 004 typed reads and investigation |
| 003-1, 004-1 | 005A declaration cutover, 005B scheduling, 006 selected version and binding |
| 003-2 | 006 Run comparison |
| 004-2, 004-3 | 005A dispatch snapshot, 005C test sends, 005D recovery and history, 007 history and GitHub review, 002 existing enforcement |
| 005-1 | 002 compiler and catalog, 004 retained reads, 005A grant encodings, 005C resource scopes, 008 assignment UI |
| 005-2, 005-3 | 008 administration, platform and Gateway |
| 005-4 | 008 owner counts and 009 composed Overview |
| 006-1, 006-2, 006-3 | 009 meter and policy, 010 hosted transitions and simulation |

`WORKING_TREE` at HEAD `72a548213f7b9a7476c654f0959038dda77a04fe`. Starting Git tree `3c749f7b067f3d2a576795e57ee9b1ee26706a7b` includes the uncommitted approved spec, designs, guidance and removals. The requested palette, generator, projection tests, font wiring and skill clarification are a separate baseline change. Review them with `git diff 3c749f7b 95fb880c`. The original baseline checks preceded that change. The production build, theme checks and focused Chromium rerun followed it.

Compare the palette baseline `95fb880c4708288bbd06eef5e348078160d38adb` with test-only tree `d341f096f50d0226cab0fccf7a1e90c5a6720804` using `git diff --binary`. SHA-256 `fe195e62461c4ebab430a03c3ea74a7b5e43b3d2dbf43115196bfa597afa8ee9` covers 20 files. To inspect only the correction after [review 01](review/acceptance-01/verdict.md), compare its frozen test tree `543bef88502f1c7afe0d044cb2a5d12280f5aabd` with the same candidate. SHA-256 `ff6a7fbf17c94e4bcf015f664906bb95bee448db014ec58bf95f7dbdddd62465` covers 18 files. These local trees use an isolated index. The tasks, this handoff and the immutable review sit outside the test diff.

**Acceptance is incomplete.** The checks below exercise existing entry points. Only entries with named executable proof have that baseline. Every uncovered case stays open in its task.

### Command key

Run from the repository root. After S09–S21 decomposition, domain server paths live in their owning `crates/wyrd/wyrd-server-{foundation,otlp-codec,outbox,bifrost,auth,http,github,registry,analytics,gateway,verification,platform,mcp}/src` packages, composition-root paths live in `crates/wyrd/wyrd-server/src`, server integration modules live in `crates/wyrd/wyrd-testing/tests/{server_transport,server_platform,server_registry,server_verification}` (run via `mise run dev:journey -- <target> <filter>` or `cargo nextest run --locked -p wyrd-testing --test <target>`), UI paths are relative to `crates/wyrd/wyrd-server/wyrd-ui`, and sibling crate names refer to their family directory. For 005 onward, use the named selectors for the affected behavior with `mise run dev:journey -- <target> 'test(=module::case)'` for server journeys. The historical batches below identify existing proof. A named case covered by a valid run needs no repeat. C3, C4 and C5 share one nextest selection. E includes the shared inline declaration. R separates supported and retired declarations from that positive case.

```sh
# C1
mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=config::tests::file_values_beat_environment_values) | test(=config::tests::missing_file_values_fall_back_to_environment) | test(=config::tests::grpc_endpoint_derives_from_server_url_unless_overridden) | test(=config::tests::wyrd_grpc_url_overrides_default_endpoint)'
# C3, C4, C5
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=foundation_contracts_tests::console_card_inventory) | test(=auth::access::tests::console_independent_reads) | test(=auth::access::tests::compile_applies_operations_at_the_binding_scope) | test(=card::verifier::tests::console_binding_activation)'
# C6
mise exec -- cargo nextest run --locked -p wyrd-server-analytics --lib -E 'test(=usage::service::tests::console_storage_minute) | test(=usage::service::tests::console_ingress_prices)'
# E and S, in one isolated repository PostgreSQL lifecycle
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
mise run db:migrate:all:inner || exit 1
failed=0
cargo nextest run --locked -p wyrd-testing --test server_transport --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_router_smoke::console_deep_link) |
  test(=pg_openapi_contract::the_served_document_describes_the_composed_surface)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_platform --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_principal_roles::console_permission_catalog) |
  test(=pg_principal_roles::console_overview_owner_costs) |
  test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) |
  test(=pg_operator_connection_routes::admin_manages_redacted_encrypted_connections) |
  test(=platform_admin_e2e::console::platform_console_sessions_end_on_every_replica) |
  test(=platform_admin_e2e::tenant_policy::policy_reads_cost_fixed_statements_however_many_rules)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_registry --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_analytics::dashboard_panels_run_independently_as_the_viewer) |
  test(=pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count) |
  test(=pg_card_declaration_route::console_schedule_belongs_to_binding) |
  test(=pg_experiment_tracking::recorded_reads_survive_a_missing_coordination_row) |
  test(=pg_experiment_tracking::run_files_list_current_completed_outputs_in_path_order) |
  test(=pg_github_pull_requests::retained_reads_resolve_current_and_history_membership) |
  test(=pg_github_pull_request_extraction::successive_heads_extract_the_full_then_the_incremental_change)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_verification --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_verification_routes::local_publication_downloads_redeem_under_verifier_read) |
  test(=pg_verification_routes::details_preserve_retained_execution_evidence)" || failed=1
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=usage::console_capacity_is_not_history) |
  test(=usage::a_read_resolves_its_principal_state_and_accounting_start_once)" || failed=1
exit "$failed"'
# B and I, current embedded Chromium journeys
mise run test:board:ui
mise run test:identity:ui
```

B runs `identity_ui_e2e::board_ui_journey` against the bound Rust server. I uses real mail and identity providers with the embedded SPA. Neither starts a Node host. Follow [shared launcher rules](tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md#shared-launcher) for focused names and full active selections. Expand suites with each assigned task. For added Rust integration cases use E’s lifecycle with `-E "test(=module::case)"` for the actual module and function. Record concrete selectors in the corresponding task during implementation. Never count an empty selection, compilation error or setup failure as RED.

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
failed=0
# X
cargo nextest run --locked -p wyrd-testing --test server_transport --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_router_smoke::console_resource_miss) |
  test(=pg_router_smoke::console_deep_link) |
  test(=pg_grpc_ingest_smoke::embedded_ingest_resolves_catalog_and_durably_acknowledges_arrow)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_platform --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable) |
  test(=pg_browser_sessions::local_signup_login_and_password_lifecycle) |
  test(=pg_browser_sessions::scoped_invitations_enroll_exactly_their_assignments) |
  test(=pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle) |
  test(=pg_principal_roles::console_overview_owner_costs) |
  test(=pg_principal_roles::direct_service_bindings_are_idempotent) |
  test(=pg_principal_roles::exact_card_grants_must_name_a_registered_version_of_their_family) |
  test(=pg_principal_roles::access_changes_reach_another_replica_within_the_bound) |
  test(=pg_principal_roles::directory_projects_names_methods_roles_and_counts) |
  test(=platform_admin_e2e::console::removing_platform_oidc_refuses_a_callback_already_exchanging_its_code) |
  test(=platform_admin_e2e::console::destructive_console_changes_need_fresh_password_proof) |
  test(=platform_admin_e2e::signup::signup_cannot_claim_a_reserved_slug) |
  test(=platform_admin_e2e::signup::completion_consumes_either_proof_and_recovers_its_own_claim)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_registry --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_analytics::home_points_each_user_at_an_ordinary_dashboard_of_their_own) |
  test(=pg_analytics::a_list_page_reaches_readable_assets_past_unreadable_ones) |
  test(=pg_analytics::an_abandoned_or_overdue_family_run_stops_on_the_server) |
  test(=pg_card_declaration_route::family_versions_list_by_semver_precedence_through_the_public_client) |
  test(=pg_card_declaration_route::card_reads_list_latest_and_delete_are_tenant_safe) |
  test(=pg_card_declaration_route::versionless_targets_bind_exactly_or_refuse_before_writes) |
  test(=pg_experiment_tracking::previews_read_published_files_through_the_artifact_reader) |
  test(=pg_github_delivery::a_code_review_report_becomes_one_check_and_one_comment_review) |
  test(=pg_github_delivery::each_execution_selects_its_report_from_its_accepted_final_outputs) |
  test(=pg_github_delivery::a_delivered_execution_reads_the_same_after_queue_cleanup) |
  test(=pg_card_declaration_route::measured_capacity_refusal_clears_after_explicit_deletion) |
  test(=pg_card_declaration_route::compensation_records_inventory_deletion)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_verification --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_approvals::a_pending_approval_is_decided_once_and_resumes_the_same_execution) |
  test(=pg_approvals::a_decision_made_while_stopped_finishes_after_a_restart) |
  test(=pg_hosted_artifacts::artifact_reads_refuse_before_use) |
  test(=pg_hosted_artifacts::evidence_metadata_is_resolved_once) |
  test(=pg_verification_runtime::schedulers_create_one_run_per_occurrence_across_ticks_and_restart) |
  test(=pg_verification_groups::pending_groups_debounce_and_stop_after_handoff) |
  test(=pg_operator_delivery::failed_verdict_fans_out_to_every_provider_independently) |
  test(=pg_operator_delivery::next_attempt_on_another_replica_uses_the_rotated_credential) |
  test(=pg_operator_delivery::revoked_connection_fails_closed_and_key_outage_retries) |
  test(=pg_operator_delivery::ambiguous_pagerduty_retry_reuses_the_dedup_key)" || failed=1
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=usage::accepted_rows_are_counted_once_and_read_by_their_tenant) |
  test(=usage::a_resent_or_taken_over_delivery_counts_once) |
  test(=usage::staged_summaries_survive_restart_and_an_ambiguous_publication_once) |
  test(=usage::late_summaries_update_their_original_hours_and_days) |
  test(=usage::a_read_issues_three_queries_whatever_its_range_sources_or_inventory) |
  test(=usage::storage_reconciler_heals_unrecorded_standalone_creates_and_deletes) |
  test(=usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage)" || failed=1
# Y
cargo nextest run --locked -p wyrd-testing --test server_platform --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_browser_sessions::console_service_key_is_headless_only) |
  test(=platform_admin_e2e::tenant_policy::tenant_and_operator_sources_compose_at_one_revision) |
  test(=platform_admin_e2e::tenant_policy::member_limit_refuses_users_and_pricing_is_operator_scheduled)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_registry --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_experiment_tracking::run_files_list_current_completed_outputs_in_path_order)" || failed=1
cargo nextest run --locked -p wyrd-server-gateway --lib --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_invocation_tests::console_capture_pressure_preserves_dispatch_and_spend) |
  test(=pg_invocation_tests::gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call) |
  test(=pg_invocation_tests::gateway_budgets_charge_every_subject_and_target_combination) |
  test(=pg_invocation_tests::report_only_budgets_leave_unpriced_cost_unknown)" || failed=1
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-tests=fail --no-fail-fast --test-threads=1 -E "test(=usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage) |
  test(=usage::staged_summaries_survive_restart_and_an_ambiguous_publication_once)" || failed=1
exit "$failed"'
# Historical browser selections are indexed by original title in the ledger.
```

- X passed 36 of 38 integration cases. Both the deep link and the missing chunk returned 401. The app script and API miss checks require a second run after the host changes. Overview access counts grew from 1 to 50 active people while the eight owner counts remained fixed. Other collections did not grow. The composed page, SQL plans and cancellation still require their own proof.
- X passed five of seven Scribe journeys. The cross-tenant outage assertion at `usage.rs:1794` and WAL retirement at `recovery.rs:127` failed. Both failed again when run serially. Treat these as unresolved recovery checks. Neither establishes an invoice amount.
- Y passed three of four Gateway checks. With all reservable slots held the provider call returned `GatewayCaptureStagingFull`. Its dispatch and $0.0006 settlement assertions remain unreached. Two of four integration checks passed. A working Service key minted a browser cookie and Run file recording status was absent. Both policy journeys passed.
- The earlier BFF build passed 20 selected board cases, 12 onboarding, three usage and four Experiment browser cases. These observations establish pre-cutover user outcomes only. The three new cases were rerun on the palette build. The provider-dependent production SSO group remains separate.

### R · Corrections after review 01

Run C1, C3–5 and B above. The direct Rust page check uses the fixture server origin. The earlier runs used the production Node build. Current browser checks use B and I only where their suites are active. Type-check with `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec tsc --noEmit`. The focused PostgreSQL selections below combine the filters run in separate migrated lifecycles. The Overview rerun replaced a fixture error by supplying an absolute invitation URI. A missing selector, incomplete run, leaky result or absent sample provides no passing evidence.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
mise run db:migrate:all:inner || exit 1
failed=0
cargo nextest run --locked -p wyrd-testing --test server_transport --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_router_smoke::console_resource_miss) |
  test(=pg_router_smoke::console_deep_link)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_platform --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) |
  test(=pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable) |
  test(=pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle) |
  test(=pg_browser_sessions::console_service_key_is_headless_only) |
  test(=pg_principal_roles::console_permission_catalog) |
  test(=pg_principal_roles::console_overview_owner_costs) |
  test(=pg_principal_roles::exact_card_grants_must_name_a_registered_version_of_their_family) |
  test(=pg_principal_roles::provisioning_a_services_roles_requires_tenant_administration) |
  test(=pg_principal_roles::console_tenant_directory_cutover) |
  test(=platform_admin_e2e::tenant_policy::either_source_rejects_new_ingress_whatever_the_other_reports)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_registry --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_card_declaration_route::console_schedule_belongs_to_binding) |
  test(=pg_card_declaration_route::console_retired_declarations) |
  test(=pg_experiment_tracking::run_files_list_current_completed_outputs_in_path_order) |
  test(=pg_github_pull_requests::retained_reads_resolve_current_and_history_membership) |
  test(=pg_experiment_tracking::console_zero_is_not_missing) |
  test(=pg_card_declaration_route::console_supported_declarations)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server_verification --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_verification_routes::local_publication_downloads_redeem_under_verifier_read) |
  test(=pg_operator_delivery::next_attempt_on_another_replica_uses_the_rotated_credential)" || failed=1
cargo nextest run --locked -p wyrd-server-gateway --lib --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=pg_invocation_tests::console_ordinary_capture_saturation) |
  test(=pg_invocation_tests::console_capture_pressure_preserves_dispatch_and_spend) |
  test(=pg_invocation_tests::gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call) |
  test(=pg_invocation_tests::gateway_budgets_charge_every_subject_and_target_combination) |
  test(=pg_invocation_tests::report_only_budgets_leave_unpriced_cost_unknown)" || failed=1
cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all --no-tests=fail --no-fail-fast -E "test(=platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace)" || failed=1
cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-tests=fail --no-fail-fast --test-threads=1 -E "test(=usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage) |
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

## Browser assertion transfer

Baseline `97039274a1c3faab4f1fed40702ef2500df977fd`, relative to `crates/wyrd/wyrd-server/wyrd-ui/`. Each heading and exact title locates a historical case. Lines are supplementary. Reconcile any 003 changes before deletion. Each row lists the **first** task responsible for its observations. Split mixed cases by outcome. Preserve all supported assertions inside each named case, including negative controls. Retire only superseded mechanics such as SSR action responses, proxy SQL strings and interactive executor parity. Apply RT-4 identity clearing and human-only access even where an old case assumed otherwise.

The server column identifies focused anchors to retain or extend. It does not claim the selector already proves every listed observation. Before deleting the source, 003B must run each applicable server assertion, add missing cases at the indicated owner and record exact selectors, observed results and revision per row. UI means browser-only. Pure and MCP identify explicit non-browser dispositions. All other rows remain **open** until the assigned task replaces Open with the actual SPA file, case, command, revision and passing observations. A shared replacement may cover multiple rows only with independently identifiable assertions. 011 reruns all on one candidate. Skips, early returns, missing fixtures, server-only proof or an unassigned assertion block closure.

Use B for Board, Account and Spike interactions, I for provider-dependent Account, onboarding, production auth, telemetry and Usage. Split merged-host outcomes across those suites and the corresponding feature journeys. Move files under `tests/` as assigned by [003B](tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md#typescript-integration-tests). The source now has ten Account cases, including real 55-key paging. Preserve that control alongside Board’s 51 active keys.

### Server evidence key

Use B and I for browser fixtures and the [003B direct transfers](tasks/TASK-003B-single-owner-contracts-and-spa-cutover.md#embedded-host-and-rust-contracts) for Usage and Experiment until their browser phases return; run both as in [Experiment browser selection](#experiment-browser-selection). After S09–S21, run server integration cases through E’s migrated PostgreSQL lifecycle with `mise exec -- cargo nextest run --locked -p wyrd-testing --test <target> --run-ignored=all -E 'test(=module::case)'` (or `mise run dev:journey -- <target> 'test(=module::case)'`) selecting the owning target (`server_transport`, `server_platform`, `server_registry`, or `server_verification`). GW uses `-p wyrd-server-gateway --lib` (`pg_administration_tests::*` / `pg_invocation_tests::*`). Telemetry and Usage use the `wyrd-testing --test server` and `wyrd-testing --test scribe` journey selections above. Record added selectors when implemented.

**003B server-proof sweep (`2c090fced6a6d25ff7a3da063a720df83ddef85a+003B`, extended in `003B-R1`/`003B-R2` over `ec66c47eff79ddb7cee9c2bc8954754a41145a95`):** All keys below were executed on the 003B candidate prior to deleting the retired application (`26/26` migrated `wyrd-server::integration` cases + `usage_ui_journey` + `experiment_ui_journey` + `GW` + `Telemetry` + `Usage` Scribe + `MCP` + `Pure` all **PASS**). `003B-R1`/`003B-R2` closed displaced server proof gaps (`FIND-003B-12`–`14`) with exact `CardFilePreview` & download refusals, shared-cookie foreign/same-origin cancel, 4-tuple keyset PR membership continuation, exact Experiment native-table values & bidirectional refusal matrix, SDK terminal + exact RBAC refusal parity, and SDK/MCP cancellation (`pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals`, `pg_durable_verifier_work::terminal_selection_and_inspection_use_run_state`, `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership`, `components::gateway::pg_invocation_tests::gateway_invocation_authorizes_each_model_and_accounts_attempts`, `wyrd-testing::server platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read`, `pg_experiment_ui_e2e::experiment_ui_journey`, `wyrd-testing::oracle mcp::pg_tests::sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal`, `wyrd-testing::oracle mcp::pg_tests::agent_runs_three_table_analytical_query_through_mcp`, and `wyrd-testing::oracle prepared_scalar::prepared_scalar_in_flight_cancellation_retains_charge_and_settles` — all **PASS**).

| Key | Existing selector or required proof owner |
| --- | --- |
| S | `pg_browser_sessions::browser_session_authority_is_tenant_bound_and_revocable` and `pg_browser_sessions::browser_session_cookie_selection_on_shared_catalog_and_two_workspaces` |
| Origin | `pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence` plus `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals` (foreign-origin cancel `403 WYRD_AUTH_403_ORIGIN_REFUSED` before session resolution leaving execution `pending`; same-origin cancel transitioning to `cancelled`) |
| A | `pg_browser_sessions::console_account_read_budget_and_zero_bifrost` |
| K | `pg_browser_sessions::user_keys_preserve_owner_scope_and_credential_lifecycle` |
| P | `pg_browser_sessions::local_signup_login_and_password_lifecycle` |
| Inv | `pg_browser_sessions::scoped_invitations_enroll_exactly_their_assignments` and device approval in `identity_ui_e2e::onboarding_ui_journey` |
| Mail | `platform_admin_e2e::signup::email_signup_proves_a_mailbox_in_the_browser_that_asked`, `platform_admin_e2e::signup::signup_cannot_claim_a_reserved_slug` and `identity_ui_e2e::onboarding_ui_journey` |
| SSO | `identity_ui_e2e::production_ui_journey` (real Chromium multi-replica SSO crossing & Keycloak↔Dex switching through test-only transport forwarder), plus `identity_e2e::tenant_provider_switch_journey` and `identity_e2e::tenant_connection_session_cutoff_journey` |
| G | `pg_principal_roles::access_changes_reach_another_replica_within_the_bound` and `pg_principal_roles::principal_choices_page_and_resolve_referenced_ids` |
| GW | `wyrd-server-gateway --lib` `pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements`, `pg_invocation_tests::gateway_invocation_authorizes_each_model_and_accounts_attempts`, and 51-model `bifrost.gateway.calls` paging in `wyrd-testing --test server_platform` `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals` |
| V | `pg_verification_routes::details_preserve_retained_execution_evidence`, `pg_durable_verifier_work::terminal_selection_and_inspection_use_run_state` (`invocations?limit=1` cursor pagination + `limit=200`), and seeded execution inputs/cancel in `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals` |
| O / Query | `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals` (OTLP Logs, Metrics, multi-span Traces via `encode(trace_id, 'hex') = $1`, and cards-only `403 WYRD_PERMISSION_403_DENIED_RBAC` refusal). Measure new typed plans in 004. |
| D | `pg_analytics::dashboard_panels_run_independently_as_the_viewer` and `pg_analytics::saved_assets_persist_as_pinned_immutable_revisions` |
| H | `pg_analytics::home_points_each_user_at_an_ordinary_dashboard_of_their_own` |
| PR | `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership` (including pinned-generation keyset cursor continuation and terminal page) |
| Approval | `pg_approvals::a_pending_approval_is_decided_once_and_resumes_the_same_execution` |
| Run | `pg_experiment_tracking::recorded_reads_survive_a_missing_coordination_row` and SDK-seeded `pg_experiment_ui_e2e::experiment_ui_journey` (50+N Run/file disjoint paging, text preview, binary download + `nosniff`, populated/empty native Bifrost tables, same-tenant denied viewer `403`, and bidirectional cross-tenant refusals) |
| File | `pg_experiment_tracking::previews_read_published_files_through_the_artifact_reader`, `pg_verification_routes::local_publication_downloads_redeem_under_verifier_read`, and Card text preview / binary preview refusal / attachment download (`nosniff` + `Content-Disposition: attachment`) / foreign UID `404` / ungranted `403` / wrong-workspace cookie `401` in `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals` |
| Plat | `platform_admin_e2e::console::platform_console_sessions_end_on_every_replica` |
| Telemetry | `platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace` and `platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read` |
| Usage | `usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage` and direct report cases in `identity_ui_e2e::usage_ui_journey` |
| Pure | `spa/lib/plan-bounds.test.ts` (logical and physical bound detector + negative controls), `spa/lib/experiment.test.ts`, and `spa/lib/verifier-layout.test.ts` |
| MCP | `wyrd-testing::oracle mcp::pg_tests::sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal`, `wyrd-testing::oracle mcp::pg_tests::agent_runs_three_table_analytical_query_through_mcp`, and `wyrd-cli::cli pg_tests::init_selected_mcp_host_reads` |

### `app/lib/board.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 216 · `17: with equal bounds and selections, a same-document workspace change shows only the destination, holding its support and dropping the older replies` | V+O | 004 | Equal bounds and facets across tenants on Verify and Logs. Show B rows before B support, clear A labels and counts immediately and discard late A facets. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Metrics lifecycle Account workspace replacement`, `Verify population authorization and restoration`, `Verify budgets independent support and probe sensitivity`) via `mise run test:board:ui` |
| 282 · `07: drag and reset show only the resulting window, whatever order support replies in` | O+V | 004 | Brush Logs then reset. Remove stale totals while pending and keep reset rows and facets through reversed replies. Repeat with an empty Verify interval. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Verify budgets independent support and probe sensitivity`, `Investigation Live hold and brush`, `Logs selected detail and history`) via `mise run test:board:ui` |
| 355 · `07 traces: Spans / min, totals, timeline and facets follow the brushed and reset window, whatever order support replies in` | O | 004 | Recalculate Spans/min, distinct trace totals, timeline, status and first 50 rows for brushed and reset windows. Hide stale overview and reject late support. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Overview filtered analytical quantities`, `Overview independent service and failure sections`, `Trace origin and exact correlated logs`) via `mise run test:board:ui` |
| 419 · `08: facets follow the URL through paging, close, Back and Forward at two sizes, and Logs keeps an explicit empty choice` | O | 004 | At 70 and 3 records open one facet, page only the list, close without reads. Back and Forward restore URL, counts and selection. Preserve explicit empty Logs facets through reload. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Facets independent cache and continuation`, `Facets autocomplete and off-page selections`, `Logs selected detail and history`) via `mise run test:board:ui` |
| 525 · `03: the execution resource refuses a cancel from another origin before reading the session, and a same-origin cancel reaches its execution once` | Origin+V | 004 | Foreign cancel returns 403 WYRD_AUTH_403_ORIGIN_REFUSED before session resolution with zero dispatch. Same-origin authorized control targets the selected execution exactly once. Observe durable outcome. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Investigation transport retries and cancellation`, `Execution recovery distinguishes unknown and terminal outcomes`) via `mise run test:board:ui` |
| 576 · `05: Home and Account documents read the selected session and the profile once, Account enumerates sessions apart, and the shell names a human or its API key` | S+A | 003B | Cold Account resolves selected session, human profile and all sessions once each. Display username and refuse browser key authentication. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` · `Account cold load overlaps session and route module, proves real cursor continuation, warm reuse, zero-read shell, and live negative controls` + `tests/production-auth.integration.test.ts` · `OIDC-off credential UI` via `mise run test:board:ui` & `mise run test:identity:ui` |
| 576 · `05: Home and Account documents read the selected session and the profile once, Account enumerates sessions apart, and the shell names a human or its API key` | S+A | 004 | Home resolves selected session and profile once, never enumerates all sessions. Verify the same human label at both widths. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Home independent sections and selection recovery`) + `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 609 · `05: the next request after an authority change reflects the current authority` | G | 008 | Deny people listing, grant access and show actual members on the same session’s next request. | PASS (`deb0346c3+TASK-019`) — `tests/account.integration.test.ts` · `A viewer reads People on the next request after an administrator grants a scoped role` via `mise run test:board:ui` |
| 635 · `05: Gateway Overview pages its models through the models resource alone` | GW | 008 | First 50 models exclude m50. Next page shows m50 without m00 and reads only model continuation. | PASS (`95b228613`) — `tests/board.integration.test.ts` (`Gateway overview frozen window and independent sections`) via `mise run test:board:ui` |
| 663 · `10: an execution opens its exact Verifier version and its pull request at the generation that admitted it, from the page and from the Verify row` | V | 006 | Open the exact executed Verifier 1.0.0 despite a newer version from execution and Verify. | PASS (`deb0346c3+TASK-013`) — `tests/board.integration.test.ts` (`Registry exact Card links and version bindings`) via `mise run test:board:ui` |
| 663 · `10: an execution opens its exact Verifier version and its pull request at the generation that admitted it, from the page and from the Verify row` | PR | 007 | Compare grouped Verify row and execution links to repository 4242 and distinct admitting generations for cancelled and queued members. | PASS (`e08e54fa1+TASK-018`) — `tests/board.integration.test.ts` (`Reviews open from Verify and an execution at the admitting set`) via `mise run test:board:ui` |
| 714 · `09: Older then Newer returns to the first page, and a population or sort change starts over` | O+V | 004 | Older then Newer restores the identical first 50 Logs IDs and Verify times. Population change drops cursor, reversed sort restarts in correct order. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Investigation Live hold and brush`, `Logs selected detail and history`, `RUM retained continuation and page labels`) + `pg_verify_search::verify_search_summary_values_and_progressive_reads` |
| 765 · `07 dashboard: a drag reruns every panel in one batch, reset reuses the loaded answer, and the final range wins` | D | 004 | Brush all panels in one batch, reset to loaded totals without a run, race two drags and keep final total and errors. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Dashboard resize and range execution`, `Dashboard immutable pinned and latest revisions`) via `mise run test:board:ui` |
| 819 · `13: narrow reading follows saved positions; Escape keeps the saved bounds unwritten; a kept keyboard edit saves and reloads exactly` | D | 004 | Wide saved bounds and narrow reading order survive reload. Escape a keyboard preview without a write. Keep a keyboard resize with one save and reload exact bounds. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Dashboard layout equivalence and navigation`, `Dashboard resize and range execution`) via `mise run test:board:ui` |
| 892 · `06: Live holds an investigated list across ticks, counts distinct arrivals, resumes, and stops on Pause or departure` | O | 004 | Logs detail and hover hold rows through ticks. Count two distinct arrivals once, resume to newest, coalesce held refresh, stop after Pause or departure. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Investigation Live hold and brush`, `Logs selected detail and history`) via `mise run test:board:ui` |
| 1070 · `metrics isolates workspace and late replies` | O | 004 | Switch Metrics with equal bounds. Clear names, selected gauge, chart, tiers and choices before B resolves. Preserve shared filters and reject stale A replies. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Metrics lifecycle successful late body completion`, `Metrics lifecycle confirmed transport cancellation`, `Metrics lifecycle Account workspace replacement`, `Metrics lifecycle same-user relogin`, `Metrics lifecycle cross-tab logout and Back`, `Metric values identity grouping and overflow`, `Metric values discovery selection and reset`) via `mise run test:board:ui` |
| 1212 · `execution opens compact then loads selected parts` | V | 004 | On click and reload resolve status and exact Verifier once, with shell reads accounted separately. Load no invocation or publication before selection. Detect duplicate work. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Execution snapshot preserves recorded member identity`, `Execution projection restores authored evidence and findings`, `Execution publication selects exact producers and downloads`, `Execution recovery distinguishes unknown and terminal outcomes`) via `mise run test:board:ui` |
| 1277 · `review opens explicit report and reuses history` | PR | 007 | Latest loads history once. Queued member has no preview. Pin older members, explicitly preview and close report, return latest without fresh history duplication. | PASS (`e08e54fa1+TASK-018`) — `tests/board.integration.test.ts` (`Reviews open a pinned report and return to the latest`) via `mise run test:board:ui` |
| 1405 · `board support streams once and preserves facet errors` | V | 004 | Rows appear before held charts. Load list, two charts and two facets once under typed budgets. One failed facet remains distinct and siblings survive. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Verify budgets independent support and probe sensitivity`, `Facets independent cache and continuation`) via `mise run test:board:ui` |
| 1561 · `verify searches all panels and restores applied SQL` | V | 004 | Bind WHERE across list, charts and facets. Verify 69 of 70 IDs as 50+19, Back/reload, clear expression only, reject invalid edit or link without reads. Include unfinished null verdicts and restricted regrouping after late privileged replies. Compare the restricted three Prompt executions against the full five including two seeded pull members. Use existing server seeds without requiring review pages. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Investigation validated routes and calendar precision`, `Investigation candidate cancellation and refusal`, `Verify population authorization and restoration`, `Verify budgets independent support and probe sensitivity`) + `pg_verify_search::verify_search_summary_values_and_progressive_reads` |
| 1770 · `home streams independent results and links exact records` | H | 004 | Hold inventory while failures and Services render. Fail each independently, skip empty trends, batch two Service labels, link exact failed execution and carry executed SQL and ordered binds into Query. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Home independent sections and selection recovery`, `Workbench definition and chart round trip`) + `pg_observe::*` & `pg_analytics::*` |
| 1770 · `home streams independent results and links exact records` | H | 006 | Verify kind link includes prerelease and Recently registered opens its precise Card version. Follow actual Service relationships. | PASS (`deb0346c3+TASK-013`) — `tests/board.integration.test.ts` (`Registry exact Card links and version bindings`; `Registry Service charts and scoped Verify` follows the Service's relationship) via `mise run test:board:ui` |
| 1947 · `home retries selection without duplicating creation` | H | 004 | Select dashboard, reload, preserve stale draft on conflict, save empty without running, reset selection without deletion and retry selection without recreating starters. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Home independent sections and selection recovery`, `Dashboard layout equivalence and navigation`) + `pg_analytics::*` |
| 2115 · `trace selection and correlated logs stay scoped` | O | 004 | Shared span ID in two traces never mixes trees or logs. Load waterfall and selected span together once, preserve return URL, select child and correlated log, discard obsolete detail. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Trace origin and exact correlated logs`, `Trace tied pagination and malformed hierarchy`) via `mise run test:board:ui` |
| 2300 · `explorers preserve table controls and executed queries` | O | 004 | Sort, refuse without stale rows, recover, group and ungroup. Preserve column order in URL and CSV. Wrap and keyboard resize locally. Transfer exact Logs and Metrics plans with binds to Query and back. Page points 50/10/50. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Logs selected detail and history`, `Metric values discovery selection and reset`, `Workbench definition and chart round trip`, `Charts authored series gaps and brushing`) + `pg_observe::*` |
| 2462 · `gateway streams siblings and pages a frozen window` | GW | 008 | Freeze one window before panel work. Show tiles, charts and models while costs wait or fail. Page models alone using identical bounds. | PASS (`95b228613`) — `tests/board.integration.test.ts` (`Gateway overview frozen window and independent sections`) via `mise run test:board:ui` |
| 2582 · `account pages keys without rediscovery or unrelated counts` | K+A | 003B | Create 51 active human keys. Check exact newest 50 then remaining ID/name via returned cursor, disjoint union, zero-read newest return, one initial session enumeration, none repeated and no access counts or profile reload on paging. | PASS (`ec66c47ef+003B-R2`) — `tests/account.integration.test.ts` · `Account pages 51 active personal credentials across the 50-row boundary without rediscovery or unrelated counts` (independent minted `{id, name}` oracle, actual cursor continuation, settled zero-read newest return across `product`, `session`, and enumeration counters) via `mise run test:board:ui` |
| 2582 · `account pages keys without rediscovery or unrelated counts` | G+GW | 008 | Seed 101 viewers. Append exact principal choices cursor once without first page, counts or Gateway view refresh. Set then clear one 400-day horizon once each without counts. Create Service account and refresh identity and counts once, increment by one. | PASS (`e08e54fa1+TASK-019` combined 019+020+023 Board 2582 run) — `tests/board.integration.test.ts` (`Gateway controls independent drafts and principal budgets`) + `tests/account.integration.test.ts` (`Data expiration sets and clears one table rule with one request each and rereads nothing`, `Service accounts are created with or without one scoped role and refresh their counts once`, `Account pages 51 active personal credentials across the 50-row boundary without rediscovery or unrelated counts`) via `mise run test:board:ui` |
| 2784 · `verify holds distinct live arrivals` | V | 004 | Hold Verify rows on hover, focus or investigation. Count one repeated then two distinct arrivals. Resume even while hovered, clear hold on scope change and stop obsolete polling. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Investigation Live hold and brush`) via `mise run test:board:ui` |
| 2971 · `only Account switches live workspaces` | S | 003B | Only Account enumerates and switches live workspaces. Preserve source tab, reject foreign mutation and send a revoked target to its login after one selection check without leaking tenant content. | PASS (`ec66c47ef+003B-R2`) — `tests/account.integration.test.ts` · `Delayed identity transitions cancel real server reads, preserve source tabs, recover Back retry, and evict only refused resource` + `Rust deep link, ambiguous cookies, foreign origin mutation, workspace switch, and sign-out enforce embedded host isolation` (out-of-band server revocation of `board-b` + `MutationObserver` proving zero transient protected content throughout replacement and 1 selection check) via `mise run test:board:ui` |
| 2971 · `only Account switches live workspaces` | S | 004 | Populated Home has no chooser at 390 or 1440. Verify correct destination data after switch. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Home independent sections and selection recovery`, `Metrics lifecycle Account workspace replacement`) via `mise run test:board:ui` |
| 3125 · `either sign out clears all tab recents` | S | 003B | Menu and Account sign-out each revoke once, clear Recent and selected cookie, preserve the other live session and require login. | PASS (`5fc1dc9db3+003B-R1`) — `tests/account.integration.test.ts` · `Rust deep link, ambiguous cookies, foreign origin mutation, workspace switch, and sign-out enforce embedded host isolation` (exercises both Account page `Sign out` and shell Account-menu dialog `Sign out`) + `Delayed identity transitions cancel real server reads, preserve source tabs, recover Back retry, and evict only refused resource` via `mise run test:board:ui` |
| 3125 · `either sign out clears all tab recents` | S | 004 | Populate both tenants’ Recent with executions. Identity replacement and either logout clear entries, including after sign-in, Back and late responses. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Metrics lifecycle cross-tab logout and Back`, `Verify budgets independent support and probe sensitivity`) via `mise run test:board:ui` |
| 3189 · `service scope hides only the Verify service column` | V | 004 | Service scope binds exact name, shows one removable chip, hides only Service column even for empty results and restores it on removal. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Verify population authorization and restoration`) via `mise run test:board:ui` |
| 3189 · `service scope hides only the Verify service column` | V | 006 | Enter that scoped Verify result from the actual Service Overview link. | PASS (`deb0346c3+TASK-013`) — `tests/board.integration.test.ts` (`Registry Service charts and scoped Verify`) via `mise run test:board:ui` |
| 3296 · `graph keeps directed parents orphans and cycles` | O | 004 | Preserve all ten spans, directed parents, orphans, cycles and repeated names as distinct nodes. No phantom parent 99. Select cycle, orphan and grouped spans by ID with only selected detail work. Sync inspector, list, graph and URL on Back. Switch views and clear locally without waterfall reload. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Trace tied pagination and malformed hierarchy`, `Trace origin and exact correlated logs`) via `mise run test:board:ui` |
| 3453 · `Rust deep link boots an interactive sign-in page without the Node host` | S | 003B | Direct protected Verify URL serves 200 and a working password form with retained target and no browser errors. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` · `Rust deep link, ambiguous cookies, foreign origin mutation, workspace switch, and sign-out enforce embedded host isolation` via `mise run test:board:ui` |
| 3453 · `Rust deep link boots an interactive sign-in page without the Node host` | V | 004 | Submit the real password form from the protected deep link. Render alpha-prompt at the original Verify path with no page errors. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Verify budgets independent support and probe sensitivity`, `Investigation transport retries and cancellation`) via `mise run test:board:ui` |
| 3470 · `Verify loads the seeded first page through three tenant searches` | V | 004 | One selected-session read then three distinct concurrent tenant POSTs with matching predicate. Compare all 50 ordered seeded IDs and links, no raw SQL or duplicate traffic. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Verify budgets independent support and probe sensitivity`) via `mise run test:board:ui` |
| 3548 · `Verify opens the one execution selected by its exact WHERE value` | V | 004 | Exact bound WHERE selects one independently known ID. Open that execution and compare the URL and rendered identity. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Verify population authorization and restoration`, `Sharing exclusive targets and reauthorization`) via `mise run test:board:ui` |

### `app/lib/account.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 115 · `Workspace shell keeps navigation, modal focus cycle, desktop-resize close, and content within the viewport` | UI | 003B | Check shell geometry, rail destinations, focus trap and restoration, resize dismissal, keyboard and no viewport overflow. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 219 · `Account cold load overlaps session and route module, proves real cursor continuation, warm reuse, zero-read shell, and live negative controls` | A+K | 003B | Overlap session and route import. Verify 55 seeded keys including revoked control as 50+5 with exact IDs and real cursor, zero warm shell reads and failing extra/serial request controls. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 424 · `Account personal API key lifecycle enforces bounds, scopes, authoritative metadata, secret cleanup, and durable revocation` | K | 003B | Validate bounds and scopes, one-time reveal, cleanup on exit, server metadata and persisted revocation after reload. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 670 · `Password change distinguishes wrong current password from expiry, then rotates password and revokes sibling sessions` | P | 003B | Distinguish wrong password from expiry, rotate, reject old password and revoke sibling sessions. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 712 · `Entry availability exhausts retries before manual Retry, preserves mounted draft on non-placeholder chunk failure, and allows explicit Reload` | UI | 003B | Exhaust transient retries then manual Retry. Preserve mounted draft on chunk failure until explicit Reload. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 824 · `Delayed identity transitions cancel real server reads, preserve source tabs, recover Back retry, and evict only refused resource` | S | 003B | Cancel delayed reads, isolate tabs, retry Back, reject stale writes and evict only refused resource. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 954 · `Visual & responsive check covers all six assigned studies at 1280, 1440, and 390 in both themes` | UI | 003B | Inspect all six assigned studies at 1280, 1440 and 390 in both themes. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 1021 · `Invitations and direct admin reset codes enforce acceptance, revocation, single use, and no auto-login` | P+Inv | 003B | Refuse revoked invite, enroll valid user, consume admin reset once, end sibling session and require explicit login. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:board:ui` |
| 1138 · `Mail-backed verified signup, browser-bound discovery, recovery email, and mailed password reset work end-to-end` | Mail | 003B | Real mail signup, wrong-browser discovery refusal, verified recovery address and mailed reset through I. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:identity:ui` (`WYRD_UI_BOARD_SUITE=providers`) |
| 1268 · `Provider login verifies advertised order, mandatory SSO, real completion redirect, and sibling broadcast` | SSO | 003B | Compare provider order with advertised methods, require company login, finish real redirect and reconcile sibling tab through I. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` via `mise run test:identity:ui` (`WYRD_UI_BOARD_SUITE=providers`) |

### `app/lib/experiment.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 441 · `Scenario 1: browse Runs, open one Run, compare selected Runs, every Run tab, and refresh live updates` | Run | 006 | Browse, compare pinned Runs and inspect seven tabs, read-only parameters, hardware present/absent and exact Model lineage. Refresh live metric to 0.945. | PASS (`e08e54fa1+TASK-014`) — `tests/experiment.integration.test.ts` (`browse Runs, open one Run, compare selected Runs, every Run tab, and refresh live updates`) via `pg_experiment_ui_e2e::experiment_ui_journey` ([Experiment browser selection](#experiment-browser-selection)) |
| 587 · `Scenario 2: inspect actual files, HTML sandbox isolation, byte-exact downloads, and native Bifrost tables` | File | 006 | Plot to selected artifact, PDF, CSV, text, JSON, sandboxed HTML/source, unsupported binary and exact binary/text downloads. Distinguish empty and populated native tables. | PASS (`e08e54fa1+TASK-014`) — `tests/experiment.integration.test.ts` (`inspect plots, stored files and native tables of one Run`) via `pg_experiment_ui_e2e::experiment_ui_journey` ([Experiment browser selection](#experiment-browser-selection)) |
| 671 · `Scenario 3: bounded loading, lazy tabs, metadata reuse, multipage continuation, navigation, and stale response protection` | Run+File | 006 | Bound Run and file pages to 50, disjoint tied sort continuation, server status filter, local search and beyond-page file lookup. No eager tabs or per-row calls. Reuse metadata and curves, bound compare, hardware and lineage. Restore direct URL, reload and history, reject late selection. | PASS (`e08e54fa1+TASK-014`) — `tests/experiment.integration.test.ts` (`bounded pages, search, reuse, direct links and late replies`) via `pg_experiment_ui_e2e::experiment_ui_journey` ([Experiment browser selection](#experiment-browser-selection)) |
| 912 · `Scenario 4: unauthorized scoped principal and second tenant cannot read another tenant listings, bytes, or tables` | File | 006 | Deny ungranted same-tenant viewer and both cross-tenant directions on listings, bytes and tables. Leak no Run data. | PASS (`e08e54fa1+TASK-014`) — `tests/experiment.integration.test.ts` (`a person without access and another workspace learn nothing about a Run`) via `pg_experiment_ui_e2e::experiment_ui_journey` ([Experiment browser selection](#experiment-browser-selection)) |

### `app/lib/server/auth/onboarding.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 185 · `a platform operator signs in to the console and navigates it by route data` | Plat | 008 | Sign in as operator, navigate platform pages and verify platform-only isolation. | PASS (TASK-021) — `tests/platform.integration.test.ts` (`a platform operator signs in to the console and navigates it by route data`) via `mise run test:identity:ui` |
| 215 · `the root page offers creation and discovery only when they are usable` | Mail | 003B | Hide unusable creation and discovery, retain workspace input and disabled signup guidance, expose both links when enabled. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 239 · `an emailed proof creates a workspace whose administrator signs in with a passphrase` | Mail | 003B | Clear proof fragment, suggest slug, refuse reserved name, retry on same proof without another email and sign back in as administrator. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 295 · `at the owned-workspace limit the page replaces creation with the way back` | Mail | 003B | Cap refusal removes submit, links back and creates no second tenant. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 329 · `a verified address finds its workspaces by link or pasted code` | Mail | 003B | Link and pasted proof list verified workspaces with correct labels and login URLs, clear fragment and reject another browser. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 375 · `a password account resets its password with a mailed code` | P | 003B | Password-only workspace offers reset without SSO. Mail code changes password and enables new login. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 408 · `a signed-in administrator verifies a recovery email from the account page` | Mail | 003B | Verify signed-in recovery email from Account and remove proof from location. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 433 · `a signed-out browser opening a recovery email link is told to sign in` | Mail | 003B | Signed-out recovery link requests sign-in for the correct tenant without verifying. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 445 · `the administrator invites a teammate who enrolls and approves a CLI sign-in` | Inv | 003B | After authenticated invitation setup follow mailed enrollment, approve CLI device sign-in and confirm teammate identity through the issued credentials. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 445 · `the administrator invites a teammate who enrolls and approves a CLI sign-in` | Inv | 008 | Create and send invitation through admin controls and repeat enrollment through CLI approval. | PASS (`deb0346c3+TASK-019`) — `tests/onboarding.integration.test.ts` · `the administrator invites a teammate who enrolls and approves a CLI sign-in` via `mise run test:identity:ui` |
| 534 · `a Google proof creates a workspace its creator signs in to with Google` | Mail | 003B | Google proof creates workspace and creator signs in again through Google. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 566 · `a Google proof without a verified email confirms one by mail and creates the same attempt` | Mail | 003B | Unverified Google email requires mail confirmation on the same attempt and creates only one workspace. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |
| 625 · `a configured challenge refuses a failed token, and the fresh token creates one workspace` | Mail | 003B | Failed challenge creates nothing. Reset and submit fresh token, observe fail then pass and one workspace. | PASS (`2c090fced6+003B`) — `tests/onboarding.integration.test.ts` via `mise run test:identity:ui` |

### `app/lib/server/auth/production-auth.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 460 · `production SSO crosses replicas` | SSO+Origin | 003B | Cross replicas for real SSO, reuse cookie after replica replacement and expose no secrets. Reject forged, mismatched, spent and replayed bindings, retired callback, wrong tenant, stale cookies and cross-site mutation. Logout kills only that login on both replicas. | PASS (`ec66c47ef+003B-R2`) — `tests/production-auth.integration.test.ts` · `production SSO crosses replicas` (real Chromium multi-replica SSO crossing via test-only transport forwarder + rendered DOM checked against Chromium's own captured SSO cookie) via `mise run test:identity:ui` |
| 460 · `production SSO crosses replicas` | SSO | 008 | Deny reader administration. Cancel deactivation and removal without changes, confirm deactivation, revoke connection sessions on both replicas and retain headless key exchange. | PASS (`576cc7bd4+TASK-020`) — `tests/production-auth.integration.test.ts` · `production SSO crosses replicas` (reader refused on page and API, cancelled endings send no write, confirmed deactivation ends three company sessions on both replicas, headless key still exchanges) via `mise run test:identity:ui` |
| 613 · `OIDC-off credential UI` | SSO+K | 003B | No active provider means no SSO or key recovery. Reject browser keys and foreign password POST. Preserve local login and independent headless exchange across logout. | PASS (`2c090fced6+003B`) — `tests/production-auth.integration.test.ts` · `OIDC-off credential UI` via `mise run test:identity:ui` |
| 613 · `OIDC-off credential UI` | SSO | 008 | Refuse viewer and foreign admin, allow local admin staging without modifying another tenant. | PASS (`576cc7bd4+TASK-020`) — `tests/production-auth.integration.test.ts` · `OIDC-off credential UI` (viewer 403, local administrator stages through Settings, foreign administrator refused and the staged connection unchanged) via `mise run test:identity:ui` |
| 699 · `production multi-provider tenant switch` | SSO | 003B | Keycloak and Dex sessions coexist. Reject wrong provider and same-issuer wrong tenant. Enumerate live sessions only, clear forged and revoked hints, switch on both replicas and logout one without affecting peers. | PASS (`ec66c47ef+003B-R2`) — `tests/production-auth.integration.test.ts` · `production multi-provider tenant switch` (real Chromium Keycloak↔Dex switching across replicas with per-switch delimited replica logs and destination shell checks) + `identity_e2e::tenant_provider_switch_journey` & `tenant_connection_session_cutoff_journey` via `mise run test:identity:ui` |
| 813 · `production provider replacement settings` | SSO | 008 | Stage, discard, restage and test second realm without issuing session. Reject invalid recovery and unauthorized changes. Activate exact tested replacement, invalidate old sessions, preserve headless key and hide secret. Remove retired connection once, cancel then confirm active removal. | PASS (`fd58f4778`) — `tests/production-auth.integration.test.ts` · `production provider replacement settings` (stage, discard, restage, real second-realm test in its own tab with no new cookie, unusable and foreign recovery keys refused, the activated connection has the tested candidate's id and revision, activation ends the old session on both replicas, retired connection removed once then 404, active removal cancelled then confirmed) via `mise run test:identity:ui` |
| 940 · `production SSO account settings` | K+SSO | 003B | SSO viewer has no current-password control, defaults to 30 days and no scopes. Issue cards:read only, verify exchange and hide secret and session after dismissal. | PASS (`2c090fced6+003B`) — `tests/production-auth.integration.test.ts` · `production SSO account settings` via `mise run test:identity:ui` |
| 972 · `production required company SSO settings` | SSO | 008 | Show lockout count. Reject missing confirmation, reader, key and password proof. Enable via company admin, increment revision once, suppress password, refuse stale update then disable. | PASS (`fd58f4778`) — `tests/production-auth.integration.test.ts` · `production required company SSO settings` (count shown, unacknowledged change disabled, reader, bearer-key policy `PUT` and password proof refused, the refusal's link completes company sign-in and returns to Settings Sign-in where a renewed confirmation enforces, revision +1 on the other replica, password session ended and login refused on both, stale update 409, requirement lifted) via `mise run test:identity:ui` |

### `app/lib/server/production-host.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 114 · `merged React production host serves authenticated pages, Bifrost query, file preview/download, and tenant/resource refusals` | S+Origin | 003B | Serve embedded document and authenticate human. Reject ambiguous cookies on protected reads, logout and password mutation without changing either session or password. Single logout invalidates selected login. | PASS (`2c090fced6+003B`) — `tests/account.integration.test.ts` · `Rust deep link, ambiguous cookies, foreign origin mutation, workspace switch, and sign-out enforce embedded host isolation` via `mise run test:board:ui` |
| 114 · `merged React production host serves authenticated pages, Bifrost query, file preview/download, and tenant/resource refusals` | Query | 004 | Render correct tenant Home and run real Bifrost query. Compare ordered alpha/42 and beta/99, deny unauthorized query with RBAC problem. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Home independent sections and selection recovery`, `Workbench target isolation and refusal`, `Workbench definition and chart round trip`) via `mise run test:board:ui` |
| 114 · `merged React production host serves authenticated pages, Bifrost query, file preview/download, and tenant/resource refusals` | File | 006 | Open exact model name/version. Compare preview and attachment bytes, nosniff and disposition. Refuse binary preview with 200, null content and an explicit limitation shown in the browser, conceal foreign UID with 404, refuse wrong workspace session and deny ungranted artifact access with 403 without disclosure. | PASS (`ea4a0324d+TASK-013 round 1`) — `tests/board.integration.test.ts` (`Registry file previews and downloads`) via `mise run test:board:ui`. The former 400 belonged to the retired BFF preview endpoint. 403 without any Card permission; 404 for a Card outside the caller's grants. |

### `app/lib/server/usage.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 75 · `available: a usage-only member reads, switches and exports exact usage for each month` | Usage | 009 | Usage-only viewer sees retained units and exact daily custom_data 6 CSV. Toggle legend without reads, switch two earlier months with one period read each, preserve selections and isolate other tenant. | PASS (TASK-026) — `tests/usage.integration.test.ts` · `available: a usage-only member reads, switches and exports exact usage for each month` via `mise run test:identity:ui` |
| 124 · `available: a viewer without usage:read sees a refusal, never zero` | Usage | 009 | Denied viewer sees permission problem without unavailable message, total or export. | PASS (TASK-026) — `tests/usage.integration.test.ts` · `available: a viewer without usage:read sees a refusal, never zero` via `mise run test:identity:ui` |
| 139 · `unavailable: unreadable accounting is a problem, never zero` | Usage | 009 | Unreadable accounting shows unavailable problem without denial, total or export. | PASS (TASK-026) — `tests/usage.integration.test.ts` · `unavailable: unreadable accounting is a problem, never zero` via `mise run test:identity:ui` |

### `app/lib/platform-performance.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 197 · `configured telemetry: a replica change and Back reload metrics alone; a range change reloads the view` | Telemetry | 008 | Initial and changed range each read status, metrics and traces once. Replica and Back read only scoped metrics and preserve trace rows. | PASS (TASK-022) — `tests/platform.integration.test.ts` (`configured telemetry: a replica change and Back reload metrics alone; a range change reloads the view`) via `mise run test:identity:ui` |
| 251 · `unconfigured telemetry: the page says so and reads nothing more` | Telemetry | 008 | Show unconfigured state after status. No metrics, traces or polling across refresh interval, replica change or Back. | PASS (TASK-022) — `tests/platform.integration.test.ts` (`unconfigured telemetry: the page says so and reads nothing more`) via `mise run test:identity:ui` |

### `app/lib/spike.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 414 · `running approval publication and cursor` | Approval+V | 004 | Refuse viewer without changing pending occurrence. Approve once with reason and resume same execution. Follow exact producer step/item/iteration/attempt/output, reload and verify bytes and digest. Follow invocation cursor and Back, no continuation on complete page. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `tests/board.integration.test.ts` (`Execution publication selects exact producers and downloads`, `Execution recovery distinguishes unknown and terminal outcomes`) + `pg_approvals::{a_pending_approval_is_decided_once_and_resumes_the_same_execution,an_approval_expires_with_its_execution}` + `pg_verification_routes::local_publication_downloads_redeem_under_verifier_read` + `pg_verify_search::verify_search_summary_values_and_progressive_reads` |
| 610 · `latest and pinned member cursors` | PR | 007 | Latest and explicitly pinned sets each return 50+1 unique members. Continue by last name/version/UID/execution tuple pinned to generation without history refetch. Keep latest URL unpinned and pinned URL fixed. Returning to page one reuses fresh data under RT-4, with any required reload scoped to that generation. | PASS (`e08e54fa1+TASK-018`) — `tests/board.integration.test.ts` (`Reviews page the latest and a pinned set of Verifiers`) via `mise run test:board:ui` |
| 750 · `the time-bound check needs both input bounds and each lower bound, in either operand order` | Pure | 003B | Accept reversed comparisons in logical and physical plans. Reject missing input lower/upper or event/result lower bounds and non-bound operators. | PASS (`2c090fced6+003B`) — retained in `spa/lib/plan-bounds.ts` & `spa/lib/plan-bounds.test.ts` via `mise run ui:check` |
| 788 · `completed PR feedback and verify explain control` | V | 004 | Compare filtered and plain logical and physical plans for list, two charts, verdict facet and group. Bind ID below aggregation, join checkpoint by result_id, reject newer opposite verdict, no extra sort or unbounded scans. Remove input lower bound and checkpoint join as failing controls. | PASS (`b8a0bf4088+TASK-004-OptionB`) — `pg_verify_search::verify_statements_bound_every_scan_and_sort` & `pg_verify_search::verify_search_summary_values_and_progressive_reads` (logical + physical `EXPLAIN` audit across list, timeline, top-verifiers, verdict facet, and grouped list, plain & filtered, with pre-projection `TopK` physical keys and 6 live mutation negative controls against Oracle) |
| 788 · `completed PR feedback and verify explain control` | PR+V | 007 | Completed PR preview reads explicit report and selected feedback, close locally. Each finding change reads only its feedback. Save once and reload. Check grouped heading, tally, exact execution, verdict and timestamp against independent membership. | PASS (`e08e54fa1+TASK-018`) — `tests/board.integration.test.ts` (`Reviews keep completed reports, feedback and Verify in agreement`) via `mise run test:board:ui` |

### `packages/ui/src/lib/mcp.integration.test.ts`

| Original line and case | Server | First task | Required observations | Completed browser proof |
| --- | --- | --- | --- | --- |
| 57 · `MCP App reads answer as the same caller SDK reads, authorized or refused` | MCP | 003B | Retire only interactive executor parity. Preserve headless SDK/MCP Card UID, table listing, three ordered parameterized rows and successful terminal count, cancellation and cards-only query denial. Recheck discovery and retained operations in 011. | PASS (`ec66c47ef+003B-R2`) — headless Rust SDK (`WyrdClient`) and MCP (`rmcp`) parity verified via `wyrd-testing::oracle mcp::pg_tests::sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal` (including `QueryTerminalOutcome::Success`, `row_count == 3`, and exact `WYRD_PERMISSION_403_DENIED_RBAC` on both clients), `wyrd-testing::oracle mcp::pg_tests::agent_runs_three_table_analytical_query_through_mcp`, `wyrd-testing::oracle prepared_scalar::prepared_scalar_in_flight_cancellation_retains_charge_and_settles`, and `wyrd-cli::cli pg_tests::init_selected_mcp_host_reads` |

### Experiment browser selection

014 restores `tests/experiment.integration.test.ts` and 026 restores `tests/usage.integration.test.ts` through the shared launcher with the SPA built and Chromium installed as in B. Select only the affected case during development. Until each browser phase returns, its server result alone cannot demonstrate Chromium coverage.

```sh
mise run build:server
WYRD_REQUIRE_SPA=1 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -euo pipefail
mise run db:migrate:all:inner
failed=0
for case_name in identity_ui_e2e::usage_ui_journey pg_experiment_ui_e2e::experiment_ui_journey
do
  cargo nextest run --locked -p wyrd-testing --test server_platform --run-ignored=all \
    --no-tests=fail --test-threads=1 -E "test(=${case_name})" || failed=1
done
exit "$failed"'
```

## Proof applied to each task entry

Use the [performance and interaction cases](spec.md#evidence) and [counting rules](design/backend-reads.md#counting-rules) with each corresponding operation. Record measured results and revisions alongside the owning baseline. From 005 onward apply each rule only where the slice changes the corresponding behavior. Reuse shared proof and valid covering runs.

- From 003B onward register browser requests and responses for reads and mutations in Rust. Consume `spa/generated/contracts.ts`, shared HTTP, session, problems, Query policy, domain options, internal primitives and Chromium support. Reject duplicate owners and removed-host dependencies.
- 003 owns Chromium timing and request events. Start before route preload. Capture first useful data and final settlement or cancellation, including retries and failures. Hold one real response to prove independent starts. Compare cold, pending rerender, fresh return, stale return and one changed input. Check control traffic appears and an extra request or serial dependency trips the limit.
- Each server owner captures SQLx statements at 1 and 50 populated records using `wyrd_testing::StatementCapture`. 001 owns the shared Oracle submission observation. Reuse it from 002 onward. 004 owns stream-drop and analytical cancellation proof. Separately label authorization, metadata, catalog and analytical work. Require a known statement and submission on the same probes, then test omission and extra work. Compare exact IDs with independent source data. Test denied records before aggregation and pagination. Exercise a large seeded EXPLAIN with the intended access path declared before edits. Check tenant-leading lookup, cursor order without full scan or sort on indexed reads, analytical pruning, bounded top-k and actual files for trace joins. Cancel before dispatch and during collection and check resource release.
- Recheck affected warm direct verification and Oracle with listeners connected and misses separately. Account for each moved or added wait against PERF-2. Delay recording and prove caller success. No benchmark requested. Apply STORE-1 only to named changes, with append-only migrations, PostgreSQL time and tenant-leading forced RLS. Preserve all supported language and headless journeys.
- Use the assigned [visual studies](design/new_style/references.md#selected-designs) on the real route at 1280, 1440 and narrow widths in both modes. Verify keyboard, focus, local scrolling, browser errors, failure states and no unintended page overflow. Record screenshot differences. Old BFF traffic, CSS classes and React Router internals cannot prove SPA behavior.
- Repeat affected prior cases after each related change. Select applicable checks and mandatory gates by [verification scope](../../../TESTING.md#which-lane-do-i-run). The available checks include `mise run ui:check`, `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run check:deps`, `mise run codegen:check`, `mise run py:format:check`, `mise run py:lints`, `mise run py:typecheck`, `mise run ts:format:check`, `mise run ts:lints`, `mise run ts:typecheck`, `mise run docs:check` and `mise run check:examples`. For changed examples preserve actual execution including `mise run test:examples`. Reserve full integrated lanes for change review.
