---
id: SPEC-verification-replay
revision: 1
status: approved
---

# Resume a queued verification without repeating selected work

Approve [standalone replay](design/notes.md) in the existing Vala engine.
After a worker stops, its replacement has only the claim, stored bytes and
supplied resources. It must resume the exact continuation selected by the
queue or defer safely. Recording an answer and selecting it are separate
events. A call made before selection can repeat and incur spend.

## What a caller can rely on

In the [existing worker journey](../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L527),
`answer = 1` leads to an Agent call for `review`. Today a replacement asks
for the [newest readable checkpoint](../../../crates/vala/vala-verify/src/claim.rs#L735).
An older valid checkpoint can omit that answer.

Suppose the queue selected the answer at revision 8. If a replacement can
read only 1–7 or a different 8, it must make no call. When the exact chain
becomes available with approval granted and budget remaining, its first call
is `publish`. The two invocations exhaust the Agent budget. `announce` fails
with zero attempts. A matching final verdict alone cannot prove recovery.

## Scope and integration

**REQ-001 — One engine, isolated activation.** Use the existing
[engine and resource boundaries](../../initiatives/verification-engine/design.md#who-makes-each-decision).
The production Vala worker owns selection decisions and recovery. In-memory
adapters supply IO behavior and resources. Recovery and inspection share
the `vala-verify-history` decoder. The evaluator derives readiness.
Verify that the standalone journey traverses these owners with no second
runner, predecoded state or adapter-supplied judgment. Preserve independent
evaluation and history builds and the existing boundary cost constraints.

At every merge, hosted queued callers keep the current cumulative checkpoint
format, recovery and delivery behavior. Direct calls gain no claims, history
work or durability waits. Preserve [runtime guarantees](../../completed/2026/verification-runtime.md)
and [read budgets](../../initiatives/verification-engine/design.md#read-and-wait-budgets).
Verify affected consumers and reuse evidence for unchanged paths. This
change adds zero HTTP requests, SQL or Bifrost statements or read waves.
It adds no public surface, production switch, migration or storage layout.
Real PostgreSQL fencing, Scribe visibility, hosted publication and reader
cutover belong to `verification-storage`. Retirement, throughput work and
release are outside this approval.

## From a live graph to a selected continuation

Follow the [progress contract](../../../architecture/wyrd-design.md#verification-progress-and-settlement)
with in-memory recording and queue resources.

**REQ-002 — Incremental recording.** As queued state changes, retain new
facts once, including distinct occurrences that reuse a released attempt.
Keep synchronous live updates, at most one frozen batch in flight per
execution and coalescing of independent changes. A stalled write must allow
independent work within budget. Required progress must be selected before
retry, deferral, parking or terminal settlement. Preserve approval wakeups
and File and evidence barriers. Check that no transition outruns selection.
With separate and coalesced flushes at increasing depths, selected bytes
may grow only by new facts, final-only values and framing. A large early
value must not recur with each small update.

**REQ-003 — Exact identity.** Only queue activation after input
acknowledgement selects revision zero and its exact input. Use versioned,
length-delimited canonical bytes and domain-separated
SHA-256 with a distinct input domain. Bind each candidate to tenant, execution,
revision, predecessor, admitted root, ordered fact types, count and contents.
Derive stable transport identity from the scoped candidate and frame.
Exclude lease secrets. Verify full digests, sequence, frame counts and
ordinals against independently derived vectors across supported platforms.
Changed scope, content or predecessor cannot satisfy an existing selection.

**REQ-004 — Ownership and uncertainty.** The claim supplies the trusted
revision and digest, admission coordinates, lease token and remaining original
time together. Only after every frame is acknowledged may the current owner
advance one revision from the exact previous pair for the same tenant and
running execution under an unexpired lease. Reclaim either inherits that
advance or fences it out. Stale work cannot block healthy peers.

Retry an uncertain append with identical bytes and identity. After a lost
selection reply, reconcile ownership and the pair together. The expected
successor proves selection. Only the still-authorized predecessor permits
retry. Stop on divergence or lease loss. If the former owner observes the
expected successor after takeover, it can confirm selection but only the new
owner may proceed. Observe one logical advance across
lost replies and both takeover orders. An acknowledged loser must never
become the next predecessor or authorize work.

## What the replacement may do

**REQ-005 — Validate before effects.** Starting at the claim's pair, read
backward through the exact input, including for revision zero. Assemble
reordered frames by ordinal, collapse identical copies and discard siblings.
Require a successful, complete stream and a verified chain before folding
forward once. A partial read cannot authorize a graph effect, progress
advance, result or settlement. Fail the stream after the last expected frame
but before successful completion and verify zero effects and no advance.
On a completed grouped read, a bad chain
must not prevent recovery of healthy peers.

| Observation | Required response |
|---|---|
| Missing selected input, revision or frame, including a visible sibling alone | Defer with `execution_state_unavailable`. Never fall back to a prefix or fresh state. |
| Unsupported selected format | Defer with `execution_state_incompatible`. |
| Failed or incomplete read, or temporary resource pressure | Discard partial work and defer. A read failure alone proves neither corruption nor permanent exhaustion. |
| Confirmed corruption, including conflicting copies of a selected frame | Block dispatch until the original verified chain is restored. Distinguish corruption from exhaustion in private diagnostics. |

Preserve evidence and cancellation in every case. Deferral consumes no
graph attempt or effect budget and retains the original deadline even on
the last claim or after expiry. Time spent waiting still counts.

**REQ-006 — Same next work.** After validation, restore the pinned plan,
identity and authority, routing, frozen fanout, speculative decisions,
attempt occurrences and releases, spend, settlements, waits and clearances,
approval and evidence identities, ordered Agent turns and compaction
replacements. Preserve tool call identity, argument digest, publication
order, producer, lineage, byte charges and exact private File associations.
Reject changed arguments and same-digest File substitutions. Reuse recorded
receipts under the [accepted authority](../../../architecture/wyrd-security-posture.md#L165-L187).
Restoration cannot widen that authority or bypass [current source checks](../../../architecture/wyrd-security-posture.md#L997-L1009)
on new protected calls.
The [reconstruction inventory](../../inactive/verification-engine/design/reconstruction.md#what-must-survive)
defines the distinctions a restored execution must preserve.

Drive the normal submission and worker path. Interrupt before acknowledgement,
after acknowledgement but before selection, and after selection. Discard all
live state. Vary visibility independently of the real recorded selection.
Count actual provider and tool calls across restart. Preserve the original
execution ID. Compare next work, remaining budgets and ordered output with
uninterrupted execution, accounting for elapsed time. No selected effect may
repeat or spent budget reappear.

**REQ-007 — Terminal recovery.** Release compute at graph exit and retain
claim capacity and renewal through selection and fenced settlement. When a
worker stops after terminal selection, recover that decision before checking
expiry or exhausted attempts. Do not rejudge, fetch a mutable plan to rebuild
the result or repeat delivery as a graph effect. Compare the original result
ID, times, verdict, ordered steps and checks, skipped items, captured outputs,
citations, provenance, nulls and omissions. Preserve a no-result disposition
and sanitized error without inventing a judgment.

## Resource limits

Apply the [queued recovery contract](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery).

**REQ-008 — Capacity before effects.** Per execution, allow at most
**32 MiB (33,554,432 bytes)** and **50,000 logical facts**, including the
root and terminal decision. Count headers and framing in bytes. Batching
cannot change the fact count. Keep **64 KiB (65,536 bytes) and one fact**
inside those limits for closure. Before each effect count selected, frozen
and pending facts once, plus the enforced maximum next addition including
final-only data, plus the reserve. Include outstanding effects at their
remaining maximum until actual charges replace those reservations. Two
concurrent effects that each fit alone must not jointly exceed either
limit. Check both dimensions near capacity. Count bounded File descriptors for large
immutable values. Rebuild charges from validated history on restart.

Refuse impossible plans before activation. Never start an effect without a
safe bound. On permanent exhaustion stop new effects and select a bounded
failure using the reserve. Verify exact fit and one byte or one event over
each boundary, including closure at full ordinary capacity.

**REQ-009 — Bounded live memory.** Charge actual buffers, decoder state,
directories and transient copies to shared memory while held through drain.
Retain one copy of selected frames and no accumulating collection of losing
branches. Verify live high-water charges and release under pressure. With
sufficient resources and time, physical input exceeding 32 MiB through
duplicates and losers must still yield the same next action once for an
in-limit chain. Recovery requires no cleanup. The logical cap bounds neither
physical scan volume nor total process memory.

Functional accounting and growth checks are required. Comparative timings,
bytes read and peak-memory benchmarks remain unverified and require a
[separate maintainer request](../../initiatives/verification-engine/design.md#required-benchmarks).
