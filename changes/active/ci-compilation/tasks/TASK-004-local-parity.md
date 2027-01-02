---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-ci-compilation
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-006]
depends_on: [TASK-001]
---

# Inspect and run the CI selection locally

A contributor supplies a base and candidate, sees what CI requires and
executes the supported subset with an honest account of remaining work.
001 provides the shared execution contract. This command must also work
with existing broad selections while other routes are being converted.

## Ownership and limits

Add the missing local entry point to [mise](../../../../mise.toml).
Reuse [detection](../../../../.github/scripts/detect-changes.sh), the
selector, ci_plan.py and the lane owners already used in CI. Preserve
verified event handling in CI. Use actual candidate inputs and disclose
unrepresented working changes. Preserve the user's checkout.

Document the comparison, inspection, execution and focused edit loop in
[TESTING.md](../../../../TESTING.md). Keep dev:check, dev:lint, dev:test,
dev:journey and capability lanes usable independently. A local command
does not authorize cloud work, release, publication or Git operations
that change the user's branch. No second selector or CI service.

## Acceptance

1. **Local comparison · REQ-001/006.** Exercise the new entry point
   against an actual base and verified merge with a different branch tip.
   Compare changed paths, reasons, jobs, targets, features, environments
   and filters with the CI selection on that tree. Inspection must not
   launch checks. Use the existing Git comparison cases in the shared
   selection lane for merge-specific inputs and unrelated trunk edits.
   A tip diff masquerading as the merge would misroute work.
2. **Input integrity · REQ-001.** Include an unrepresented working edit.
   Require a visible discrepancy and no credit for a different candidate.
   An unavailable revision must not produce an empty success. Preserve
   legitimate neutral-record selection. Check the actual checkout and
   the revision whose work ran, not just printed labels.
3. **Local run · REQ-001/002.** Use a focused selection through the new
   command and inspect the real lane starts and result. Credit the first
   covering run of 001's registry path if invoked through this command.
   The local result must report outstanding hosted or platform obligations
   on a selection that contains them. Exercise a missing required local
   prerequisite and a failing selected check. Neither may be reported
   as a hosted skip or hidden by another success.
4. **Selected CI and integration · REQ-001/006.** Include the local
   orchestration checks in check:ci-selection without booting real
   product services in that self-test lane. Keep the real consumer proof
   above separate. Reuse existing CI detection and rerun checks.
   Integrated review compares both qualifying live PRs once the other
   routes and shared preparation have landed.

Apply the [shared charter](README.md#shared-charter) and [design](../design/notes.md).
Rust file and Clippy caps apply only to Rust edits. No product changes.
