---
id: SPEC-verification-engine
revision: 7
status: approved
---

# Run and recover verification independently of the server

Today the server selects verification executors and interprets recovery
state. Changing a retry rule requires rebuilding the host. Move these
decisions into one Vala engine. A maintainer must be able to run it with
in-memory infrastructure, discard it, and resume from recorded bytes and a
claim alone. The same implementation must pass the production journeys.

Today a worker repeatedly saves the accumulated graph. A replacement can
see an older snapshot and repeat work even after Scribe accepted a newer
write. Save only new facts and let the existing queue identify the exact
history a replacement must recover. Direct calls keep the same evaluator
and remain independent of persistence.

For example, a worker saves an LLM answer in revision 8. If the queue has
selected 8 but a read returns only 1–7, the replacement waits for 8. If the
worker lost its lease before selection, its stored answer cannot win over
the new owner. The replacement may repeat that unselected call.

This buys stronger recovery at the cost of one extra PostgreSQL update per
selected progress batch, possible unused writes and an additional read when
inspecting live work. The storage and engine changes ship together. No new
database, generic Bifrost transaction API, PostgreSQL table, UI or public
mutation is included.

Recovery follows the selected history even while duplicate and abandoned
writes remain in Bifrost. Those bytes may stay indefinitely. This change
does not modify Forge or promise physical reclamation of history.

## Scope and ownership

