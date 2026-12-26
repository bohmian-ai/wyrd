---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-01, VE-04, VE-07, VE-08, VE-11, VE-12, VE-20, VE-21, VE-22, VE-25, VE-27, VE-28, VE-29]
depends_on: [TASK-002]
---

# Record new facts once and return direct judgments under pressure

[Run only affected checks](../acceptance.md#task-verification-scope) for the codec, resource limits, affected storage writers and direct verification.

Consume 002’s evaluator, recording adapter and standalone host. Build one
codec for execution and inspection. Drive selected replay in
memory here. 004 supplies the real queue fences. Follow the [inventory](../design/reconstruction.md)
and [physical layout](../design/notes.md#2-physical-layout).

## 1. Rebuild an execution from bytes · VE-07, 08, 11, 12, 22, 27

In `vala-verify-history` freeze a versioned, length-delimited lossless
encoding with independently calculated vectors. Bind tenant and execution,
pin the original plan, scope, identity, declarations or selector, routes
and activation in a distinct root domain. Freeze one UTC admission time
to PostgreSQL microseconds **before** hashing or staging. Bind scoped
progress to revision, predecessor, root, ordered item tags, count and
contents. Hash with SHA-256 before splitting. Carry full digest, count
and ordinal on every part. Derive stable scoped transport identities
including part identity, independent of outbox regrouping. Exclude secrets.
Distinguish direct records and independent delivery from graph batches.

### Recover from a selected pair

Implement the [streaming reader](../design/notes.md#7-reconstruction)
in `vala-verify-history`. Start with each trusted anchor. Within a
revision accept only the expected full digest. Assemble parts by ordinal
across batches. Compare repeated parts before releasing them. At the
revision boundary verify count, scope, canonical bytes and predecessor.
Continue to the exact admitted root. Reject a skipped selected revision
or conflicting copy. Keep no directory of losing branches. Fold the
selected bytes forward once after the read succeeds.

- Restore producer occurrences including reuse after release, spend, tool
  receipts, call ID and argument digest, exact File associations, lineage,
  settlements and sources, routing, speculative decisions, frozen fanout,
  approval occurrences, waits and clears, accepted evidence IDs, ordered
  turns and compact replacements.
- Preserve ordered settlement references with final-only fields or inline
  items lacking settlements. Include skipped checks, captured outputs,
  added citation originals, result ID, times, verdict and sanitized failures.
  Compare the original encoded outcome without rejudging or loading a plan.

Use the same hand-derived input and multi-entry vectors for encoding
and reconstruction across supported platforms. Include null versus
missing, exact numeric values, a timestamp frozen to microseconds and
a split frame. Reorder frames and duplicate a part without changing
the outcome. Vary only the invalid input for each distinct response.

| Input to the decoder | Required observation |
|---|---|
| Missing selected part or sibling alone | Defer with `execution_state_unavailable`. |
| Unknown format | Defer with `execution_state_incompatible`. |
| Changed byte, wrong scope or broken predecessor | Retain evidence and block effects until the original chain is restored. |
| Otherwise valid selected chain one event over the logical limit | Report a distinct private over-limit diagnosis and return no runnable state. |

Never accept an older prefix. Include a duplicate across a batch
boundary in the same vector. Use 004’s real stream for memory and query
costs. No separate storage fixture here.

## 2. Bound work through recovery · VE-04, 07, 21, 25, 27–29

In `vala-verify` replace the whole-state freeze. Synchronous `RunState`
callbacks update state, charge and pending facts atomically under one
short guard. Ignore unchanged waits and approvals. Reserve infallible
spend updates in advance and latch writer failure. Freeze changes through
a local high-water mark into one immutable charged batch per claim.
Independent changes accumulate while held. Only the writer performs IO,
outside the guard. Advance waiters through confirmed selection, rechecking
the mark under the guard. [Checked proofs](../design/interfaces.md#5-proof-of-progress-and-ownership)
bind receipts to scope, record kind and exact bytes.

### Bound effects before dispatch

Apply [growth accounting](../design/growth.md) in bytes and events. Count
root, framing, selected, frozen, pending, all concurrent worst-case additions
and terminal reserve once. Preflight unavoidable data before activation.
Reserve enforced maxima including final-only fields or File descriptors
before every effect, including nested Agent calls. Replace reservations
with actual usage, rebuild totals on recovery and separately charge frames,
duplicates, directory, decoder and retained values under the shared governor.

- Extend W1 using 001’s flush schedules and [growth cases](../design/growth.md#required-regression-coverage).
  Decode each body once. Bound bytes by independent payload sizes plus
  fixed format overhead. Measure live charges through stall, takeover
  and drain, including fanout and a growing conversation.
- At each VE-21 byte and event limit accept an exact fit. One over must
  stop the effect and leave room for a bounded terminal error. Temporary
  pressure defers work without reducing its allowance. Race two
  effects that fit individually but exceed the shared allowance together.
  Only one may start.
- Extend 002’s standalone resume case with selected bytes. Hide the tail
  beside a sibling, restore it and check the next action, prompt, File
  receipt, remaining budget and ordered result. No extra attempt or stale
  advance. Use the same [interruption cases](../design/notes.md#6-crash-and-takeover-behavior)
  in 004–005 for actual storage ordering. Keep codec faults here.

## 3. Return a direct judgment · VE-01, 11, 20, 25, 29

Register private `execution_history` and narrow `executions` through
`bifrost-storage/src/tables/{verification/mod,mod}.rs`, Gate’s reserved
writer in `bifrost-oracle/src/gate/mod.rs`, `bifrost-ingest/src/scribe/`,
`server/grpc/capture_peer.rs` and `outbox/scribe_outbox.rs`. Cluster
within tenant by execution and sequence for history, admission and
execution for discovery. Exercise B1’s field, Variant, envelope, retention
and layout checks locally and across peers. Verify admission day across
midnight, separate ingest and finish times, pruning and finish-only scan
bytes. Neither raw store is public. Check final inventory in 006.

### Return while delivery is held

At `VerificationControl::execute` preserve authorization and warm pinning.
Vala reserves once, then applies policy and compute before effects.
Wrap the current nonblocking `reserve(2)` at the Scribe adapter only.
Derive the compact response before transferring input and outcome with
summary. Use the shared codec in `runtime/{inputs,results}.rs` for direct
inspection. No checkpoint state, queued caps, queue or durability wait.

Extend S1 using the `wyrd-server-bifrost/src/state.rs` test sink.
Hold delivery with exactly two reservable items and reserved bytes just
below threshold. Observe both reservations before the first effect and
the verdict before release. At both graph depths require zero warm
coordination and recovery reads, one input, one outcome and one summary.

At the [Scribe adapter](../design/interfaces.md#scribe-adapter-mapping)
vary one limit at a time. Leave one item free or reach the byte threshold
with two free. Both refuse immediately with `VerificationStagingFull`
and no effects or partial staging. The engine sees one reservation or
refusal. Check release on cancellation and error before transfer, then
successful admission after drain. Failed delivery after transfer counts
the loss once and leaves the returned verdict intact. Use 006 for client
visibility while detail is pending.

Give 004 the charged root, selected-chain reader and writer proven in
memory. Keep the direct path usable independently of queued storage.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
