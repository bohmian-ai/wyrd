# Verification storage review

## Task readiness

**REVISE_TASKS** for [approved revision 1](spec.md) and the six proposed
tasks, independently reviewed against `origin/main` at `ee75aa7a2`.
Reviewed Git blob prefixes in task order were `29b4dfb53`, `5501d04b9`,
`02c8c1ba9`, `21a811309`, `fbb948cc1` and `614d92339`.
The spec remains approved. No implementation candidate or test run was assessed.

### Open findings

1. **Group admission depends on source selection.** [002](tasks/TASK-002-admission-and-limits.md)
   item 1 requires the real group trigger before 004 supplies projections.
   The [scheduler](../../../crates/wyrd/wyrd-server-verification/src/scheduler.rs#L790-L795)
   calls [GroupPoller](../../../crates/wyrd/wyrd-server-verification/src/groups.rs#L153-L248)
   before preparing admission. Keep shared admission in 002. Move the real
   group trigger, generation, rollback and activation proof to
   [005](tasks/TASK-005-consumer-selection.md) item 1 with source selection.
2. **Browser traffic needs a browser probe.** Keep server statement and
   plan checks in 005 item 3. [pg_verify_search](../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verify_search.rs#L99-L124)
   issues individual requests and cannot detect extra or serialized SPA
   requests. Assign warm and cold counts, parallelism and facet behavior
   to [006](tasks/TASK-006-activate-storage.md) using the existing
   [Chromium journey](../../../crates/wyrd/wyrd-server/wyrd-ui/tests/board.integration.test.ts#L1357-L1400)
   through `mise run test:board:ui`. Extend missing observations there.

The remaining dependency chain is feasible. Include the [approval queries](../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/approvals.rs#L19-L34)
in 001's isolated rename so the restart can actually reach approval.
Keep production migration discovery unchanged until 006.