Follow the [finalized design](design/notes.md), [crate boundaries](design/engine.md#crates-and-dependency-direction),
[interface responsibilities](design/interfaces.md#interface-ownership) and
[reconstruction inventory](design/reconstruction.md). The Rust declarations
guide implementation. The behavior, ownership, ordering and cost constraints
below are binding. The engine has no dependency on server packages or UI
milestones. In the split host, `wyrd-server` composes shared services,
`wyrd-server-verification` provides routes and adapters, and the existing
outbox, Bifrost and authority owners supply infrastructure.

No earlier verification storage format shipped. Install the new layout
on fresh stores. VE-13 names the single forward PostgreSQL migration. Recovery, access control, retention and retry guarantees apply
from the first accepted execution. This change authorizes no data reset.

| ID | Required behavior | Acceptance |
|---|---|---|
| VE-27 | Keep `VerificationEngine` in `vala-verify`. It constructs executors, drives direct and queued lifecycle and imports `vala-verify-eval`, `vala-verify-history` and `vala-verify-agent`. The Agent adapter consumes evaluation contracts and Skald. Evaluation and history are independent of each other and of provider runtimes. No verification package imports a server or persistence implementation. | Inspect resolved normal dependencies separately from test unification. Run the production engine with in-memory resources and no server fixture. Drop live state between claims, recover the selected answer, compare the next action, budget, ordered detail and identity, and count one invocation for selected work. Repeat across real storage under VE-07. |
| VE-28 | Vala defines scoped execution, recording and queue contracts and owns graph, retry, publication receipt and recovery decisions. The host supplies authorized infrastructure, pool lifecycle and fenced transactions. Skald renders prompts and owns Agent turns, tool invocation and compaction. Vala binds declarations and restores selected turns. Keep verification-specific logic out of Skald and block dispatch out of server code. | Use [the executor scenarios](design/engine.md#executor-isolation-proof). A non-Agent graph initializes no Agent. A model-only check needs no Python capacity. Missing required tools refuse before model spend. Revoke permission before a tool, observe denial and audit, and verify tenant separation. Distinguish multiple model turns from graph attempts. Reclaim across compaction and File publication without losing receipts, substituting Files or replaying a selected effect. |
| VE-29 | Use static dispatch and concrete futures across the new interfaces. Checkpoint callbacks update memory synchronously. Reuse existing bounded lanes, process resources and shared schemas. Keep remaining resource charges until actual work drains. | Compare matched optimized concrete and generic calls using [the cost checks](design/interfaces.md#9-approval-tests). Require zero additional virtual dispatches, allocations, payload copies, serialization passes, tasks, messages, lock acquisitions or waits attributable to the boundary. Include enclosing task size and cancellation while IO is outstanding. Account for existing Skald and scheduler costs separately. |
| VE-30 | Isolate focused builds as defined in [build acceptance](design/engine.md#evidence-of-success). Record 20 matched warm edits per class, median and p95. The sum of matched class medians must fall at least 25%. No matched build class or clean server build may slow more than 5%. | Measure the pre-extraction baseline on the remediated platform-console source merged with Vortex. Compare after extraction and after full engine integration with matched inputs. Show actual units rebuilt. A host-only edit leaves Vala fresh. An Agent change may rebuild lifecycle but never needs a rebuild of evaluation or history. Report unmatched cases separately. These build limits grant no runtime regression allowance. |

## What approval changes

- Scribe acknowledgement proves custody of bytes. A subsequent queue commit
  selects progress. An in-flight save from a previous owner can no longer win
  after reclaim. Terminal selection replaces the separate detailed result ACK.
- Dedicated authorized reads retain live progress. Arbitrary SQL must wait
  for the published terminal selection to read queued progress. This changes
  availability for consumers of the current event table.
- A queued result enters group selection when its winning summary is
  published after settlement. It can miss a cutoff it would previously meet.

The governing contracts now describe [execution and settlement](../../../architecture/wyrd-design.md#verification-progress-and-settlement),
[group selection](../../../architecture/wyrd-design.md#L2347-L2464),
[recovery and cleanup](../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery),
[storage](../../../architecture/bifrost-design.md#L496-L612) and
[access](../../../architecture/wyrd-security-posture.md#L317-L348).

## Execution and acceptance

Each row defines a requirement and its acceptance observation. A candidate
is one immutable batch of new facts. A pointer is its revision number and
full content digest. The selected chain follows those digests back to the
original input. Settlement commits the queue's terminal status. Publication
makes a projection of that status available in Bifrost.

| ID | Required behavior | Observable proof |
|---|---|---|
| VE-01 | Direct verify and queued submit use one evaluator. Warm direct work obtains one nonblocking recording reservation before effects, evaluates in memory and stages input, final detail and summary asynchronously. Preserve pressure refusal, loss accounting and release on every exit. | Run both modes on the same single-step and multi-step plans. Match judgments, ordered details and citations. Hold persistence after staging. Direct returns without a claim, checkpoint, progress read, SQL coordination or durability wait. Stall delivery with capacity available and require completion. At the Scribe adapter observe both items reserved together before effects. Exhaust item and byte allowances independently. Require immediate staging-full refusal with no effects or partial staging. On success, error and cancellation check release or transfer and return to baseline after drain. Verify eventual delivery on success and counted recording loss on failure. |
| VE-02 | For queued work, Scribe accepts the pinned input before the admission transaction installs revision zero. Only recoverable admission returns 202. Keep scoped idempotency, schedule cursor and group generation changes atomic with activation. | Interrupt enqueue before ACK, between ACK and commit, and after commit. Only committed work runs. Rollback leaves the schedule cursor and pending group generation unchanged. Commit consumes only the selected generation and preserves concurrent activity. Retrying a lost response returns the same ID without resetting progress. Changed content under the same key preserves the original and returns the existing conflict. |
| VE-03 | Unactivated PR reservations, pre-activation cancellations and refused members or groups can lack an input. Keep them unclaimable. A terminal refusal retains its truthful identity and reason. | Race activation ACK with cancellation or supersession. A late ACK cannot activate a loser. No fabricated root, authority, verdict, provider call or Operator dispatch. |
| VE-04 | A claim returns the pointer, admission coordinates, token and remaining original deadline together. Keep one frozen batch in flight per execution. Coalesce independent changes in memory. Flush through the latest required fact before retry, defer, park or terminal settlement. Preserve existing approval wake checks, evidence and File barriers. | Stall the writer between two changes. Independent computation can continue within budget. No graph edge waits on SQL. A parked or released claim cannot outrun required selection. Verify approval arriving during park is observed. |
| VE-05 | After durable Scribe ACK, advance exactly one revision in a set-based queue update. Require matching tenant, execution, running status, token, unexpired lease by PostgreSQL statement time and prior pair. Batch independent ready rows without waiting to fill a group. Never hold progress or publication locks across storage IO. | Run real workers against PostgreSQL and Scribe. Race reclaim and update in both orders, including a stale row alongside valid work. Either reclaim inherits the advance or the old writer loses. Unrelated eligible rows succeed. No advance before ACK. |
| VE-06 | Retry uncertain appends with identical bytes and identity. On uncertain queue commit reconcile ownership and pointer together. A matching new pair proves selection. Only the same still-authorized predecessor permits a retry. Stop on lost ownership or divergence. | Drop each reply separately, expire transport receipts and submit competing contents for one sequence. Count one logical selection. A physically retained loser cannot become accepted progress, a published result or a new predecessor. |
| VE-07 | Validate the entire selected chain before effects. Fold forward to restore the original plan, deadline, attempts, releases, budgets, routing, fanout, settlements, waits, approvals, evidence, tool publications, exact File associations and Agent continuation changes. Derive readiness. | Reclaim after a selected attempt release, tool publication, routing choice, Agent compaction, suspended wait and terminal choice. Interrupt the next batch before ACK, after ACK before selection and after selection. Compare the next work, remaining budget and final result with uninterrupted execution. Count provider invocations. No selected call repeats. A hidden selected tail defers preparation without consuming another graph attempt, even on the last claim. |
| VE-08 | Persist final-only values, original order, result ID, verdict, timing and citation evidence before settlement. Release compute permits while retaining claim capacity and renewal. A selected terminal decision takes precedence over exhausted attempts and deadline. Preserve sanitized failures without a judgment. | Crash after selection and before settlement. The replacement returns the same result without rejudging, querying a mutable plan or timing it out. Check exact steps, checks, provenance, null versus missing values and original outputs. |
| VE-09 | Token-fenced settlement preserves dispatch, group verdict and PR extraction semantics. Cancellation and principal revocation settle immediately in PostgreSQL and freeze the last pointer. Preserve the missing-SYSTEM error path. | Race revocation with success while Scribe is unavailable. Only the winning disposition publishes. A cancelled run cannot expose a losing judgment or dispatch its Operators. |
| VE-10 | Mark publication pending in the status transaction. Publish by stable execution and lifecycle version, then conditionally clear only that version after ACK. Retry pending rows in bounded background pages after restart. Intermediate versions may coalesce. | Lose the terminal ACK and deliver an older admission ACK last. One terminal fact wins logically, with no graph retry or new result ID. Remove the separate result-delivery retry path. |

Lease loss stops new work and releases waits without retracting submitted
IO. Calls before selection may repeat and incur spend. Keep stable operation
identities and downstream deduplication where supported. No exactly-once
guarantee for external effects. Permanent loss of the only unpublished WAL
volume remains outside [Bifrost durability](../../../architecture/bifrost-design.md#durability-and-visibility).

## Persistent contracts

**VE-11 · Physical layout.** Under `bifrost.verification`, private
`execution_history` replaces the input, event and output tables.
`executions` replaces the result summary and indexes admission and visible
lifecycle changes. Keep `approvals` and `evidence` independent. Inspect the
registered layout and write captures for both modes. A successful direct
call produces one logical input and outcome plus one summary, framed within
existing limits. Progress and renewals produce no discovery rows. Keep File
bytes and GitHub membership at their existing owners.

Both tables use the same immutable `admission_at` UTC day bucket, fixed
before input staging and carried across claims. Use reservation time for
no-input dispositions. This bucket never changes the deadline clock,
which remains PostgreSQL queue `created_at` plus the original timeout. Cluster within tenant by execution and sequence for
history and admission and execution for discovery. Check cross-midnight
retries and keyed IDs. Preserve actual ingest and finish times separately.
Measure finish-window scans without assuming admission pruning.

**VE-12 · Candidate identity.** Use versioned, length-delimited canonical
bytes and domain-separated SHA-256. Bind tenant, execution, revision,
predecessor, admitted root, ordered item types, count and contents. Use a
distinct root domain for the pinned input. Derive the transport identity
from the scoped candidate. Verify full digests, frame ordinals and sequence.
No lease secret in history. Compare golden vectors across supported platforms.
Reorder frames and duplicate them exactly, then change a byte, omit a frame
or substitute a sibling. Only a complete selected chain can run. Defer
unavailable data and unsupported formats using `execution_state_unavailable`
and `execution_state_incompatible`. Distinguish corrupt and over-limit
histories in operator diagnostics. On confirmed corruption block dispatch,
retain all evidence and require recovery of the original verified chain
before resuming. Never reset to empty or a shorter prefix.

**VE-13 · Queue schema.** Add one forward `wyrd-sql` migration named
`verification_progress`. Its first operation renames the existing
`wyrd.verifier_executions` relation in place to `wyrd.verification_queue`.
Apply it through the [normal installation sequence](../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
No separate rename, row copy, alias, manual deployment SQL or edits to
applied migrations. Bifrost's `verification.executions` remains separate.

In the same migration add `accepted_revision` (nonnegative bigint),
`accepted_digest` (32 bytes), immutable `admission_at`, monotonic
`lifecycle_version` and `publication_pending`. Create the tenant-first
partial pending index `verification_queue_publication_pending`. Install
the final constraints immediately. Activated work requires both pointer
fields. No-input cases require neither. Preserve grants, forced RLS,
existing indexes, the cancellation trigger and
`wyrd.notify_verifier_execution_cancelled`. Update stored SQL in
`wyrd.renew_verifier_leases` and `wyrd.complete_verifier_executions` and
all callers together. PostgreSQL retains coordination metadata only.

Advance the lifecycle version and mark publication pending on admission
and actual status changes. Renewals and progress leave the version
unchanged. Inspect the installed schema, returned pairs and pending
query plan. Exercise claim, renewal, notification, single and batched
settlement, release, retries and revocation under two tenants. Reject
invalid pairs at the database boundary.

**VE-14 · Published selection.** Collapse repeated source identities. Select
one current execution per tenant and ID by lifecycle version. Carry the exact
parent, input digest when activated, origin, correlation fields and times.
Only terminal versions carry a selected progress pointer and only a winning
result carries verdict, result ID and timing. Test out-of-order deliveries,
conflicting terminal identities and retirement of the queue row. Conflicts
must surface as integrity failures. Never infer the winner from arrival time.

## Consumers and access

| ID | Required behavior | Observable proof |
|---|---|---|
| VE-15 | Preserve HTTP execution, enqueue, status, binding, details, invocation, publication, input, approval, cancellation, feedback and evidence contracts. Retain existing CLI, MCP, Rust, Python and TypeScript journeys, wait behavior, report and Operator projections. No new wire shape or tool. | Through each shipped surface against a real server exercise its supported positive and negative paths. Verify compact result versus detail, missing detail while pending, cancellation, wait timeout, latest admitted binding and independent dispatch status. Follow the [surface inventory](../../../architecture/wyrd-design.md#L2470-L2600). |
| VE-16 | Dedicated live reads use the queue pair and fixed tenant-scoped SYSTEM statements. Check current parent and sensitive-content permissions. After retirement use the published terminal anchor. Require the exact private File association. | Read while a sibling is visible, while publication lags and after queue and Card deletion. A surviving grant on the proven retained parent permits the same selected values after deletion. Deny another tenant, revoked access, unprovable parents and a same-digest substitute File. |
| VE-17 | Public SQL uses separate authorized input, event, output and summary projections. Enforce each grant independently. Apply [managed-row visibility](../../../architecture/bifrost-design.md#L2660-L2684) before expressions, joins, counts and paging on every tier. No arbitrary SYSTEM queries or raw candidate access. | With disjoint grants, read direct input and outcome on delivery, queued input after published activation, queued progress only after terminal selection, and output only for the result-bearing winner. A summary grant reveals no private data. An output grant does not require raw intermediate access. Check peer and local results agree. |
| VE-18 | Preserve cumulative group input eligibility including staged inputs later refused. Supplied input ACK and direct or winning queued summary ACK schedule activity. Use actual first ingest before the exclusive due-time cutoff and result ID as tie-breaker. Preserve the existing single selection under the scheduling lock. | A first summary ingest at or after cutoff excludes the result. Earlier ingest visible at selection qualifies even if the scheduling ACK arrives later. An invisible earlier ingest can join the next cumulative selection. ACK schedules activity and never backdates or proves visibility. Replayed summaries count once. Incomplete selected detail keeps work pending and retains the five-minute refusal rule. No activity from private candidates. |
| VE-19 | Preserve GitHub delivery as independent private history outside the graph chain. Distinguish normal and cancelled outcomes at the same revision and digest. Use reservation identity for cancellation without input. Keep original report references and safe outcome metadata. | Recheck access and PR generation. Restart with a missing outcome and redeliver. Re-parking cannot replace a recorded outcome. Cancellation can still deliver its distinct update. Neither changes selected progress. |

Expose four independently authorized logical SQL sources. `execution_inputs`
returns the permitted input, `execution_events` authorized progress and
delivery facts, `execution_outputs` assembled detail and `results` the
narrow result projection. Document these sources and grants together.
An output-only reader needs no raw progress grant. The two physical tables
confer no combined access. Evidence and approval grants remain independent.

### VE-20 · Read and wait budgets

Maximum changed data access per operation, including its claim where shown.
A wave is one sequential round of independent reads. Existing authorization,
target, selector, approval, File and dispatch work retains its own limits.
No added client round trip. Each listed client read or invocation uses one
HTTP request per call or page. Internal rows below require none.

| Operation | PostgreSQL statements | Bifrost statements | Waves |
|---|---:|---:|---:|
| Warm direct coordination and recovery | 0 | 0 | 0 |
| First claim including input | 1 | 1, no progress | 2 |
| Reclaim including input and history | 1 | 1 | 2 |
| Discovery page or published terminal detail | 0 | 1 | 1 |
| Active dedicated progress, publication or detail | 1 | 1 | 2 |
| Uncertain selection reconciliation per group | 1 | 0 | 1 |
| Pending publication page | 1 | 1 | 2 |

Capture statements at 1 and 50 items with the real reader. Verify expected
rows, the exercised path and a known lookup on the same probe. Check large
seeded plans and actual pruning for bounded indexed reads without unintended
sorts or full scans. No per-step or per-result lookups. Claim and recovery
budgets exclude later lease maintenance. Inventory every moved or added
PostgreSQL, Scribe, object storage and Vault wait against its authority.
The new conditional update and publication clear run in background groups.

## Resource and installation proof

| ID | Required behavior | Observable proof |
|---|---|---|
| VE-21 | Enforce the queued recovery limits below. Charge input, directory and decoder. Reserve before effects. Protect direct and closure capacity. | At the boundary refuse an impossible plan before activation. During execution stop new effects and select a bounded error on permanent exhaustion. Under temporary pressure preserve work and release superseded buffers. Measure live high-water bytes through drain. |
| VE-22 | Stream the committed chain in descending revision order, retaining only selected frames. Count exact duplicates once. Ignore siblings. Complete validation precedes effects. Recovery, inspection and publication require no physical cleanup. | With a valid chain inside VE-21, add enough duplicates and losing frames to exceed its logical byte allowance in physical input. Resume the same next action once under the original deadline. Bound retained bytes, account for scan and sort costs and reject incomplete reads without advancing progress. |
| VE-23 | Retire settled queue rows only after terminal publication and release of every dependency. Preserve retry identity, retained evidence, source selections and [receipt protections](../../../architecture/bifrost-design.md#L324-L331). Leave history under ordinary Bifrost retention. | Drain two cohorts. Hold and release a dependency and a WAL handoff. Count no eligible queue rows, receipts or reclaimable WAL segments after repeated sweeps. Explain remaining pins, account for unused history bytes and prove that old requests cannot reactivate work. |
| VE-24 | Provision a fresh installation with the final queue schema and only the current verification storage format. No pre-release data import, prior-format readers, dual writes or staged rollout. | Run the repository migration entry point on an empty database and rerun it. Verify one recorded application of VE-13, valid checksums and an unchanged schema. Start the real server on that installation, execute both modes and recover queued work after restart. Read the selected evidence under independent grants. |

**VE-23 retry scopes.** Check each identity within its tenant before
removing its queue row. If the lookup still depends on that row, keep
it pinned. A missing or delayed publication never proves release.

| Origin | Lookup and retention rule |
|---|---|
| Manual, keyed | Keep the subject, actor and key holder with its request digest for indefinite replay and conflict detection. |
| Manual, unkeyed | A new submission gets a new identity. After all pins release, inspect the original ID through its published terminal anchor. |
| Schedule | Preserve the binding and occurrence window lookup. Cursor movement alone does not prove duplicate admission is impossible. |
| Group | Preserve the binding, group and selection digest lookup and previous verdict. Consuming a pending generation alone does not release them. |
| Pull request | Preserve the Repository and PR generation, frozen members, explicit review key lookup and independent delivery outcomes. A superseded generation can still answer a keyed retry. |

**Queued recovery limits.** Cap the canonical selected history per execution
at **32 MiB (33,554,432 bytes)** and **50,000 logical events**, including
input and terminal decision. One event is one logical fact, independent of
batching or framing. Count encoded headers and framing toward bytes. Keep
**64 KiB (65,536 bytes)** inside that limit and room for a terminal event
until finalization. Ordinary work can consume at most 33,488,896 bytes and
49,999 events. The terminal decision may consume the reserve. Charge any
additional final-only data before effects. A failure must fit the reserve.

Apply the limits to queued recovery only. Use existing immutable File
references for large payloads and count their encoded references. Existing
per-value limits still apply. No new configuration, direct execution limit
or change to evidence retention. Verify exact fit and one byte or event over
each boundary, including a terminal error at full ordinary capacity.

Use the operation's enforced maximum output size, including encoded framing
and any final-only fields, for a variable result. A File-backed value charges
its bounded descriptor. If no safe bound fits, do not authorize the effect.
The queued recovery allowance never expires retained evidence.

For each dimension enforce this bound before effects.

```text
selected + frozen + pending + next worst-case addition + terminal reserve <= limit
```

Count input, framing and final-only data once. Rebuild counters from the
validated chain. Charge all live buffers, including transient duplicates,
decoder state and selected frames, to the shared memory governor. The
32 MiB and 50,000 events bound selected history per execution. They do
not bound physical scan volume or grant every claim a private memory pool.

A resource-limited or incomplete stream cannot authorize dispatch or
publication. Discard partial results, report the cause privately and
defer under the original pointer, attempt budget and deadline. Keep
cancellation available. A failed query alone proves neither corruption
nor logical exhaustion. Persistent storage pressure can delay recovery.
Never reset history, retry from a shorter prefix or wait for compaction.

## Proving improvement

**VE-25 · Normal TDD lanes.** Write behavioral checks before each production
change. Record which pass today and which expose the intended improvement.
Use the same inputs and flush schedules on both engines.

- **Storage efficiency.** Compare encoded bytes at increasing depths with
  separate and coalesced flushes. Bound selected bytes by the input, distinct
  new values, final-only data and fixed per-entry, frame and revision overhead.
  Decode each fact once. A large early value followed by small updates exposes
  repeated snapshots.
- **Metadata and retirement.** At fixed concurrency vary depth. Measure
  fixed queue metadata separately from payloads, cumulative WAL, unused
  candidates and retained evidence. Prove release using the two cohorts.
  Report measured differences even when metadata increases.
- **Durability.** Exercise the failure boundaries above with real Scribe
  and PostgreSQL. A successful response without comparison of reconstructed
  outcomes and calls cannot establish safe recovery.
- **Simplicity.** Inspect two core tables, zero new coordination tables and
  one evaluator. Verify constant read counts across graph depths. A smaller
  table count alone cannot establish simpler execution.

**VE-26 · L1 comparison.** Pin the original engine at
`d7d81b501930508cdf38680e3ef962417d508d2a`. The first test-only change
extends the [verification suite](../../../benchmarks/README.md) on this
base. Record that clean test-only commit beside the base SHA in the evidence.
Keep runtime changes out of it. Use the identical harness on the integrated
refactor. Retain existing direct cases and add missing coverage for matched
direct and queued single-step and canonical multi-step workloads.

Run **both** full clean, unprofiled `mise run benchmark:l1:verification`
sweeps at the end, before acceptance. Run the test-only commit first and the
integrated commit second on the same host with identical fixtures, load,
resources and configuration. Do not delay engine work for a baseline run.
Keep ordinary test-first checks in their owning tasks. Save both VALID
records, summaries, host identity, commit IDs and per-case deltas.

| Comparison with the same baseline case | Acceptance |
|---|---|
| Queued capacity, single-step and multi-step separately | At least 5% more unique durably settled executions/s in each workload |
| Direct throughput | At least 100% of baseline completed responses/s per case |
| Direct and queued p99 latency, server CPU ms/completion and peak server RSS | Each at most 100% of the corresponding baseline value per case |

No regression allowance applies to verification runtime. Compare each
case with itself using unrounded evidence. Use the same measured windows,
fixture, limits and load for each comparison. Compare absolute values
when a baseline is zero. Opening RSS is context. Refusal and loss fractions
may never increase. Unaccounted work, missing detail or a growing backlog
invalidates the comparison. Neither build speed nor another workload can
offset a failure. Require both queued cases to reach 105% independently.

Use capacity cases for the queued throughput claim. A fixed offered rate
can hide available capacity. Report opening and peak server RSS, server CPU
including background work per completion, and p99 request-to-result or
submission-to-settlement latency in both modes. Keep queued costs visible
separately from throughput. Credit only unique executions with the expected fixture verdict and
complete detail. Check result identity and reconstructed contents after
drain, outside the timing window. Unexpected outcomes invalidate the run.
Exclude submission
ACKs and retries. Reconcile offered, refused, settled and drained work.
Count completions inside the harness measurement windows, dividing their
sum by total measured seconds. Report drain-only settlements separately.
Exclude warmup work. Require the suite's integrity and refusal checks and
no increase in the refused fraction versus the matched baseline. Loss or
growing backlog invalidates a claimed gain. Never
average away a failing workload. Missing, invalid or inconclusive measurements
cannot pass. If histogram precision or variation leaves a threshold uncertain,
repeat the matched comparison and retain every result. Conflicting or
unresolved comparisons remain inconclusive. Never select the best run.

## Approval

The maintainer approved revision 7 on 2026-12-23. VE-22 replaces physical
repair with bounded selection during reads. VE-23 preserves queue, receipt
and WAL retirement and drops the promise to reclaim abandoned or duplicate
history. Evidence retention, authority, durability and performance limits
remain unchanged.

Revision 6 (2026-12-22) established the installation scope. No prior verification
format shipped. VE-13 and VE-24 now require one forward migration on a
fresh installation. This supersedes the prior upgrade and compatibility
requirements. VE-30 starts from the combined server and Vortex source.
[Integration order](design/handoff.md#delivery-order-and-evidence) and
[resource accounting](design/growth.md) describe the eight-task plan.

Revision 5 (2026-12-21) established the four-crate ownership boundary,
infrastructure contracts and per-case no-regression rule. Revision 4
(2026-12-15) approved the queue rename, SQL visibility and group cutoff
semantics. Earlier revisions defined the recovery limits and deferred
both runtime sweeps to integration. No implementation or measured
performance result is asserted.
