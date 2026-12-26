---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-verification-replay
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009]
depends_on: [TASK-002]
---

# Bound queued effects and recovery through drain

Use the [complete facts and terminal values](TASK-002-graph-and-terminal.md)
to enforce the [approved limits](../spec.md#resource-limits) before effects
and across restart. Follow the [design](../design/notes.md) and
[shared verification scope](TASK-001-selected-restart.md#delivery-order-and-shared-checks).
Existing spend and output charges alone cannot establish encoded growth or
reserve closure. Use the existing evaluator dispatch, RunState, history
and shared memory owners. No new capacity service, physical cleanup,
hosted activation or performance sweep.

## Acceptance

1. **REQ-002, 008 — Growth and fit.** Compare actual selected bytes and
   logical facts at increasing depths with one large early value followed
   by small updates, flushed separately and coalesced. Account for the
   input, distinct additions, framing and final-only data. Repeated old
   payloads or grouping-dependent event counts fail. Check exact ordinary
   and total limits and one byte or event over each, including bounded
   File descriptors. Refuse impossible plans before activation.
2. **REQ-006, 007, 008 — Concurrent admission.** At the real effect boundary
   hold one admitted effect open while another fits alone but both exceed
   capacity. Exercise bytes and events independently. Observe no unauthorized
   dispatch, including when an outcome lacks a safe maximum. Follow charges
   through pending, frozen and selected states and restart without loss or
   double counting. When the held effect finishes below its maximum, admit
   work that fits only after the unused reservation is released. At permanent exhaustion stop effects and select a
   recoverable failure within the closure reserve at full ordinary capacity.
   Temporary pressure defers without spending an attempt or consuming closure.
3. **REQ-005, 009 — Memory.** Stream an in-limit chain with enough duplicates
   and losing candidates to exceed 32 MiB of physical input. Compare next
   action and invocation count with the clean chain. Observe actual shared
   charges and high-water bytes for retained frames, decoder, directories
   and transient buffers as loser volume grows. No retained loser collection
   or extra selected copies. Force pressure, cancellation and drain. Check
   partial state cannot dispatch, charges remain until outstanding work ends
   and return to baseline. Reuse the existing state charge assertions where
   they cover these lifetimes.
4. **REQ-001, 002, 005–009 — Combined worker proof.** On the combined
   candidate confirm the real hidden-answer restart and terminal recovery
   under the final accounting rules. Verify direct calls and hosted snapshot
   consumers remain unchanged at affected seams. Use focused Vala tests
   locally and applicable selected CI or integrated journey results once.
   Reuse valid 001–002 results for untouched branches. Report gaps against
   the full approved revision at final change review on `main`.
