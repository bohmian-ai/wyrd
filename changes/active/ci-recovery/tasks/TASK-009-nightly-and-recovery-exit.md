---
id: TASK-009
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-002, REQ-003, REQ-004, REQ-005]
depends_on: [TASK-002, TASK-003, TASK-004, TASK-006, TASK-007, TASK-008, TASK-010]
---

# Recommission nightly and demonstrate recovery on main

Use the merged timing and [case reporting](TASK-010-case-evidence.md)
from TASK-002 and TASK-010, the Oracle and SQL repairs from TASK-003 and
TASK-004, workflow evidence from TASK-006 and TASK-007, and the confirmed
retirement from TASK-008.

This final slice records [integrated recovery](../design/notes.md#recommission-nightly-and-close-recovery)
in the existing [roadmap](../../../initiatives/test-gate-runtime/roadmap.md#1-recovery).
The operational action requires separate authorization. Estimate under
100 handwritten lines. Keep later throughput targets and branch settings
out of this decision.

## Acceptance

1. **Confirm normal PR CI (REQ-002, REQ-003, REQ-005).** Match passing PR evidence
   to the landed repairs and tested revisions. Use the full run selected
   by recovery edits for successful full dispatch, SDK platforms and
   image journeys. Before activation, compare collected and executed PR
   cases with TASK-010's expected identities in each environment, including
   the standalone UI suite. Missing, skipped or substituted required cases
   block activation. A scoped pass cannot substitute. Reuse equivalent
   evidence and recheck only invalidated inputs. Never rely on the
   temporary exception to count a red result as passing.
2. **Activate only when authorized (REQ-005).** After normal PR success,
   check [nightly](../../../../.github/workflows/nightly.yml) state.
   Obtain explicit maintainer authorization before re-enabling it.
   Observe a scheduled or authorized manual run on identified `main`.
   Verify every full gate shard and the separate Postgres contract,
   concurrency and inventory checks actually pass. No authority means
   activation waits. Failure, cancellation or incomplete work leaves
   recovery open.
3. **Reconcile outcomes (REQ-003, REQ-004, REQ-005).** Reuse the PR
   comparison from step 1. Compare nightly collection and execution with
   TASK-010's expectations for the nightly lanes. Check both comparisons
   by surface, package, target, case and environment against required
   journeys and lane ownership. Account for reviewed changes, Oracle and
   prerequisite evidence. Unresolved identities, required skips or omissions
   invalidate acceptance even under a green summary.
   Match each case report to its timing record by run, tested SHA, job
   and attempt. Check final elapsed time and runner minutes against
   completed job timestamps, including cleanup and every attempt. Keep
   scoped results separate. A complete run over an hour can prove recovery.
   Link passing runs, tested SHAs, coverage comparison and cost evidence
   in the roadmap. Confirm the integrated result on `main` and end the
   recovery exception. Leave packet retirement to final change review.
