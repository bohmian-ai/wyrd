# Self-contained verification engine

Status: finalized

The maintainer approved the four-crate design, the [three-way ownership
boundary](#ownership) and the [direct recording policy](#3-direct-execution).
[Revision 7](../spec.md#approval) approves the behavior and ownership.
The [Rust signatures](interfaces.md) guide implementation.

[Interactive architecture and execution flows](diagram/architecture.html) · [Architecture SVG](diagram/implementation-diagram.svg)

## Problem and outcome

A developer changing retry or recovery today has to understand both
[graph execution](../../../../crates/vala/vala-verify/src/blocks/engine.rs#L268)
and the server's [attempt loop](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1625).
The server also owns [live mutations and flushing](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L373-L488).
Replacing a database with an in-memory implementation still leaves the
server in charge of what to resume. That prevents an independent engine
build from proving the most important failure case.

The maintainer requires a self-contained `VerificationEngine`, a server
that supplies infrastructure and routes, and separate Vala crates for
faster focused builds. A developer must be able to submit a graph, stop
after an acknowledged and selected model answer, construct a fresh engine,
resume and obtain the same result with one model call, without building or
starting the server. Run that same logic under real lease loss in production.
The server's internal package layout has no bearing on this design.

## Ownership

| Owner | Responsibility |
|---|---|
| Server crates | `wyrd-server` composes infrastructure. `wyrd-server-verification` hosts the engine, exposes routes and binds the execution, recording and queue adapters. The host enforces authority and operates shared workers, workspaces, gateway, storage and fenced transactions. |
| `vala-verify` and its three supporting crates | Own the complete verification execution engine. Vala defines the resource interfaces, selects and constructs executors, runs the graph, decides what to record and recover, and determines the requested settlement. |
| Skald | Owns reusable Agent execution primitives, including prompt rendering, model interaction, the tool loop, conversation management and compaction. It has no verification dependency. |

For a new behavior, put verification-specific decisions in Vala, reusable
Agent behavior in Skald, and resource provisioning and enforcement in the
host. A change in one domain reaches another only when their shared
contract changes.

## Design decision

Use four verification crates. [Ownership, interfaces and refactor](engine.md)
defines the target dependency graph, direct and worker entry points,
failure behavior, source moves and build proof. Read it together with
sections 1–11 below. The engine owns the execution protocol. The server
supplies authorized capabilities and enforces durable commits. A queue
commit after Scribe acknowledgement selects recoverable progress.

| Question | Owner |
|---|---|
| What runs next and which result is justified? | `vala-verify-eval` |
| What must survive and how is it reconstructed? | `vala-verify-history` |
| When can work resume, retry, park, settle or publish? | `vala-verify` |
| Who creates and selects action and check executors? | `vala-verify`, including lazy Agent construction |
| Who maps verification inputs to the Agent, binds declared tools and interprets its response? | `vala-verify-agent` |
| Who drives the model and tool loop? | Skald through the authorized gateway and tool handles |
| Who runs Python workers and provides workspace, model and memory capacity? | Server infrastructure |
| Who may act, which resources are available and did a fenced write commit? | Server adapters, PostgreSQL and Bifrost |

The server imports the engine and supplies resources. The engine imports
the Agent adapter and chooses which executor a declared block requires.
This makes Skald a transitive dependency of the lifecycle crate. Evaluation
and history remain independently buildable. A new check using existing
capabilities requires no server dispatch change. See [one Agent check](engine.md#one-agent-check)
and [how to prove isolation](engine.md#evidence-of-success).

## Scope and authority

Keep the maintainer's incremental history and queue selection decisions.
Preserve one evaluator, the two core tables, direct response behavior,
tenant isolation and the [recovery inventory](reconstruction.md).
Keep grants, group timing, resource limits and fresh installation in the
[handoff](handoff.md). No new service, public engine API over the network,
SDK behavior, UI workflow, generic Bifrost transaction or additional
migration. The [generic transaction proposal](withdrawn/conditional-append-proposal.md)
remains withdrawn. [Research](research.md) describes the starting system.
Numerical examples are arithmetic, not measured improvements.

The [implementation handoff](handoff.md#authority-before-implementation)
links the six governing architecture documents.

## 1. Replace cumulative snapshots

[RunState](../../../../crates/wyrd/wyrd-server-verification/src/state.rs#L373-L488)
already coalesces changes. Today a flush freezes all accumulated state. For
four separately flushed equal-size outcomes it writes A, AB, ABC, ABCD.
Write A, B, C, D instead. With 1,000 one-KB outcomes this removes 499,500 KB
of repeated bodies before encoding, metadata and compression. Coalescing
reduces the current cost. Never size the redesign from this worst case alone.

Retain one evaluator and its live state. Replace the queued persistence
adapter with a bounded collection of new facts and a deterministic fold,
using the [minimum inventory](reconstruction.md#what-must-survive). Every
mutation affecting recovery or inspection has a fact, a derivation or an
explicit exclusion. No repeated full snapshot, cumulative directory or
assembled output copy. Retain final-only fields and original ordering.
Plan and source changes cannot silently change the reconstructed verdict.

## 2. Physical layout

| New physical destination under `bifrost.verification` | Replaces | Grain |
|---|---|---|
| `execution_history` | `execution_inputs`, `execution_events`, `execution_outputs` | Private direct input and outcome, or queued input and immutable candidate batches, plus independent GitHub delivery facts |
| `executions` | `results` plus discovery fields from input and lifecycle events | Narrow append-only facts for admission, externally visible transitions and selected result summary |

Keep `approvals` and `evidence` independent. Four physical verification
tables in total. Keep File contents, GitHub membership and audit at their
owners. Retain exact references in history. No public raw union of grants.

History uses tenant, immutable execution ID, original admission bucket,
format, kind, sequence, digest, predecessor and ordered entries. Distinguish
direct records explicitly. Index facts carry the same routing identity, exact
authorization parent, origin, correlation fields, source identity and order,
effective and recorded times, lifecycle status and, where applicable, selected
digest, admitted input digest, result ID, verdict and timing. Exclude inputs, tool outputs, private
evidence and recovery details from discovery. Cluster history by tenant,
execution and sequence within admission bucket. Cluster discovery by tenant,
admission and execution. For both tables use one non-null physical time
column, `admission_at`, bucketed by UTC day. Freeze it with the original
input before staging. Carry the exact accepted timestamp on the queue
row and return it on claim. A later retry uses the selected input's value,
never the queue creation date or a timestamp inferred from the ID. For a
no-input disposition use the original queue reservation time. Keep actual
ingest and end time separate. Finish-only queries cannot assume admission
partition pruning. Check actual scan bytes and stats across midnight.

Return one logical execution per ID. Collapse identical deliveries by stable
source identity. For queued work the committed terminal disposition outranks
all earlier lifecycle facts, even a late admission. Use the [queue lifecycle version](handoff.md#statement-and-wait-budgets)
for repeatable intermediate transitions, never scan order or wall-clock
arrival. Conflicting terminal identities are integrity errors. A candidate
alone is never proof of admission, progress, success or publication.
Restore existing grants through separate input, progress, output and summary
projections. Enforce tenant, current parent access and each contributing
permission before filtering, counting, paging or returning data. The trusted
reader can assemble a granted output without exposing intermediate facts.

## 3. Direct execution

Resolve the same eligible plan from warm caches. After authorization the
engine asks the recording adapter once for capacity for this execution.
A slow writer or growing backlog alone never delays or refuses a call.
If the adapter cannot admit the complete recording within its bounded
capacity, return the existing staging-full error immediately, before any
model or tool call. Never wait or retry for space on the direct path.
Other authorization, policy, deadline and compute limits still apply.

The adapter owns the item count and byte controls. Its opaque reservation
covers the input, outcome and summary together. A later delivery failure
is counted and reported without changing the completed verdict.
Execute any supported graph depth in
memory without RunState, leases or progress. Transfer the input and complete
outcome to history and the narrow summary to discovery through the outbox.
Return independently of durability. Preserve existing response, admission,
loss reporting and error behavior. Frame large direct records within existing
limits without concatenating input and output into a new oversized buffer.
Release permits on every exit. Detail can lag the summary. Never fabricate
missing detail or turn a direct execution into resumable work.

## 4. Queued admission and processing

1. Preserve existing tenant and principal checks, scoped request identity,
   pinned Verifier, subject, parent, selector, origin and admission digest.
   Persist the exact input through ordinary Scribe before committing queue
   admission and returning 202. Activation selects the input at revision zero.
   [Reservations and refusals](handoff.md#admission-and-delivery-exceptions) may have no input.
   A retry of the same admission returns its original identity and
   never resets an advanced pointer. An orphan input cannot activate work.
   Preserve schedule, group, PR and retry rules and original deadlines.
2. [Claim](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L415-L453)
   returns token, expiry, admission coordinates and selected pair together.
   The queue adapter enforces renewal, cancellation and takeover. First claim
   resolves only the selected input. On reclaim follow section 7.
3. Evaluate in memory. Freeze one coalesced batch at a time per execution.
   Further independent changes accumulate under the byte budget. Reserve
   capacity before allocating or dispatching work. Keep the frozen bytes
   unchanged across retries. The engine’s background writer uses the recording adapter to stage them to Scribe,
   waits for its existing durable acknowledgement and requests selection
   through section 5. Only after selection release that batch and allow
   the next durability barrier to pass. Ordinary graph dependencies use
   memory only. No SQL per graph node. Flush and select through the latest
   required fact before [retry, defer, park](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L580-L628)
   or terminal settlement. Preserve wake rechecks, File completion, evidence
   and publication acknowledgement obligations. Lease loss or cancellation
   stops the stale writer without waiting for a new selection.
4. Persist the exact terminal decision through the same protocol, including
   final-only fields, delivery identity and selected result ID. Release
   compute resources, retain claim capacity and lease renewal through delivery
   and settlement. A replacement reuses the decision. Validate the final recipe before
   freezing it. The selected chain contains every detail and all summary
   fields. Its Scribe ACK plus pointer commit replaces the [separate result
   write and ACK](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1740-L1789).
   There is no third copy. Before selection a missing ACK follows progress
   reconciliation. After settlement a missing summary ACK leaves publication
   pending, never a graph retry. Replace the old `result_undelivered` branch
   and test both cases.
   A selected terminal decision takes precedence over deadline or final
   attempt exhaustion on reclaim. If history lags, defer preparation without
   consuming another graph attempt. Never replace an unseen decision with
   timeout. Apply exhaustion only after confirming no terminal was selected.
5. The existing token-checked settlement chooses the winner and preserves
   Operator dispatch, grouped verdict and PR semantics. Failure without a
   judgment retains the sanitized reason. Cancellation or revocation commits
   immediately, freezes the current pointer and overrides any undelivered
   success. Preserve the no-SYSTEM error path and cancellation before work.
   Never wait for Scribe inside revocation.
6. Mark terminal publication pending in that same queue transaction. Publish
   the winning narrow lifecycle fact after commit under a stable identity
   derived from tenant, execution and terminal transition. Reuse a bounded
   queue sweep on restart or failed delivery. Clear pending only after ACK
   for that exact winner. Resolve summary data from the selected record in
   a set read if needed. The selected header supplies the original root
   digest even after revision zero. Missing headers leave pending intact. No second queue, payload column or re-execution.
   Use the same versioned pending bit for all published status changes.
   Terminal supersedes a delayed admission for discovery and carries the original admission fields.

## 5. Progress pointer and acceptance

Name the existing PostgreSQL queue `wyrd.verification_queue` in place within
the single `verification_progress` migration. It remains distinct from Bifrost discovery. Extend its
tenant-scoped row with
`accepted_revision` (nonnegative bigint) and `accepted_digest` (32 bytes).
The pair is jointly present for activated executions and jointly absent
for no-input cases. It is the only progress reference. [VE-13](../spec.md#persistent-contracts) specifies the immutable
routing timestamp, lifecycle version, pending bit and tenant-first sweep
index. These are fixed per row. Lifecycle fields change on
status transitions and publication, never on every progress flush.
Reuse existing queue identity, status, timing, result and error fields.
Never persist lease secrets in Bifrost. No new PostgreSQL table.

Use a versioned SHA-256 digest over domain-separated canonical bytes with
explicit lengths and ordering. Bind tenant, execution, format, revision,
previous digest, admitted root digest for non-root batches, item count,
item kinds and bytes. Revision zero covers
the original input and pinned identity with a distinct domain. Use the full
digest for comparison, derive the transport batch identity from the scoped
candidate, and never hash an unordered map or unstable serialization. Verify
golden vectors across supported platforms. An identical retry can create
physical duplicates after receipt expiry. Count one logical candidate.

After Scribe ACK the queue owner performs one conditional update per
independent execution in a batched statement. Match tenant and execution,
running status, current token, unexpired lease by PostgreSQL statement time,
previous revision and full prior digest. Require next revision exactly prior
plus one. Return applied identities. Never hold progress or publication locks across storage IO.
A rejected match stops that writer independently. On uncertain commit,
resolve the current pointer and owner together before further dispatch.
Matching new pair proves selection. Retry the unchanged update only from
the identical predecessor while authorized. Lost ownership stops work even
if the write succeeded. Never rebase a conflicting candidate.

**Saved means the queue pointer committed after Bifrost ACK.** Bifrost owns
the bytes. The queue chooses which history counts. This is deliberately two
ordered commits with a possible orphan between them. It provides no atomic
cross-store commit and no exactly-once guarantee for external effects.

## 6. Crash and takeover behavior

| Interruption | Required outcome |
|---|---|
| Crash before durable append or lost append reply | Recover the old pair. While still authorized retry identical bytes. Unselected work may repeat. |
| Append acknowledged, queue update never commits | Candidate remains private. Resume the prior selection. Charge orphan bytes. |
| Queue commit succeeds, reply lost | Reconcile the pair and ownership. A replacement sees the new selection. Never apply the same revision twice. |
| Reclaim races progress | PostgreSQL orders both on one row. Either the new claim inherits the advance or the old token loses. Late Scribe IO cannot change selection. |
| Same revision, different payloads, receipts expired | Both may exist physically. Follow only the full selected digest and predecessor chain. |
| Read hides a selected record | Defer without effects or resetting the pointer. Retry under original deadline and attempt policy. |
| Corrupt, unsupported or oversized chain | Fail closed with distinct stable reasons. No fallback to an older prefix. |
| Terminal selected before worker death | Resume delivery and settlement using the original result, without graph evaluation. |
| Cancellation races settlement | Only the committed winner publishes terminal status. Never dispatch a losing success. |
| Terminal publication or its ACK lost | Retry from pending queue state with identical source identity. Deduplicate before counts and reads. |

Reuse stable operation IDs and provider deduplication where supported.
A paid call completed before selection may run again. Do not reconstruct
unrecorded spend. No change to the existing WAL failure domain. Permanent
loss of the only unpublished volume cannot be repaired by a digest.

## 7. Reconstruction

Start from the claim’s committed revision and full digest. After queue
retirement use the published terminal pair. Read one bounded tenant set
by admission bucket, execution and revision ceiling. Request execution
order and descending revision within it. The storage layout alone cannot
guarantee order across files. First claim needs just the input.

For example, if revision 3 names D at revision 2, accept D once even when
storage returns C, D and another copy of D. Ignore C. If D is missing,
wait for D. Never resume from C or an earlier prefix.

In `vala-verify-history`, consume each revision across batch boundaries.
Retain only the expected digest’s frames by ordinal. Verify duplicate
bytes agree, the frame set is complete and its canonical digest and
scope match. Only then follow its predecessor down one revision. Check
the exact admitted root. A conflicting copy under a selected identity
is corruption. Unrelated private delivery facts stay outside this chain.

Require a successful, complete query and valid chain before exposing a
result or running an effect. Discard partial reads. Defer incomplete
visibility and resource pressure, distinguish unsupported formats and
corruption, and recheck ownership before dispatch. No per-revision
queries, secondary index of losing candidates or physical cleanup step.

Fold the selected entries forward into the live state. Restore original
deadlines, attempt and spend accounting, releases, routing, frozen fanout,
tool publications, exact File references, outstanding approvals and evidence,
Agent continuation changes, explicit clears and terminal choice. Derive
readiness and indexes. Never replay a recorded provider call. Release values
after their final use. A wide join can require linear live memory. Compare
the original public result with its reconstruction including nulls, ordering,
citations and private access boundaries. See [terminal details](reconstruction.md#why-a-terminal-result-id-alone-loses-data).

[Dedicated active inspection](handoff.md#reads-and-grants) anchors to the live queue pair. Once settled, use the
terminal publication's pair after queue retirement. Missing or lagging
publication yields the existing pending or unavailable behavior. A winning
cancellation never exposes a candidate judgment as its result.

## 8. Batching and ownership

Borrow [ordered batched processing](https://docs.tigerbeetle.com/coding/requests/)
and [journal-based reconstruction](https://restate.dev/what-is-durable-execution).
Keep [Scribe group commits](../../../../crates/vala/bifrost-ingest/src/scribe/shards.rs#L622)
unchanged. The queue owner batches ready, acknowledged candidates across
independent executions with bounded capacity and stable row order. Never
wait to fill a batch. One fresh request per execution at a time. On SQL
transaction failure reconcile the group before retry. A stale token affects
its own row only. Keep coalescing, lease renewal, settlement and direct
outbox capacity available under backlog. No Scribe callbacks into Wyrd SQL,
new partition leader, consensus system, generation watermark or stream head.

## 9. Storage, latency and retirement

R selected batches after input cost R ordinary append acknowledgements and
R additional successful queue updates, including the terminal selection.
At 1,000 executions/s and R = 4 that is 4,000 progress mutations/s, plus
lifecycle publication bookkeeping, contention, renewals, retries and cleanup.
Grouping shares commits but retains one extra sequential PostgreSQL stage
per save. Direct adds zero waits. Shared saturation can still affect direct.
Charge live buffers, selected frames, decoded state, pending and frozen
batches, terminal reserve and transient bytes for skipped rows. Use the shared
memory governor. Cap queued history at 32 MiB and 50,000 events, reserving
64 KiB within the cap for terminal failure. Use immutable File references
for large values. Stop admitting
new work before exhausting closure and direct reserves. Never silently
truncate history. [Bounded recovery](growth.md#preventing-recovery-from-getting-stuck)
limits what Vala retains. Oracle can still scan and sort additional rows.

Queue retirement waits for terminal publication, resolution of dependencies
and proof of scoped retry identity. Never expire the only proof. This change
leaves physical storage maintenance unchanged. Abandoned writes and exact
duplicates can remain indefinitely. Measure their cost separately from
selected history before considering a separate Bifrost change.

## 10. Proof and installation

Add [standalone execution and build proof](engine.md#evidence-of-success) to
the [four test-first checks](handoff.md#proof-required-in-the-spec-and-tasks).
Require [VE-26](../spec.md#proving-improvement) in the [L1 suite](handoff.md#l1-verification-benchmark).
Prove storage and recovery properties in normal tests. Measure direct
and queued performance separately on identical single-step and multi-step
workloads. A smaller table count alone cannot establish an improvement.

## 11. Decision and tradeoff

Select explicit queue-owned progress. The additional queue update buys a
known recovery target and fences the prior owner even after Scribe forgets
a batch. Latest-readable recovery saves that update but can replay accepted
work from a hidden tail. A separate Bifrost head adds another owner and
cannot check a verification lease alone. A cache cannot prove a missing
revision never committed. The tradeoff is the second commit, orphan storage
and queue contention. Do not claim a throughput improvement before evidence.

Keep the engine independent of the host by making the acknowledgement,
selection and settlement boundaries explicit in [its interfaces](engine.md#infrastructure-contracts).
The cost is a typed boundary and a second implementation for isolated
tests. Real storage journeys remain necessary to prove durability.
