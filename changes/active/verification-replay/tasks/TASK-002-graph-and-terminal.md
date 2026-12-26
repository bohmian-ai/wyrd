---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-replay
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-005, REQ-006, REQ-007]
depends_on: [TASK-001]
---

# Recover the remaining graph decisions and exact terminal detail

Use the [merged worker and shared checks](TASK-001-selected-restart.md#delivery-order-and-shared-checks).
Extend its selected history across the [reconstruction inventory](../../../inactive/verification-engine/design/reconstruction.md#what-must-survive).
The [design](../design/notes.md) requires both next-work equivalence and
historical fidelity. The existing [outcome helper](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L479)
normalizes durations and approval IDs. It cannot establish exact restoration.
Keep the same evaluator, history decoder and claim lifecycle. Queue publication,
hosted result delivery changes and new inspection endpoints are excluded.

## Acceptance

1. **REQ-002, 005, 006 — Scheduling.** From actual mutations through
   [Checkpoints](../../../../crates/vala/vala-verify/src/state.rs#L884)
   recover released and reused attempt occurrences, interrupted spend,
   settlements and sources, frozen fanout, speculative disposition and
   routing. Compare next runnable work, remaining limits and order after
   folding with uninterrupted evaluation. Vary flush grouping so a release
   followed by reuse cannot disappear. Reuse evaluation checkpoint tests
   for readiness rules. Exercise the changed continuation through the worker.
2. **REQ-002, 006 — Suspended and external work.** Restore waits and explicit
   clears, approval occurrences and evidence IDs, ordered Agent turns and
   compaction replacements. Verify no repeated turn, resurrected wait or
   lost wakeup. Preserve evidence and File barriers. Recover tool receipts
   with original producer, order, lineage, charges and exact File identity.
   Drive a selected publication through a fresh worker. Verify the original
   receipt, zero repeated external calls or File writes, and rejection of
   changed arguments and same-digest substitutes. Extend the [state tests](../../../../crates/vala/vala-verify/src/state/tests.rs)
   across stored bytes. Check restored authority cannot widen and a revoked
   source blocks a new protected call with zero upstream requests while
   the selected receipt remains intact. Reuse existing
   Agent and hosted checks for unchanged policy.
3. **REQ-002, 005, 007 — Terminal recovery.** Stop after actual terminal
   selection before settlement. With expired time and exhausted attempts
   recover the original decision without evaluation, provider calls or
   rebuilding from a mutable plan. Compare original and recovered values
   for the same execution without normalization, including result ID, times,
   order, skipped items, captured outputs, approval IDs, citations,
   provenance, nulls and omissions. Check a sanitized no-result failure
   produces no judgment. Inspection and recovery must agree.
4. **REQ-001, 007 — Settlement.** Stall terminal persistence. Observe
   compute released at graph exit, renewal and claim capacity through
   selection and fenced settlement, and no stale settlement after lease
   loss. When cancellation or revocation wins during the stall, a late
   success must remain suppressed. Reuse unchanged runtime evidence for
   that guarantee. Extend [claim tests](../../../../crates/vala/vala-verify/src/claim/tests.rs)
   at the changed boundary. Retain the hosted result acknowledgement
   behavior. Use affected hosted Agent, publication and direct journeys
   where shared code changed. Reuse 001 selection proof unless invalidated.
