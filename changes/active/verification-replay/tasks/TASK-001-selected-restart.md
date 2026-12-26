---
id: TASK-001
kind: implementation
status: ready
spec: SPEC-verification-replay
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-009]
depends_on: []
---

# Resume the selected review answer in a fresh worker

Start with the [design's first result](../design/notes.md#first-working-result).
The [worker](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L527)
currently supplies the last visible snapshot. Keep the first writer, real
consumer and selection proof together. Use the existing Vala recording,
queue and claim boundaries. In-memory resources control availability and
lease outcomes. Production Vala makes every replay decision.

## Delivery order and shared checks

Land 001 on `main` before 002 extends the validated chain to the rest of
the graph and terminal decisions. Then 003 uses the complete fact inventory
to enforce worst-case admission across concurrent effects. These are separate
review risks (ownership, fidelity and capacity). All touch live state,
history and worker fixtures. Serialize those edits and shared Cargo builds.
Do not split out a codec, fixture framework or final test-only PR.

Across all three slices keep standalone work isolated from hosted activation.
Limit partial coverage to exercised in-memory consumers. Never silently omit
unsupported facts, accept incomplete state or expose unfinished replay to
hosted callers. Keep existing snapshot journeys working. No hosted schema,
new public API, benchmark or release work. Include the approved packet and
its referenced initiative and archive changes by the first slice if still
untracked on trunk. Recheck the actual base before delivery.

For each slice use [focused verification](../../../../TESTING.md#which-lane-do-i-run).
`mise run dev:test -- <package> '<nextest expression>'` runs locked library
tests and fails on zero matches. Use exact selectors when needed. Record
[execution evidence](../../../implementation-execution.md#execution-record)
in the numbered entries, linking shared results once. Apply affected format,
lint, dependency and generated-output checks. Reuse [runtime evidence](../../../completed/2026/verification-runtime.md)
for unchanged paths. For shared changes verify the affected hosted and
direct journeys via `mise run dev:journey -- server_verification '<filter>'`
or equivalent selected CI evidence on the candidate. Confirm the actual
cases ran. CI supplies supported-platform coverage. No broad local gate.

## Acceptance

1. **REQ-001, 005, 006 — First worker restart.** Extend the real
   `a_restart_resumes_a_dependent_graph_from_stored_values_alone` path with
   `answer = 1`. Select the recorded `review` answer, discard live state
   and supply only a claim, bytes and resources. Hide the tail, then show
   a sibling alone. Observe unavailable deferral, zero effects, no new
   spend, graph attempt, progress or terminal result. Restore visibility
   with approval and time remaining. Only `publish` runs next and
   `announce` has zero attempts. Check execution identity, elapsed deadline, spend and
   ordered outcome against uninterrupted work. Count actual calls at the
   provider and tool boundaries across workers using the existing
   [dispatch resources](../../../../crates/vala/vala-verify/src/dispatch/tests.rs#L262).
   The [worker fixture](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L68)
   records action starts and charges synthetic tool spend. Those counters
   alone cannot detect duplicate requests. A fabricated claim or a
   test-side replay decision cannot establish this.
2. **REQ-002, 003 — Recording.** Follow [RunState](../../../../crates/vala/vala-verify/src/state.rs#L348)
   through actual incremental writes. Activation requires acknowledged
   input. Verify revision zero and multi-frame candidates against independent
   canonical vectors for the [approved identity](../spec.md#from-a-live-graph-to-a-selected-continuation) across supported
   platforms. Check stable scoped frame identities, no lease secrets and
   rejection of changed scope, root, predecessor or content. Stall a write,
   observe a single frozen batch, continued independent work and coalescing.
   Required selection precedes retry, defer and park. Retain approval wakeups.
3. **REQ-004, 006 — Ownership.** Interrupt before acknowledgement, between
   acknowledgement and selection, and after selection. Require every frame
   acknowledged and the exact running, unexpired owner and predecessor for
   a one-revision advance. Drop append and selection replies separately.
   Compare retry bytes and identities, allow retry only at the authorized
   predecessor and stop on divergence. Race both reclaim orders with a
   healthy peer. After takeover a former owner observing its successor
   stops. Count one logical advance and no selected effect twice. A stored
   loser cannot become a predecessor. Unselected calls may repeat.
4. **REQ-005, 009 — Reader.** Exercise the shared history decoder at
   revision zero and multiple depths. Verify backwards to the exact input,
   fold once after clean completion and compare inspection with recovery.
   Accept reordered parts and exact duplicates, ignore siblings. Withhold
   an input or middle frame, fail after the final frame, interrupt under
   pressure, supply an unsupported version and conflict a selected copy.
   Even when all frames arrived before the stream failed, assert zero
   effects, advances, results and settlements before any successful retry.
   Check [each disposition](../spec.md#what-the-replacement-may-do), including
   final and expired claims, retained evidence, cancellation and isolation
   of healthy chains. Require the original chain after corruption. Discard
   partial buffers. Preserve the [hosted exhausted-claim behavior](../../../../crates/vala/vala-verify/src/claim.rs#L498).
5. **REQ-001 — Integration.** Inspect the resolved normal and isolated
   evaluation/history dependency graphs and actual worker call path.
   Preserve build isolation, static dispatch and boundary costs. Check
   changed waits and absence of added external reads. Cover hosted checkpoint
   compatibility with `batched_checkpoints_recover_exactly_the_accepted_batch`
   and `direct_execution_judges_inline_without_enqueueing` for shared paths. Confirm this merged worker
   result before extending coverage.
