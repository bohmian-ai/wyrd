# Recover a verification without repeating selected work

Status: finalized

A developer can already discard a verification engine and resume a queued
graph from a readable checkpoint. The remaining risk is paying twice for
an answer the queue has selected. A replacement must recover that exact
answer or wait until it can. Every reader must agree on the winning result,
even after the queue row is gone.

[Roadmap](roadmap.md) · [Target architecture and flows](architecture.html)

## What works on main

[Verification runtime](../../completed/2026/verification-runtime.md) landed
in #308. The [server](../../../crates/wyrd/wyrd-server-verification/src/runtime.rs)
builds one engine for direct and queued work. Its accepted evidence covers
caller parity, authority, File identity, dependency isolation and boundary
costs. The build timing was diagnostic. Comparative gains remain unverified.

In the [restart journey](../../../crates/vala/vala-verify/src/engine/tests/worker.rs#L527),
a worker spends one Agent invocation on `review` and stops before parking
commits. A fresh engine receives the stored rows and checkpoints. It calls
only `publish`. The two calls exhaust the Agent budget, so `announce` fails
without an attempt. Spend and ordered results match uninterrupted execution.

That journey supplies the latest checkpoint. On reclaim,
[Vala](../../../crates/vala/vala-verify/src/claim.rs#L735) asks the
[host](../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L191)
for the newest readable revision. [History](../../../crates/vala/vala-verify-history/src/lib.rs#L21)
restores a complete snapshot, starting fresh if a successful read returns
none. The worker cannot distinguish an older visible snapshot from the
latest committed work. Rewriting accumulated state also repeats early values
on every flush.

## First useful result

Extend that journey through the same worker with in-memory resources.
Give the replacement a claim selecting revision 8 and its digest, with the
`review` answer in 8. Expose only revisions 1–7, then a different 8.
Neither read may start a model call, consume a graph attempt or reset the
deadline, even on the final claim. Once the exact chain is available,
`publish` runs next and the original spend, identities and ordered outcome
must match. A successful final verdict alone would miss a repeated call.

A revision number alone cannot distinguish competing writes. A selected
snapshot could resolve that ambiguity but still copies old values at each
flush. Selecting incremental facts addresses both failures. It costs a
fenced queue update and full chain validation on recovery. Prove recovery
in isolation first. Only storage activation extends this guarantee to
hosted workers. Calls made before selection can still repeat and incur spend.

## Who makes each decision

Keep the [existing engine boundary](../../../architecture/wyrd-design.md#verifier)
for both resource implementations.

| Owner | Responsibility |
|---|---|
| `vala-verify` | Compose executors and own admission order, scoped dispatch, live state, retries, claim recovery, settlement and publication. |
| `vala-verify-eval` | Walk the graph, enforce budgets, handle readiness and waits, and return ordered judgments. |
| `vala-verify-history` | Share validation and reconstruction between recovery and inspection. |
| `vala-verify-agent` | Bind declared capabilities lazily and resume Agent turns using Skald. Skald providers retain token estimation. |
| Server | Supply scoped resources, recording and queue IO through the existing Vala contracts. Enforce permissions and transaction fences, supervise workers and drain outstanding work. |

Preserve independent evaluation and history builds, static dispatch and
synchronous in-memory checkpoint updates. Keep server and persistence
implementations outside Vala. Reuse bounded lanes and pools. Charge work
through drain, hold no lock across an await and add no boundary overhead.
Enforce [accepted authority](../../../architecture/wyrd-security-posture.md#L165-L187)
and live source availability at use. Audit asynchronously. A denial, IO
failure or lost lease cannot become a judgment.

## Shared recovery guarantees

Follow [progress and settlement](../../../architecture/wyrd-design.md#verification-progress-and-settlement)
and the [recovery limits](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery).

- **Direct calls** reserve input and result together before effects. Refuse
  exhausted capacity immediately. Return without waiting for durability or
  visibility. Direct calls have no queue, checkpoint or recovery path.
- **Queued admission** requires Scribe custody of the pinned input and a
  committed revision-zero activation before acknowledgement. Preserve keyed
  retries, content conflicts, schedule and group atomicity, and unclaimable
  no-input reservations, refusals and cancellations.
- **Selection** binds the input and ordered facts to the tenant, execution,
  predecessor, revision and digest. Scribe holds the bytes. Only the queue
  commit under the current unexpired lease selects them. Retry uncertain
  appends identically and reconcile uncertain commits against ownership
  and the selected pair. Select required facts before retry, deferral,
  parking or settlement. Preserve approval, File and evidence barriers.
- **Recovery** validates the complete selected chain back to the input before
  effects, then folds it forward once. Ignore duplicates and losing branches.
  Defer incomplete, unavailable or unsupported history under the original
  deadline. Preserve the distinct error codes. Block dispatch on confirmed
  corruption until the original chain is restored. Keep cancellation available.
  Restore attempts, releases, fanout, routing, waits, Agent turns, compaction,
  receipts, exact File associations, evidence and final-only values.
- **Settlement** restores a selected terminal decision before checking expiry
  or exhaustion. Release compute at graph exit and retain lease renewal
  through fenced settlement. Cancellation or revocation suppresses a losing
  success and its dispatch. Retry lifecycle publication independently.
  An old acknowledgement cannot clear a newer pending version.

Count input, terminal data and framing within **32 MiB and 50,000 events**
per queued execution. Reserve **64 KiB and one event** inside those limits
for closure. Charge selected, frozen and pending facts once and reserve the
next bounded outcome before effects. Refuse impossible admissions. Permanent
exhaustion stops effects with a bounded failure. Temporary pressure defers
work. Charge actual live buffers through drain. Duplicate and abandoned
writes can exceed the logical cap and remain under ordinary retention.

## Integration, activation and release

Start each slice on current `main`. Keep the existing hosted protocol active
through replay. Prepare storage adapters and consumers against the same
isolated records. A writer-only switch would strand workers and readers
that still interpret checkpoint JSON.

**Storage activation** must give each execution one authoritative continuation.
Switch the [fresh-install migration](../../../architecture/operations/deployment-and-release.md#verification-queue-installation),
queue callers, [Bifrost registrations](../../../architecture/bifrost-design.md#L496-L551),
writers and dependent readers together where inseparable. Preserve the
single forward `verification_progress` migration, in-place queue rename,
forced RLS, grants and cancellation behavior. No production toggle, dual
writes, compatibility reader, historical import or implicit reset.

- Private `execution_history` holds pinned inputs, incremental facts, outcomes
  and independent GitHub delivery records. Narrow `executions` publishes
  lifecycle versions. Only a terminal version exposes a selected pointer.
  Arrival order cannot choose a winner.
- [Dedicated reads](../../../architecture/wyrd-security-posture.md#L317-L341)
  check current access and use the live selection, then the retained terminal
  selection after retirement. [Public SQL](../../../architecture/bifrost-design.md#L2660-L2684)
  uses Oracle's managed source boundary. Enforce independent summary,
  input, progress and output permissions and current parent access before
  caller expressions on every tier. Queued inputs require
  published activation. Queued progress and outputs require published terminal
  selection and validated history. Preserve independent evidence and approval
  access, direct delivery visibility and all existing caller surfaces.
- Preserve Verify admission windows, Home finish windows, Drift ordering and
  repeated group slots. Groups retain supplied inputs even after refusal.
  A winning summary first visible after the cutoff cannot be backdated.
  Keep GitHub delivery identity, cancellation and generation checks independent
  of graph replay. Resume only missing deliveries.

**[Retirement](../../active/verification-retirement/design/notes.md)** separates
producer decisions from queue operations. Each producer submits the same
typed job. Save decisions that must survive the job with their owners in
the same transaction as the corresponding queue change. Preserve manual
retries and conflicts within the [retry window](../../../architecture/wyrd-design.md#verifier).
Enable deletion only when scheduling, bindings, groups, approvals, dispatch
and PR reviews can operate without completed rows. Verify publication and
recheck job identity, age, state and lease under lock. Missing proof keeps
the row. Demonstrate two cohorts draining, including delayed publication
and WAL handoff. Account for retained rows by reason and age, receipts,
reclaimable WAL and unused history bytes.

**Rebuild acceptance** combines the merged evidence with a fresh installation,
unchanged migration rerun, direct execution, queued restart after selection,
settlement, retirement and authorized readback. Run the agreed aggregate
`mise run gate` once at closeout. Release and deployment remain separate.

## Read and wait budgets

One HTTP request per invocation or page. Internal operations add none.
These are ceilings for changed reads. Count existing authority, target,
selector, approval, File, dispatch and later lease operations separately.

| Operation | PostgreSQL statements | Bifrost statements | Sequential waves |
|---|---:|---:|---:|
| Warm direct coordination and recovery | 0 | 0 | 0 |
| First claim including input only, or reclaim including history | 1 | 1 | 2 |
| Discovery page or published terminal detail | 0 | 1 | 1 |
| Live progress, publication or detail | 1 | 1 | 2 |
| Reconcile uncertain selection per group | 1 | 0 | 1 |
| Pending publication page | 1 | 1 | 2 |

With an established session, opening Verify with both default facets uses
three parallel HTTP requests and at most five Bifrost statements. Closed
facets use two requests and at most three statements. Paging, sorting,
regrouping or opening one uncached facet costs one request and one statement.
Closing a facet costs none. Keep label resolution batched and warm catalog
reads at zero. A cold session adds one earlier request.

Use existing `StatementCapture` checks at 1 and 50 items and seeded EXPLAIN
plans for changed reads. Confirm pruning, indexes and selected rows without
per-row lookups, unnecessary sorts or full scans. Account for finish windows
that cross admission buckets. Match every added or moved PostgreSQL, Scribe,
object storage and Vault wait to its owning contract.

## Evidence by change

Use the [smallest checks covering the affected behavior](../../../TESTING.md#which-lane-do-i-run).
Reuse the runtime evidence where the boundary is unchanged. Preserve
positive and negative journeys for each affected HTTP, CLI, MCP and SDK
surface. No new API or UI is planned.

- **Replay** compares uninterrupted and restarted work in Vala. Vary depth
  and flush grouping with a large early value followed by small updates.
  Selected bytes must grow only with distinct facts and framing. Check
  exact fit, overflow, incomplete streams and live memory through drain.
- **Storage** exercises real PostgreSQL and Scribe, both takeover orders,
  stale and healthy claims together, and lost replies at append, selection,
  settlement and publication. Pause publication separately from execution
  to expose premature reads. Compare exact identities, effects and outcomes.
- **Retirement** exercises retained consumers after deletion, including
  denied reads and retries that must never reactivate a retired execution. Reuse
  storage evidence for unchanged paths.
- **Throughput** starts with the measured hosted bottleneck. Choose the
  smallest improvement that preserves all work and evidence. A skipped
  turn, lost result or growing backlog invalidates a speedup.

## Required benchmarks

These are performance objectives and the evidence needed to claim them.
[Repository rules](../../../AGENTS.md#testing) require an explicit maintainer
request for benchmarks on the current change. This roadmap grants none.
Keep functional proof and source-based wait checks independent of benchmark
authorization. Report missing measurements as unverified.

| Decision | Evidence when requested |
|---|---|
| Standalone replay | Time to next action, bytes read and peak retained memory as depth and duplicate volume increase. Hosted runs still use the old protocol. |
| Storage activation | Full clean VALID `mise run benchmark:l1:verification` sweep, including canonical fanout and per-SDK client p99 at 3,000 requests/s. Measure a single Assert and queued single-step and multi-step settlement separately where routine cases lack coverage. |
| Retirement | Measure affected cleanup and retained reads. Reuse unchanged hosted results. |
| Throughput | Demonstrate more direct completions/s or lower client p99 at matched load against storage activation or newer comparable history. Confirm with the full clean VALID sweep. |

Use the newest valid [saved history](../../../benchmarks/README.md#history)
matching host, workload, fixture, settings and load. The initiative replaces
the original two-sweep baseline procedure. No old-engine checkout or
test-only baseline commit is required. Where comparisons are missing,
report absolutes and leave relative claims open. Repeat inconclusive
comparisons and retain all results.

Compare unrounded values per case and SDK. Preserve direct throughput.
Require at least **5% more unique durable settlements/s** for each comparable
queued capacity case separately. Fixed offered load cannot prove capacity.
No increase in p99, server CPU per completion including background work,
peak server RSS, refusal fraction or loss. Separate server overhead and
client latency. Exclude warmup, retries, submission acknowledgements and
drain-only work from capacity. Reconcile all offered work and verify exact
verdicts, identities and reconstructed detail after drain.

At rebuild closeout compare 20 alternating warm edits per class against
matched saved timings for graph readiness, history decode, provider verdict
conversion and retry or settlement. Record rebuilt units, samples, median
and p95. Require a **25% reduction** in summed matched medians and at most
**5% slowdown** for any matched class or clean server build. Report unmatched
costs separately. Host edits must leave Vala fresh. Agent edits may rebuild
lifecycle while evaluation and history stay fresh.

## Decision record

The maintainer retained the five-change sequence after runtime acceptance.
The original revision 7 packet is preserved in Git at
`a0674798cbaa3b8c57315b333e7f46a00d019d0b`. Its eight proposed tasks, combined-branch preparation
and baseline procedure are retired. Use the current architecture and
[delivery workflow](../../spec-driven-development.md#delivery-sequence).
Each selected change needs its own approval.

Carry forward the following commitments when specifying each change.
The archived IDs locate detailed decisions and failure cases.

| Scope | Revision 7 commitments |
|---|---|
| All changes | Preserve direct behavior and engine boundaries (VE-01, VE-27–29), affected surfaces and read budgets (VE-15, VE-20), and observable proof (VE-25). |
| Replay | Selected identity, reconstruction, terminal values and bounded recovery (VE-04–08, VE-12, VE-21–22). |
| Storage | Hosted admission through publication (VE-02–10), physical layout, exact queue schema and winner selection (VE-11–14), consumers and budgets (VE-15–16, VE-18–20), [managed SQL access](#integration-activation-and-release), recovery and fresh installation (VE-21–22, VE-24). |
| Retirement | Retained access, dependencies, retry identity and cleanup (VE-16, VE-18–19, VE-23). The [bounded manual retry window](../../../architecture/wyrd-design.md#verifier) supersedes VE-23’s manual keyed replay lifetime. |
| Performance | Preserve runtime and build thresholds (VE-26, VE-30) under the measurement policy above. |
