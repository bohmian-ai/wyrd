# Resume queued verification from the exact selected history

Status: finalized

The maintainer agreed to the scope and acceptance boundaries for
[change 2](../../../initiatives/verification-engine/roadmap.md#delivery-order).
A fresh Vala engine must continue from a claim, recorded bytes and supplied
resources without repeating selected work. Prove this with the existing
worker and in-memory resources. Hosted workers keep their current checkpoint
protocol until `verification-storage`.

## Decisions already made

The [reference investigation](../../../inactive/verification-engine/design/research.md#one-operation-through-each-system)
compared Restate's recorded actions, TigerBeetle's distinction between
preparation and commitment, and Temporal's selection of valid history
before cleanup. Wyrd already chose its owners. Scribe acknowledges custody
of bytes. The queue selects one continuation. Vala validates and restores
that selection. A provider call made before selection can still repeat.

Follow [progress and settlement](../../../../architecture/wyrd-design.md#verification-progress-and-settlement),
[recovery and resource limits](../../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery)
and the [initiative decisions](../../../initiatives/verification-engine/design.md#decision-record).
Reuse the [reconstruction inventory](../../../inactive/verification-engine/design/reconstruction.md#what-must-survive)
for the facts that affect subsequent work or inspection. The earlier
[eight-task plan](../../../inactive/verification-engine/acceptance.md) is retired.

## First working result

The [existing worker journey](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L527)
submits `answer = 1`. The Agent completes `review` and the worker stops before
parking commits. With approval supplied on restart, only `publish` runs.
Those two calls exhaust the Agent budget, so `announce` fails with zero
attempts. The journey already compares calls, spend and ordered outcome
against uninterrupted execution.

Today the [in-memory claim](../../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L305)
returns the last visible checkpoint. [Recovery](../../../../crates/vala/vala-verify/src/claim.rs#L735)
passes it to [the snapshot decoder](../../../../crates/vala/vala-verify-history/src/lib.rs#L21).
An older, valid snapshot succeeds, bypassing the worker's existing
[deferral path](../../../../crates/vala/vala-verify/src/claim.rs#L446).

Extend that journey so the queue's selection and the bytes visible to a
replacement can differ. Revision 8 is illustrative. The worker must earn
the selection by recording the real answer before its live state is discarded.

| What the fresh worker sees | What must happen |
|---|---|
| The claim selects 8, but only 1–7 or a sibling 8 is readable | Defer with `execution_state_unavailable`. No provider call, graph attempt, new spend or settlement. Keep the original deadline, including on the last claim. |
| The exact chain becomes readable with approval granted and time remaining | Resume at `publish`. Compare the complete call sequence, remaining budgets, execution identity and ordered output with uninterrupted work. |
| A selected terminal decision is recovered after expiry or exhaustion | Restore its original result identity, timing, evidence and ordered detail without rejudging or calling a provider. |

## How the existing engine carries the change

- **Record once.** [RunState](../../../../crates/vala/vala-verify/src/state.rs#L348)
  already coalesces changes behind one write, but copies the accumulated
  state into each checkpoint. Keep its live mutations and flush barriers.
  Capture new facts where those mutations occur. Selecting full snapshots
  would still rewrite early values. Comparing consecutive snapshots would
  still traverse old state and could miss a release followed by reuse.
- **Separate recording from selection.** Use the existing
  [recording and queue contracts](../../../../crates/vala/vala-verify/src/engine.rs#L172)
  to exercise append, acknowledgement and conditional selection separately.
  Only the current owner can advance the exact predecessor. Retry uncertain
  appends identically and reconcile unknown selection against ownership and
  the pair. An acknowledged losing write must never change the next action.
- **Recover before effects.** The claim supplies the trusted revision and
  digest, original time budget and execution scope. History validates the
  [canonical identity and frames](../../../inactive/verification-engine/spec.md#persistent-contracts)
  backwards to the pinned input, then folds the selected facts forward once
  after clean stream completion. Revision zero requires its exact input.
  The adapter supplies bytes. Recovery and inspection share the decoder.
  Feed restored state to the [existing claim decision](../../../../crates/vala/vala-verify/src/claim.rs#L694).
  Keep the evaluator responsible for readiness and the next action.

Use the same production Vala logic for the standalone path and later hosted
activation. Keep the in-memory adapters responsible only for resources and
IO behavior. Avoid a second graph runner, a test-only replay algorithm or
a production format switch. Leave private Rust types and signatures open.

## What would disprove the design

- Interrupt before acknowledgement, after acknowledgement but before
  selection, and after selection. Count actual calls across restart.
  Unselected work may repeat. Selected work must never repeat. Exercise
  stale ownership, lost replies and independent healthy claims.
- Check canonical vectors, duplicate and reordered frames, missing parts,
  wrong scope and a conflicting selected copy. Defer unsupported versions as
  `execution_state_incompatible`. Discard partial reads on pressure or query
  failure. Confirmed corruption blocks dispatch until the original chain is
  recovered. Preserve cancellation and evidence throughout.
- Compare released and reused attempts, routing and frozen fanout, approval
  waits and clears, compacted Agent turns, tool receipts, exact private File
  associations and final-only output against the inventory. A matching
  verdict can conceal altered citations, spend or skipped items.
- Vary depth and flush grouping after one large early value. Only new facts
  and framing may add selected bytes. Check exact fit and one byte or event
  over the 32 MiB and 50,000-event limits, including the 64 KiB and one-event
  closure reserve. Charge pending, frozen and selected data once before
  effects. Bound and account for actual live buffers through drain, including
  duplicates. Physical scan volume can exceed the selected history limit.

## Integration and acceptance

Keep direct calls free of recovery work and hosted cumulative checkpoints
readable at every merge. Reuse [runtime evidence](../../../completed/2026/verification-runtime.md)
for unchanged paths. Exercise shared changes at their affected consumers.
No new public surface, PostgreSQL migration, Bifrost registration, hosted
cutover, queue deletion or throughput work belongs here.

Standalone proof establishes engine behavior. Real transaction fencing,
Scribe visibility and cross-reader agreement require the later storage
cutover. No production activation or release follows from replay acceptance.
Recovery time, bytes read and peak memory remain unmeasured under the
[initiative benchmark policy](../../../initiatives/verification-engine/design.md#required-benchmarks).
