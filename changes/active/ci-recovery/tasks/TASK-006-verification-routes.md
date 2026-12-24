---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-002, REQ-003]
depends_on: [TASK-001]
---

# Reconcile PR, push and nightly verification routes

Use TASK-001's working installs to follow [actual events](../design/notes.md#reconcile-the-eight-workflows)
through [detection](../../../../.github/scripts/detect-changes.sh),
[selection](../../../../.github/scripts/select-ci.py) and the consuming jobs.
Repair only demonstrated mismatches in existing routes and lanes. Keep
broad fallbacks, runner limits and the current division of work.
Selection redesign and narrowing are out of scope. Estimate 200–500
handwritten lines.

## Acceptance

1. **Check routing (REQ-002).** Run `mise run check:ci-selection`. Use
   current workspace inputs and [lane ownership](../../../../TESTING.md#which-lane-do-i-run)
   to verify a scoped change and a global change. Follow changed paths
   through package filters to actual targets, features, services and
   commands. Compare [PR and push](../../../../.github/workflows/lints-test.yml)
   job results with their events and tested SHAs. Use prior equivalent
   push evidence or confirm the landed push on `main`. Preserve the event's
   SDK OS and Python combinations, docs and UI checks.
2. **Check images (REQ-002).** Trace the full PR's Debian amd64 and
   arm64 builds and the Rocky amd64 bundle through its artifact handoff.
   Check both startup modes and the container identity journey use each
   exact built image ID. A bundle or build alone proves neither journey.
3. **Check shared coverage (REQ-002, REQ-003).** Compare the full PR
   and [nightly](../../../../.github/workflows/nightly.yml) plans against
   the [mise gate](../../../../mise.toml#L2313). Account for each shard,
   including TypeScript and Rust journeys sharing a worker. Verify the
   nightly-only Postgres tasks remain wired and use the existing contract,
   concurrency and inventory checks for affected wiring. Leave activation
   to TASK-009.
4. **Reject missing work (REQ-003).** Trace empty selections and missing
   prerequisites to their distinct owners. Reuse evidence once per shared
   check, including [storage setup](../../../../mise.toml#L1418) across
   its emulator callers. Where proof is missing, exercise the affected
   selection with no matches or its required service unavailable. Check
   for successful returns before fixture startup. The owning lane must
   fail while intentionally unselected work stays out. Compare
   actual results with expectations even if [aggregation](../../../../.github/scripts/verify-required-jobs.sh)
   accepts a skip. Lost coverage or missing proof of this repair blocks
   merge. For an unrelated omission, link the matching base failure or
   show the same cause in base source or configuration if startup stopped
   earlier. Identify the owner and leave unreached work unverified under
   the [temporary policy](../../../initiatives/test-gate-runtime/design.md#temporary-ci-recovery-policy).
   Reuse Oracle and SQL results from TASK-003 and TASK-004 when available.
   Give TASK-008 the successful build and family results. TASK-009 checks
   integrated coverage against the recovered run records.
