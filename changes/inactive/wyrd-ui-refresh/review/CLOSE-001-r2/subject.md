# CLOSE-001 r2 remediation review subject

- Candidate worktree: `/home/thorrester/Documents/GitHub/wyrd-worktrees/wyrd-ui-refresh-CLOSE-001-contracts`; branch `close001/r1`.
- Change base: `b857207b502a463b5b922ea3687e615afa54c75b`.
- Prior reviewed candidate (r1): `aa3d20f1e16fa4d2d17180d602222824530a9ea3` (ancestor of candidate; `wyrd-ui-refresh-CLOSE-001` remains unmodified).
- Candidate HEAD (r2): `8539a11e8778b3f35e94d1d7cbe188b7a052da39`; initial working tree clean.
- Remediation range: `git diff aa3d20f1e 8539a11e8` (7 commits, 15 files, +868 / -90).
- Cumulative range: `git diff b857207b5...8539a11e8` (192 files).
- Approved contract: supplied main-worktree `changes/active/wyrd-ui-refresh/spec.md`, `SPEC-wyrd-ui-refresh` revision 6, approved.
- Original task: `changes/active/wyrd-ui-refresh/tasks/CLOSE-001-server-storage-foundations.md` (main worktree).
- Remediation task & recorded evidence: `changes/active/wyrd-ui-refresh/review/CLOSE-001-r1/CLOSE-001-R1-foundation-corrections.md` and `r1-proof-commands.txt` (uncommitted in main worktree).
- Prior review artifacts: `changes/active/wyrd-ui-refresh/review/CLOSE-001-r1/{verdict.md,findings-validation.md,subject.md,task-review-*.md}`.
- Writes restricted to `changes/active/wyrd-ui-refresh/review/CLOSE-001-r2/`; no candidate/source edits or mutating verification commands.

## Remediation commits (`aa3d20f1e..8539a11e8`)

- `b83821758e` Align the Gateway unpriced-call rule with report-only budgets (FIND-5)
- `28836a1521` Keep queued verification inputs out of the pull request history lane (FIND-4)
- `223bbcd486` Read tenant policy sections at one revision (FIND-1)
- `6764cfa141` Bound the direct execution policy admission by its arrival deadline (FIND-2)
- `811761a0aa` Delete server-produced standalone Files by their recorded UploadId (FIND-3)
- `7fc48df673` Pin the policy read statement budgets and revision read plan (FIND-1)
- `8539a11e87` Prove queued verification inputs stay off the pull request history lane (FIND-4)

## Navigation map (remediation diff)

- **FIND-CLOSE-001-1 (Coherent policy reads):** `crates/wyrd/wyrd-server/src/components/tenant_policy/routes.rs`, `crates/wyrd/wyrd-sql/src/queries/tenant_policies.rs`; tests in `crates/wyrd/wyrd-server/tests/integration/platform_admin_e2e/tenant_policy.rs` (`policy_reads_return_one_revision_while_retention_changes`, `policy_reads_cost_fixed_statements_however_many_rules`) and `wyrd-sql` (`cache_read_and_claim_use_their_indexes`).
- **FIND-CLOSE-001-2 (Direct-execution deadline):** `crates/wyrd/wyrd-server/src/components/verification/service.rs`, `crates/wyrd/wyrd-server/src/components/tenant_policy/mod.rs` (`forget_for_test`); test in `crates/wyrd/wyrd-server/tests/integration/pg_verification_routes.rs` (`direct_execution_waits_end_at_the_arrival_deadline`).
- **FIND-CLOSE-001-3 (Server-produced File deletion):** `crates/wyrd/wyrd-storage/src/service.rs` (`delete_file` `produced` resolver), `crates/wyrd/wyrd-server/src/components/storage/inventory.rs` (`ObjectInventory::produced_file`), `crates/wyrd/wyrd-server/src/components/storage/routes.rs`; tests in `crates/wyrd/wyrd-server/tests/integration/pg_durable_verifier_work.rs` (`server_produced_files_are_reclaimed_by_explicit_deletion`) and `pg_card_declaration_route.rs`.
- **FIND-CLOSE-001-4 (Outbox lane isolation):** `crates/wyrd/wyrd-server/src/scribe_outbox.rs` (`lane()`, `queued_inputs_stay_off_the_history_lane`), `crates/wyrd/wyrd-server/src/verification/submissions.rs` (`pub(crate)` test helper); integration test in `crates/wyrd/wyrd-server/tests/integration/pg_github_pull_requests.rs` (`held_review_history_never_holds_back_verification`).
- **FIND-CLOSE-001-5 (Gateway authority):** `architecture/wyrd-design.md`.
- **FIND-CLOSE-001-6 (Execution proof & gates):** `CLOSE-001-R1-foundation-corrections.md` closure table, `r1-proof-commands.txt`, and `ui:check` failure at `crates/wyrd/wyrd-server/wyrd-ui/.../VerificationExecution.svelte:358` (reported as CLOSE-002-owned by maintainer decision).

## Reviewer assignment

- `ponytail-rev` (fresh independent validator): checks closure of FIND-CLOSE-001-1 through FIND-CLOSE-001-6, inspects the remediation diff (`aa3d20f1e..8539a11e8`) and affected callers/consumers/invariants/tests, verifies carried-forward acceptance evidence, and writes `changes/active/wyrd-ui-refresh/review/CLOSE-001-r2/findings-validation.md`.
- No additional discovery or specialist reviewers were launched up front: per `wyrd-task-review` Remediation rules, this 7-commit remediation diff is strictly bounded to the 6 prior validated findings without new subsystems, wire contracts, migrations, or UI edits. If `ponytail-rev` identifies any new blocking finding or unresolved gap, a separate fresh focused validator will check it before retention.

## Input fingerprints

| Input | SHA-256 |
|---|---|
| `changes/active/wyrd-ui-refresh/spec.md` | `97cb7adad4843dd57aaf5ad1675fea25299e0973c9bf0d3ca3691e4126761d86` |
| `changes/active/wyrd-ui-refresh/review/CLOSE-001-r1/CLOSE-001-R1-foundation-corrections.md` | `a4ef60e4c5cfd20f7de18ab6d8347f242b8de3151f2739c7916b1251db6d9ed4` |
| `changes/active/wyrd-ui-refresh/review/CLOSE-001-r1/r1-proof-commands.txt` | `12fdf540b865f17316790a664bec218b1c6356f110f58b25ea7a67633cd66671` |
