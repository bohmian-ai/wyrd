---
id: TASK-016
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-03, REQ-04, REQ-05, REQ-06]
depends_on: [TASK-001, TASK-006]
---

# Reduce Vala and Bifrost cases without losing feature-specific proof

Use TASK-001's corrected Oracle discovery and TASK-006's surviving Vala checks. Review the 199 `expanded` rows under `crates/vala/` in the [ledger](../../../initiatives/test-gate-runtime/research/reduction-candidates.csv). The [audit](../../../initiatives/test-gate-runtime/research/reduction.md#what-earns-a-cut) estimates eight whole removals and 287 consolidations. Keep `wyrd-testing` server journeys separate.

## Acceptance

1. **Maintainer removes overlaps only where the stronger assertion runs (REQ-05).** Compare the proposed deletion groups in ingest memtables, Oracle Gate and admission, storage resources and tables, and `vala-sql/src/lib.rs`. Keep exact invalid-plan errors for both resource snapshots. An immediate one-row check cannot establish an inactivity timer. Keep genuine authorization, capacity and queue-release behavior. Explain vacuous cases and retain any disputed coverage. Do not change SQL artifacts or delete a working repository boundary check.
2. **Engine caller exercises distinct inputs (REQ-06).** Use the remaining ledger rows, starting with `bifrost-execution/src/attempt.rs` and `vala-verify/src/assertion.rs`. Retain original and sibling task contexts, independent cancellation and the exact full and redacted outcomes. Keep borrowed hashes distinct. For data-plane rows preserve real publication, cleanup, retry and resource boundaries. Reject combinations that change the effect of cold state, concurrency, faults, memory floors, timing or telemetry.
3. **Maintainer checks discovery (REQ-03, REQ-04).** For each accepted consolidation family, show a broken observable fails the surviving assertion at the original tier. For example, cancelling one sibling must expose accidental cancellation of the other. Match retained and replaced cases against both Vala family and focused Bifrost execution, including the integration target and ignored policy. Count actual removals and retained cases separately. A case collected only when manually adding an absent feature does not establish gate coverage.

Use `mise run test:vala`, `mise run test:bifrost:gate` and `mise run verify:bifrost` for the affected environments. Run `mise run fmt:check`, `mise run lints` and `mise run check:tenant-isolation`. Preserve the distinct scheduled qualification scope.
