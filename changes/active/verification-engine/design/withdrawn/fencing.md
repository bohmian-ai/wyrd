> **Withdrawn.** This historical alternative is excluded from the [agreed design](../notes.md), specification and tasks.

# Multi-step execution and shared throughput


[Current design](../notes.md) · [Bifrost transaction owner](bifrost.md).
All figures are illustrative. No prototype or benchmark was run.

## One evaluator, two contracts

The graph is identical for every Verifier eligible for both modes. Step
count does not select the mode. Keep the current [direct eligibility and
target cache](../../../../../architecture/wyrd-design.md#L2744-L2766). Both
[direct](../../../../../crates/wyrd/wyrd-server/src/components/verification/service.rs#L777-L820)
and [queued](../../../../../crates/wyrd/wyrd-server/src/verification/runner.rs#L1000-L1049)
construct the same hosted engine and call `run`. Only the queued runner
attaches recovery state. The [checkpoint branches](../../../../../crates/vala/vala-verify/src/blocks/engine.rs#L682-L735)
are optional. Preserve one scheduler, block implementations, evidence rules,
limits and verdict logic. Keep history encoding, revision assignment and
durability waits inside queued recording. Never make direct build a journal
only to discard it.

Consider a direct-eligible Verifier. A extracts text. B and C independently
call models using the text. D calls a tool with their combined answer.
E applies a pure judgment. Assume A is deterministic from pinned inputs,
and the IDs and requests for B and C are reproducible from admission.

| Stage | Direct | Queued target |
|---|---|---|
| Entry | Reserve two bounded outbox slots. | Accept the start, commit admission and claim as today. |
| A, then B and C | Run A, release B and C together. | Same. Use stable logical call IDs. No extra wait for a reproducible request already covered by admission. |
| D depends on B and C | Feed both live values to D immediately. | Before dispatching D, accept both results and D's stable intent in one revision when ready together. Wait only on missing prerequisites. |
| E and finish | Use D's result, judge, stage inputs and final result, return. | Evaluate E in memory. Combine D's outcome and terminal choice when possible. Await acceptance, publish summary and settle the claim. |

This example has zero direct revision writes and zero direct revision waits.
It permits two queued progress revisions including the terminal one, one
intermediate wait and the existing completion barriers. Admission, summary
delivery, post-settlement seal and ordinary queue operations are separate. Earlier background
flushes can increase revisions without adding sequential waits. If D is
pure computation too, the intermediate effect barrier disappears. If B or C
depends on a new unpredictable branch, persist that decision before dispatch.
Never delay an unrelated ready branch just to fill a batch. Model calls,
permissions, File IO and other real block costs remain in both modes.

This is a stronger queued policy than today's [in-memory transitions](../../../../../architecture/wyrd-design.md#L2760-L2795).
The policy and the fence solve different problems. The policy decides when
dependent work can start. The fence decides which submitted data is accepted.
A previously dispatched effect may finish after lease loss. A provider that
cannot deduplicate a lost reply can still repeat a charge.

## Capacity model

Use Q completed queued runs/s and R average fresh ordered revisions per
run including start, progress and seal. Account separately for failed runs,
takeovers and retries.
The extra successful row updates per second are Q × R in a successful
steady workload. If each group containing progress averages G fresh
revisions, it carries Q × R / G such groups per second. This is the number
of groups carrying progress, **not additional transactions**. A direct call
adds no stream head changes regardless of graph size. Its background records
still consume ordinary Scribe receipts and delivery capacity.

| Q | R | Stream head changes/s | Groups containing progress/s at G = 32 |
|---:|---:|---:|---:|
| 1,000 | 3 | 3,000 | 93.75 |
| 1,000 | 4 | 4,000 | 125 |
| 1,000 | 10 | 10,000 | 312.5 |

The design does not wait to accumulate 32. Smaller actual groups reduce
amortization. Attempts denied by a lock and retries cost additional work.

Let W be a volume group's WAL stage time and F its fence plus settlement
stage time. With saturated, perfectly overlapping stages and the same group
size, the ideal interval is max(W, F). Adding stream head work D changes it to
max(W, F + D). The modeled capacity ratio is max(W, F) / max(W, F + D).
It is neither an end-to-end forecast nor an upper bound on latency tails.

| Illustrative W | F | D | Modeled change in saturated group throughput |
|---:|---:|---:|---:|
| 1 ms | 0.60 ms | 0.25 ms | 0% while the WAL stage remains slower |
| 1 ms | 0.90 ms | 0.35 ms | −20% as the fence becomes slower |
| 1 ms | 1.20 ms | 0.30 ms | −20% on an already fence-limited volume |

Even the first case increases that group's acknowledgement time. In a
serial dependency chain, additional exposed waiting is the sum of the
remaining acknowledgement delays at each prerequisite, including queueing,
WAL and fence. Three fully exposed 2 ms barriers add 6 ms. They do not
add 6 ms to a direct run. For fast queued graphs these waits can dominate.
For model-heavy graphs, the greater risk may be occupied permits and
backlog. Release block resources before waiting. Keep the execution
claim, renewal and charged buffers until settlement or lease loss.

## Direct isolation and proof

[Hosted capacity](../../../../../crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime/isolated_capacity.rs#L1-L15)
separates execution slots but shares model, scratch and Python capacity.
[Delivery permits](../../../../../crates/wyrd/wyrd-server/src/scribe_outbox.rs#L20-L36)
remain occupied until Scribe replies. A slow queued fence can fill the
outbox and [refuse direct work before it starts](../../../../../crates/wyrd/wyrd-server/src/components/verification/service.rs#L720-L739).
Throttle queued claims first using writer backlog and available delivery
capacity. Keep space to drain running work. Do not reserve a full graph's
history in the direct path or hold a scarce model slot across a fence.

To distinguish costs, compare identical graphs and arrival rates using
the existing engine, changed history encoding alone, then conditional append,
then dependent-effect waits. Include direct-only, queued-only and mixed
traffic, short pure chains, parallel models, serial tools and a contended
renewal/cancellation. Compare successful completions, p50/p95/p99, rejection
and loss, revisions/run, group occupancy, lock deferrals, SQL time, WAL and
fence time, delivery backlog, drain and exact replay. Count stalls with a
single contested execution and other tenants making progress. The existing
direct sweep alone cannot establish the incremental queued cost. No
percentage should be promised until these variants exist and are measured.
