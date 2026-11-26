---
id: TASK-007-R2
kind: remediation
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent_task: TASK-007
remediates: [FIND-TASK-007-6]
---

# Validate profile retention on maintenance deployments

An operator must receive a configuration error for an invalid query-profile retention horizon before a maintenance-only server can start Forge. Keep the configured read and physical retention behavior already delivered by TASK-007; this correction completes the existing validation boundary.

Original task: changes/active/wyrd-ui-refresh/tasks/TASK-007-query.md. Reviewed candidate: 14cb5ff8ad93d5b3d40541368c272703b47af96a. Cumulative base: ec991935ae2b116fa841de86e53fb09526eb4f54. Prior candidate: 1e377e7a122854d28e9b36ad6c892b3c89adaeb8. Finding definition and independent validation: findings-validation.md, FIND-TASK-007-6.

## Diagnosed gap and correction boundary

The new retention check is inside AppSettings validation's serves_api branch. DeploymentRole::BifrostMaintenance skips that branch even though boot passes query_profile_retention_days to ForgeConfig.query_profile_horizon. Zero reaches the PostgreSQL cutoff calculation and makes every completed profile day eligible for removal. The advertised 36500-day cap is also skipped. This violates the existing configured-retention boundary under REQ-026/031, the shared-horizon ruling, and architecture/operations/deployment-and-release.md configuration authority.

Correct the existing configuration owner in crates/wyrd/wyrd-server/src/config.rs so every target consuming this setting rejects values outside the existing 1..=36500-day range before Forge starts. Reuse the existing horizon validation mechanism. Preserve maintenance-only exemptions for unrelated API settings; do not solve this by enabling all API validation on maintenance.

Affected consumers are configuration loading, maintenance boot and Forge's deployment-owned query_profiles declaration. Preserve the seven-day default, valid overrides, test-support boot ordering, expiration-view reporting, query success under recording loss, immediate/retained profile authorization, and existing metadata-only expiration. No new policy, coordination, state, migration, dependency, public contract or generic framework is requested. Do not reopen FIND-TASK-007-1..5 or TASK-003 S03b.

## Observable closure

1. FIND-TASK-007-6 / REQ-026/031: use the existing valid peer-mode maintenance configuration fixture. With profile retention zero or 36501 days, configuration validation fails before maintenance starts. Assert the owning configuration error and setting; a later SQL failure is insufficient.
2. The same supported maintenance configuration accepts retention 1 and 36500 days. Default seven days and an ordinary valid override remain accepted.
3. Preserve the existing maintenance-only test proving unrelated API settings remain exempt. Preserve the existing Combined-target bounds test and resolve_forge_config coverage.
4. Carry forward partition_expiry::query_history_expires_after_the_configured_window if its relevant implementation and fixture inputs remain unchanged. If the correction changes boot/Forge propagation, rerun that exact real-server journey to prove the configured ten-day view and physical cutoff still agree.

## Focused verification

Use inline configuration unit tests at the existing owner for the target-specific validation cases; they require no Postgres. Record the actual new test names and run them through exact nextest selectors: mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=<actual full test name>)'. Related exact selectors may share one invocation. Also select the existing affected configuration and resolve tests exactly after confirming their names.

If runtime propagation changes, use the repository Postgres wrapper and existing Forge journey: mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test forge -P journey --run-ignored=all -E 'test(=partition_expiry::query_history_expires_after_the_configured_window)'".

Run required format/lint and diff whitespace checks. Keep Cargo commands sequential with CARGO_BUILD_JOBS=8. No broad gate, benchmark, full journey suite, new browser test or production churn is needed for a configuration-only fix. Review reruns were blocked by Docker permissions and pnpm setup; these limits are not behavioral failures. Return an immutable candidate with execution evidence for focused closure review; do not commit or push without caller authorization.

Existing focused configuration selection, confirmed from the reviewed source: mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=config::tests::query_profile_retention_defaults_overrides_and_validates) | test(=config::tests::maintenance_validation_ignores_api_only_settings)'. Extend these tests or add focused owner tests; include any new actual full names in the execution record and exact selection.
