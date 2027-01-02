---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-ci-compilation
spec_revision: 2
requirements: [REQ-002, REQ-004, REQ-006, REQ-007]
depends_on: []
---

# Run the registry target through the real PR path

An isolated pg_analytics.rs edit must reach the ordinary server_registry
executable without workspace lint or unrelated integration binaries.
This first slice owns the shared execution boundary and its first consumer.
It needs only the existing Stage 2 plan.

## Ownership and limits

The [selector](../../../../.github/scripts/select-ci.py) knows the target.
[Linux dispatch](../../../../.github/workflows/lints-test.yml) passes lanes
and packages to ci_report.py. The family runner expands wyrd-testing and
adds a transport case. The check task invokes workspace Clippy.

Carry validated target, feature, prerequisite, environment and filter
associations through ci_plan.py, dispatch, actual mise commands, existing
reports and verify_required_jobs.py reconciliation. Reuse dev:journey,
its worker launch and database lifecycle. Keep common checks. Expose any
missing invocation or link evidence needed for the first real comparison
through existing owners. No separate planner, new reporting service or
change to other routes. Preserve broad behavior for unconverted combinations.

## Acceptance

1. **Local selection and refusal · REQ-002/006.** Use the shared selection
   lane with the existing analytics input alone and with neutral records.
   Require identical effective work, no SDK or image jobs and unchanged
   formatting, governance, workspace-hack and dependency checks. Exercise
   the actual job handoff. Reject invalid target associations and an empty
   focused set before Cargo. Otherwise a missing input could run all packages.
2. **Local execution · REQ-002/004/007.** Feed that selection through the
   same lane invocation as CI. Observe Clippy limited to wyrd-testing's
   server_registry test and the complete ordinary target once. Use
   `mise run dev:journey -- server_registry` through the selected owner or
   equivalent existing wiring. This requires repository Postgres, both
   migration paths and a real server worker. Validate the unembedded build
   against the suite and keep embedded setup if required.
   Compare case IDs with target discovery and module membership. Inspect
   Cargo arguments and link outputs for unrelated harness targets including
   server_transport. A warm cache alone could hide broad compilation.
   An empty required filter must fail. Credit this execution once.
3. **Reconciliation · REQ-006.** Reuse the selection lane's retained-plan
   and required-job tests. Cover changes to effective target selection
   under unchanged job names. A stale success must not carry across a
   different selection, run or candidate. Preserve valid partial reruns,
   record-only skips and rejection of absent, malformed or failed work.
4. **Selected CI · REQ-006/007.** Inspect the actual workflow plan and
   lane records for this infrastructure change. Preserve full dispatch and
   existing failure reporting. The scoped live PR belongs to integrated
   review after landing. Do not treat this broad PR as that proof.

Apply the [shared charter](README.md#shared-charter) and [design](../design/notes.md).
Rust file and Clippy caps apply only to Rust edits. No product changes.
