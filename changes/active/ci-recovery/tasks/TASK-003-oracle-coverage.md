---
id: TASK-003
kind: implementation
status: review
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-003]
depends_on: [TASK-001]
---

# Restore ordinary Oracle integration coverage

Use the working Rust setup from TASK-001. The [integration target](../../../../crates/vala/bifrost-oracle/Cargo.toml#L17)
requires `test-support`, while the dedicated gate selects ignored cases.
Restore ordinary coverage in the [family runner](../../../../scripts/run-family-tests.sh)
without widening other families or adding a second suite. See the
[coverage design](../design/notes.md#prove-coverage-and-measure-cost).
Estimate 40–160 handwritten lines.

## Acceptance

1. **Select the target (REQ-003).** Compare full `mise run test:vala`
   and a scoped Vala selection containing Oracle with a selection that
   omits it. Oracle members get `bifrost-oracle/test-support`. Unselected
   packages stay out. A requested family matching no package fails.

   **Evidence.** Tested the working tree on `dc99bf229` (Linux x86_64).
   `scripts/run-family-tests.sh` adds the feature after package selection, only
   when `bifrost-oracle` was selected. `mise run check:ci-selection` passes and
   now runs `scripts/test-family-runner.sh`, which uses real workspace metadata
   and records each nextest argument separately. Its ten cases cover full Vala,
   scoped Vala with and without Oracle, `wyrd`, `skald` and `shared` each in
   full and scoped alongside a selected Oracle without gaining Oracle or a
   feature, and a Vala selection with no member failing before nextest.
   Against the base runner the full and scoped Oracle cases fail. Enabling the
   feature whenever `WYRD_TEST_PACKAGES` names Oracle fails the three scoped
   non-Vala cases, and joining the flag and its value into one argument fails
   both Vala Oracle cases.
   For the full Vala package set, `cargo nextest list` shows
   `bifrost-oracle::integration` as the only binary the feature adds.
   Not run under bash 3.2; the change uses only syntax the script already used.
2. **Reconcile real executions (REQ-003).** The [source audit](../../../initiatives/test-gate-runtime/research/bifrost.md#establish-what-runs-first)
   counted declarations. Identify the 57 ordinary cases from source and
   account for any reviewed replacements. Compare nextest collection with actual case
   results in the migrated Vala lane and `mise run test:bifrost:gate`.
   Each intended case runs once per required environment, ordinary in
   Vala and ignored in the dedicated gate. Counts alone miss substitutions.

   **Evidence.** Source has 57 ordinary and 31 ignored cases, named in
   [Oracle case identities](#oracle-case-identities). No file under the crate's
   `tests/` changed since the audit landed in `9f7de7197`, so there are no
   replacements. Names were compared as sets: source against
   `cargo nextest list` with each lane's arguments, then against the status
   lines each lane printed. No lane had a missing, extra or repeated Oracle case.

   | Lane | Oracle collected | Oracle executed | Whole lane |
   |---|---|---|---|
   | `WYRD_TEST_PACKAGES=bifrost-oracle mise run test:vala` | 57 ordinary | 57 passed | exit 0, 427 passed, 31 ignored skipped |
   | `mise run test:vala` | 57 ordinary | 57 passed | exit 100, 2967 passed, 12 failed |
   | `mise run test:bifrost:gate` | 31 ignored | 31 passed | exit 100, 429 passed, 1 failed |

   The failures are outside this task and its diff:

   - Twelve `vala-verify` cases fail in full Vala. The same twelve fail under
     `WYRD_TEST_PACKAGES=vala-verify mise run test:vala`, whose nextest
     arguments equal the base runner's. Nine reject `citation_precision` or
     `allow_uncited_inconclusive` as unknown fields, and three report
     `SKALD_AGENT_422_CONTEXT_ACCOUNTING_UNSUPPORTED` for model `gpt-test`.
   - `wyrd-testing::scribe usage::storage_reconciler_replaces_disappeared_origins_and_only_finalizes_completed_hours`
     fails in the gate, whose command is unchanged, charging `108000000000`
     instead of `0`. The [platform console review](../../platform-console/review/vortex-merge-02/verdict.md)
     already records that value.
3. **Preserve standalone use (REQ-003).** Verify both groups still execute
   through the existing standalone Bifrost path. Credit its covering
   `mise run test:bifrost:integration:oracle` results when available.
   Preserve the Postgres lifecycle and check the Vala command against
   `mise run test:postgres:inventory` if its wiring changes.

   **Evidence.** The standalone and gate commands and the Postgres wrapper are
   unchanged, and `mise run test:postgres:inventory` passes.
   `mise run test:bifrost:integration:oracle` collected and executed all 88
   Oracle cases, 57 ordinary and 31 ignored, once each in both of two runs. The
   first exited 100 with 2676 of 2677 passed:
   `bifrost-execution fused::top_k_scan::tests::top_k_scan_live_boundary_oom_and_in_flight_cancellation_settle_to_zero`
   hung to the 900 s limit. The second exited 0 with 2677 passed. The same test
   passed 40 of 40 stress iterations and passed in full Vala, so the hang is
   intermittent. Its likely site is an unbounded `notified.await` in
   `assert_lifecycle_in_flight_cancel`; no stack was captured. The test and
   this lane's command are untouched by the diff, and the hang remains open.

## Oracle case identities

Ordinary, run by the Vala family (57):

```text
distributed_compat (1)
  oracle_session_shape_composes_with_the_distributed_planner_natively
forge::compaction_admission (8)
  acceptance_unknown_recovers_from_durable_state
  admitted_batch_reports_partial_progress_semantics
  independent_plan_publications_compose_on_current_head
  multi_plan_success_counts_all_committed_volume_once
  reconciliation_walks_every_open_operation_a_page_cannot_hold
  released_authority_gates_readiness_and_new_claims
  stale_planned_input_cannot_be_republished
  worker_wide_fifo_bounds_concurrent_attempts
forge::expired_cleanup (5)
  candidate_preparation_releases_sql_and_blocks_active_reads_and_competing_forge_claims
  cursor_replays_exact_prepared_candidate_after_refusal_uncertainty_and_takeover
  hung_cleanup_delete_surrenders_table_authority_at_the_lease_bound
  refused_prepared_cleanup_retains_identity_and_replays_after_root_clears
  terminal_file_list_row_is_removed_only_after_object_cleanup
forge::managed_rewrite (10)
  compaction_publishes_replacements_without_deleting_inputs
  managed_rewrite_applies_position_and_equality_deletes_to_output_rows
  managed_rewrite_cancellation_drains_and_preserves_possible_outputs
  managed_rewrite_failure_preserves_attempt_global_possible_outputs
  managed_rewrite_is_refused_under_critical_pressure
  managed_rewrite_output_identity_is_unique_across_concurrent_writers
  managed_rewrite_plan_matches_core_report_on_promoted_snapshot
  managed_rewrite_produces_exact_handoff_without_catalog_commit
  managed_rewrite_scaled_geometry_has_no_legacy_file_or_group_ceiling
  small_files_merges_staged_pairs_once_and_lone_files_wait
forge::orphan_cleanup (11)
  bounded_retry_resumes_after_cursor_without_starvation
  cross_table_plan_refuses_before_catalog_or_io
  hung_orphan_delete_surrenders_table_authority_at_the_lease_bound
  orphan_protection_sources_fail_closed_independently
  prepared_batch_takeover_is_replay_safe_and_sql_free_during_delete
  r3_bulk_eligibility_uses_postgres_age_and_exact_keys
  r3_bulk_publication_gc_lock_order_preserves_winner
  r4_bulk_cleanup_runs_on_normal_forge_schedule
  r4_publish_pinned_snapshot_fences_and_isolates_two_tenants
  rowless_output_uses_canonical_identity_and_full_protection
  s9_bulk_orphan_cleanup_grace_floor_and_sql_publication_deadline_fence
forge::promotion (7)
  scribe_promotion_integration_appends_existing_datafile_without_put
  scribe_promotion_integration_cancellation_drains_without_settlement
  scribe_promotion_integration_conflict_revalidates_before_retry
  scribe_promotion_integration_deadline_expires_before_conflict_retry
  scribe_promotion_integration_rejects_corrupted_object_before_catalog_io
  scribe_promotion_integration_rejects_physical_datafile_mismatch_before_catalog_io
  scribe_promotion_integration_reset_operation_retries_under_fresh_operation
forge::promotion::promotion_barrier (1)
  unsettled_promotion_blocks_rewrite_and_expiration
forge::publication (4)
  rewrite_publication_ambiguity_restart_settles_once
  rewrite_publication_commits_exact_handoff_and_delete_disposition
  rewrite_publication_conflict_revalidates_once_or_resets
  rewrite_scheduler_dispatches_only_after_promotion_and_authority
forge::reader_expiry_ordering (3)
  cut_read_completes_while_orphan_delete_holds_the_authority
  cut_read_completes_while_snapshot_expiry_holds_the_authority
  replaced_snapshots_expire_only_after_the_retention_window
forge::snapshot_expiration (4)
  prepared_claim_releases_sql_before_iceberg_and_hands_exact_names_to_cleanup
  retryable_catalog_failure_retains_prepared_authority
  worker_expiration_never_runs_orphan_cleanup
  worker_settled_expiration_returns_success_without_a_second_transition
scribe::accepted_retry::pg_tests (3)
  a_held_unclaimed_write_keeps_its_retained_input_charged_once
  a_retry_the_current_layout_refuses_is_acknowledged_under_its_own
  an_unheard_edit_still_governs_new_admission
```

Ignored, run by the Bifrost gate (31):

```text
forge::managed_rewrite (3)
  rewrite_outputs_share_the_combined_source_layout
  standard_variant_layouts_round_trip_per_file
  v3_row_lineage_survives_repeated_rewrite
forge::partition_expiry (8)
  daily_expiry_removes_only_complete_partitions_before_the_cutoff
  emptied_quiet_table_is_reclaimed_after_leader_change
  expiry_cutoff_follows_database_time_not_the_forge_clock
  expiry_discovers_quiet_tables_after_leader_turnover_and_late_promotion
  expiry_respects_custody_roots_then_hands_off_to_reclamation
  expiry_revalidates_the_policy_before_its_commit
  expiry_submits_nothing_after_losing_its_claim
  hourly_expiry_keeps_the_straddling_hour
forge::production_routes (19)
  a_promotion_planned_in_the_settlement_window_is_superseded
  coordinator_and_worker_delete_only_exact_never_published_generation
  dispatch_shutdown_before_episode_closes_and_reports_not_started
  forge_metrics_describe_real_data_flow
  four_strategies_schedule_dispatch_and_settle_independently
  leader_decision_has_no_catalog_io
  leader_timer_rewrites_manifests_before_expiry
  leader_timer_skips_manifest_rewrite_when_disabled
  promotion_notification_only_after_iceberg_commit
  property_less_table_is_compacted_after_the_default_interval
  report_preserves_later_commits_and_ignores_stale
  worker_backs_off_while_the_operator_database_is_unreachable
  worker_duration_includes_the_held_claim
  worker_malformed_known_payload_observes_one_refusal
  worker_pre_execution_cancellation_reports_durable_retry
  worker_prepared_fatal_closes_before_observation
  worker_prepared_recovery_observes_one_ownership_episode
  worker_reports_no_plan_dispatch_as_success
  worker_selects_current_iceberg_files
forge::snapshot_expiration (1)
  active_watermark_blocks_expiry_and_failed_cleanup_retries_exactly
```
