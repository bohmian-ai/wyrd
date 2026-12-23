> **Withdrawn.** This historical alternative is excluded from the [agreed design](../notes.md), specification and tasks.

# Workflow B · Verification reconstruction


[Current design](../notes.md) · source baseline `d7d81b501`.
The [current contract](../../../../../architecture/wyrd-design.md#L2760-L2847)
governs production until the specification and authority changes are approved.

## Decision

The [hybrid architecture decision](hybrid.md) retains PostgreSQL queue
ownership and sets the conditions for adopting the ordered write path.

The [standalone Bifrost decision](bifrost.md) owns the storage contract.
The [multi-step example](fencing.md#one-evaluator-two-contracts) shows both modes.
No Bifrost transaction reads a verification queue row.

Use **two core physical Bifrost tables**. One retains the facts needed to
explain an execution and resume queued work. The other makes discovery and
verdict analytics cheap. A running worker keeps its state in memory.
Reconstruct only on recovery or authorized detail reads. Keep a single
VerificationEngine for direct and queued work. PostgreSQL coordinates
admission, leases, cancellation, deadlines and acceptance fences. No other
database, second log service, partition leader or application WAL replica.

The test for storing a fact is whether losing it changes a future action,
budget, decision, authorization, delivery or promised evidence. The test for
a projection is whether a common query would otherwise replay many histories.
The one justified projection is searchable execution metadata.

## What the two systems teach

[Restate's explanation](https://restate.dev/what-is-durable-execution) places
persistence at meaningful actions. Its [action API](https://docs.restate.dev/foundations/actions)
records nondeterministic results for reuse. A local mutation or an engine
scheduler tick need not become an event. Recording only at the end of an
Agent block cannot recover an earlier tool call inside that block.

[Temporal's article](https://temporal.io/blog/what-is-durable-execution)
explains the separation of recoverable application progress from reporting.
Its [event history](https://docs.temporal.io/encyclopedia/event-history)
supports deterministic replay. [Continue-As-New](https://docs.temporal.io/workflow-execution/continue-as-new)
explicitly addresses long histories by carrying relevant state forward.
[Activity idempotency](https://docs.temporal.io/activity-definition#idempotency)
matters when a provider succeeded before completion reached the engine.

For Wyrd, fold versioned facts into the pinned graph's state. Do not replay
arbitrary user code, ask a model again to reconstruct a judgment, or execute
the latest Verifier definition against old inputs. Neither reference system
dictates a SQL table count. Existing [Scribe group commit](../../../../../crates/vala/vala-bifrost-redux/src/scribe/shards/volume.rs#L1-L11)
already amortizes sync and fence work across independent writes. Keep that
mechanism and bounded buffers. Do not serialize graph evaluation globally.

## Physical layout

| Physical table | Grain and keys | Stored content | Consumers |
|---|---|---|---|
| `bifrost.verification.execution_history` | Queued batches have consecutive revisions and ordered entries per tenant and execution. Direct records have no revision. | Version, exact authorization parent, execution identity, typed facts and their inline values or existing immutable File references. | Queued recovery and authorized inspection, result assembly and evidence. Raw storage is internal. |
| `bifrost.verification.executions` | Narrow append-only records per tenant and execution for admission, externally visible lifecycle changes and result publication. Each has a stable source identity. | Origin, exact parent, correlation dimensions, recorded and effective times, lifecycle order, selected result ID, verdict and timing when applicable. No private payload. | One current execution relation, search, reports and aggregates. Never used to decide which block runs. |

History is the authority for accepted execution decisions and payloads.
Queue commits own live scheduling and cancellation. The index repeats a few
keys and selected scalar values intentionally. It has no evidence, activation
authority, tool data or recovery state. No index write for a completed step,
turn, checkpoint or tool call. A successful direct call can publish a single
completed index fact. A queued run can have multiple index rows. Provide
one row per execution through a Bifrost relation that folds these small rows
by source order, never by latest wall time. Never count physical rows as runs.
Use the exact selected result. A delivery is not a completed queue transition.
An unresolved input or refused PR member cannot activate work.

For discovery, retain input time as a stable partition key on index rows,
carried from admission, including cancellation. Cluster by tenant, execution
and source order within the partition. Preserve end time for finish-window
analytics and verify pruning separately. For history, keep an execution's
records together by stable admission bucket, tenant, execution and revision.
Pass the bucket through the claim. Use execution ID pruning for ID-only
lookups. Physical sorting is an optimization. Validate logical sequence even
when rows arrive out of order. Verify the physical plan and bytes read before rollout.

Keep the [existing approvals and deferred evidence owners](../../../../../crates/vala/vala-bifrost-redux/src/tables/verification/mod.rs)
for independent callers, grants, fanout and admission. History records the
occurrence and accepted IDs. Never copy their bodies per consumer. This is
**four verification tables in total, two core plus two specialist**. File
bytes and GitHub review membership retain their existing ownership.

| Core options | Decision |
|---|---|
| One mixed physical table | Possible behind private, typed projections. Every broad scan must distinguish high-volume private progress from lifecycle facts. It also couples grant, layout and expiry choices. The current public table grant cannot safely expose this union. |
| Two, history and index | Selected. Group by execution for recovery and by admission window for discovery. Pay only lifecycle writes and accept eventual index visibility. |
| Three, additionally split inputs or outputs | Input belongs at the start of history. A separate output either repeats recorded values or requires readers to chase references. Separate only if access, retention or measured read cost demands it. |
| Current four core tables | Valid for independently granted SQL surfaces and self-contained output reads. [Today](../../../../../architecture/bifrost-design.md#L467-L535) these separate admission, progress, sensitive detail and summary. They do not prevent repeated full-state serialization. Keeping today's physical boundaries is preferable if the new logical access contract cannot be delivered. |

## What gets written

**Direct.** Resolve, reserve bounded staging capacity, run the shared graph
in memory, transfer the existing input and final outcome to the outbox and
return. A background writer persists one logical direct record containing
the declared input once and the final decision and detail once, then the
narrow index record. Use existing bounded framing if input plus output
exceeds one row. Do not concatenate large buffers or impose a new combined
limit on the caller. No step history, durable admission, replay or synchronous
handoff. A crash after return may lose staged data. Preserve observable loss
accounting, backpressure and zero added warm SQL, Scribe, Vault or object
storage waits. A shared writer can still affect direct latency indirectly.

**Queued.** Accept one immutable start with exact pinned identity, activation
and original declarations or selector. Keep [input acknowledgement and
queue commit before 202](../../../../../architecture/wyrd-design.md#L2695-L2717).
Use the same idempotency scope, PR, group and schedule rules. First claim
reads the required input but no progress history. Append only changes.
The [minimum inventory](../reconstruction.md#what-must-survive) covers the
following distinctions.

- Record attempt identity including item, iteration and occurrence, releases,
  spent budgets, typed settlements, source dependencies, fanout choices
  and speculative decisions. Derive readiness, counters and lookup maps.
- Capture the actual model or tool result needed for resumption, stable
  call identity, publication receipt and exact File associations. Store
  Agent continuation changes once. Discard superseded turns from live state
  when a compaction fact is applied. Do not confuse live pruning with deletion
  of retained evidence.
- Record parked waits, accepted evidence and approval identities. Restore
  the original deadline, never a fresh duration. Keep only meaningful changes
  to mutable counters and waits, including explicit clears.
- Choose the result ID, verdict, timing and terminal status once. Preserve
  plan order and [final-only values](../reconstruction.md#why-a-terminal-result-id-alone-loses-data)
  such as captured outputs, added citation evidence and uncheckpointed
  judgments. Refer to selected producers only where selection is ambiguous.
  Do not serialize the entire outcome again. Failure without a verdict
  retains the sanitized failure. Queue cancellation before a first step
  still has a retained lifecycle record.

**Acceptance and effect boundaries.** One background writer freezes new
facts under a stable tenant, execution and revision identity, with deterministic
entry order and payload on retry. No full-state diff or list of prior values.
Coalesce independent completions. Run unrelated work in parallel. For queued
work, before launching an external effect that depends on a new nondeterministic
decision, await acceptance of that decision and the stable intent for the
effect. Batch ready intents together. Where the exact request identity is
already durable, no additional intent write is necessary. Pure computation
can proceed speculatively. Persist wait and terminal decisions before
releasing custody. This strengthens today's asynchronous queued semantics.
Sequential effect chains can incur additional Scribe waits. A verification
that cannot expose its internal tool boundaries can promise block-level
recovery only. Use provider idempotency where supported. With ambiguous
success and no provider deduplication, retry may repeat an effect. Never
promise exactly-once external execution.

**Completion.** The terminal history batch is the durable result detail.
The worker can emit the summary from memory after this batch is acknowledged.
Wait for the result index acknowledgement, then settle under the queue lease.
Retain the [current compute release and lease boundaries](../../../../../architecture/wyrd-design.md#L2796-L2815).
A replacement worker re-emits the same summary from history on a lost reply.
Keep a distinct post-commit lifecycle fact for the settlement winner. A
cancelled attempt's published result cannot override cancellation. Publish
queue transitions from the existing coordination owner with stable ordering.
Keep enough coordination metadata to retry a missing lifecycle publication
before queue cleanup. An index delay means stale discovery, never permission
to execute again. Reconciliation uses the queue for queue-only decisions
and history for outcomes. No per-step dual writes.

## Findings on the three risks

### 1. Directory growth

With one new immutable fact per flush, full directories emit
`n(n+1)/2` references. A fixed revision header plus new facts grows linearly
in encoded changes. A terminal selection can include a final ordered list
once. Repeated fields inside an Agent transcript would reintroduce the same
problem, so record new turns and explicit truncation, never a cumulative
prompt at each turn unless independently required as evidence.

| Flushes | Cumulative references | At an illustrative 32 bytes each | New facts in ordered history |
|---:|---:|---:|---:|
| 100 | 5,050 | 161,600 B | 100 |
| 1,000 | 500,500 | 16,016,000 B | 1,000 |
| 10,000 | 50,005,000 | 1,600,160,000 B | 10,000 |

This counts directory overhead only. It is arithmetic, not a measurement
of compression, storage use, I/O or execution speed.

### 2. Recovery and a missing tail

A stream alone trades cheap writes for potentially unbounded recovery.
[Verifier limits](../../../../../crates/wyrd-spec/src/card/verifier/mod.rs#L105-L122)
cover concurrency, Agent calls and deadline. They do not demonstrate a
total encoded history bound. [Today](../../../../../crates/wyrd/wyrd-server/src/verification/inputs.rs#L283-L314)
the newest visible revision can trail acceptance. A sequence check finds
a hole in the middle but cannot discover a missing final record.

- **Bound the work.** Start with a finite per-execution history budget in
  both encoded bytes and entry count, plus decoded memory accounting.
  Reserve enough for terminal failure and settlement. Check remaining
  capacity before dispatch, including an upper bound on each in-flight
  return or a permitted File reference. An execution exceeding the supported
  envelope receives a typed limit failure before further effects. Never
  silently truncate or retry from scratch. Establish the numbers against
  supported workloads before approval. This is a new limit. Do not shrink
  currently supported journeys to make the design pass. For genuinely
  unbounded workflows use a new explicitly linked continuation carrying
  only live facts, as a separate requirement. No routine full snapshots.
- **Establish the accepted end.** Use [conditional takeover](bifrost.md#two-workflows-in-this-packet).
  A replacement verifies the visible prefix, revalidates the lease and
  conditionally appends a takeover marker at its end before new effects.
  If an unseen revision won, read through the returned head and retry
  under the current lease. A marker is unnecessary for pure redelivery
  of a known immutable terminal choice. Queue state still gates settlement.
- **Replay once per successful attempt.** Request a bounded execution range
  with original input and progress in one Bifrost statement per attempt.
  A changed head or missing history can require another attempt. Bound
  retries by admission and deadline. Do not treat a missing input as
  an empty execution. Keep existing separate authority, selector and
  evidence resolution. Verify every ordinal before resuming. After queue
  cleanup the published terminal revision anchors detail reads. Permanent
  loss of a sole unpublished copy remains outside the guarantee.

Example: input is revision 1. A and B run concurrently. A is accepted in
revision 2 and B in 3. A replacement seeing through 2 cannot claim 3 because
B won it. It obtains 3, verifies the range, rechecks the lease and wins the
takeover at 4 before continuing. If C might have run, use its original key.
If the terminal revision is present, only finish
delivery. A lost response to C before its result was recorded remains a
provider-level ambiguity.

### 3. Authorization

[Verification SQL permissions](../../../../../architecture/bifrost-design.md#L2569-L2616)
cover the table. Sensitive column declarations alone do not isolate raw
history. The special [Oracle payload check](../../../../../crates/vala/vala-bifrost-redux/src/oracle/mod.rs#L4977-L5016)
is for gateway calls. A new public table containing everything would change
who can read it. Likewise, simply exposing a pointer in an output Variant
would break [existing result assembly](../../../../../crates/wyrd/wyrd-server/src/verification/inputs.rs#L670-L714).

Keep raw history outside public SQL source registration, including wildcard
grants. Publish only typed input, progress, output and summary relations
with separate source identities and explicit grant mapping. These are
logical projections, with no private address fields. Resolve trusted parent
and current tenant and grant scopes before decoding or evaluating caller
expressions. Separate output from original inputs, activation credentials,
private File descriptors and Agent continuation. Preserve ordinary subject,
subjectless Verifier and PR Repository parents after queue or Card deletion.
Apply identical source filtering on peers, aggregates, joins and exports.
Use fixed authorized readers for the [dedicated operations](../../../../../architecture/wyrd-security-posture.md#L316-L337).
Never run user SQL as SYSTEM. This requires explicit new projection and
grant semantics. It is not achieved by naming a view or hiding a column.

## Bounds and cutover

Apply the shared [storage growth limits and retirement tests](../growth.md) to both workflows.

**Admission identity and closure.** Bind a finite stream to its original
generation and stable execution ID. The [keyed ID](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L1273-L1309)
is digest-derived. Its UUID shape cannot recover a creation time. Keep
creation generation in the producer's retry coordinates. A retry of a
committed admission resolves its original identity through the existing
[queue owner](../../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L1920-L1996).
Resolve a lost start response by the original execution and operation ID.
If a prior start cannot be ruled out, defer rather than silently creating
a second generation. An open key cannot be created again under a different
generation. Bind generation to the first accepted start and carry it on
the queue claim and subsequent writes. No PostgreSQL payload storage.

The queue owner reconciles closed, refused, cancelled and orphaned starts
in bounded batches. Serialize abandonment with admission under the same
producer identity. A timeout or missing analytical row is insufficient
proof. Persist a non-runnable disposition before sealing an abandoned
start. A delayed admission must honor it. For settled runs, preserve the
queue winner and pending publication identity until the lifecycle fact
and conditional seal are acknowledged. This is background work. Never
make principal revocation wait for Scribe. A terminal result and the later
seal serve different purposes. Save the chosen outcome once. The seal
closes further writes without encoding that outcome again.

**Projection grants.** Map existing input, event, output and result grants
individually to input, progress, output and summary projections. Preserve
their public contracts and source identities. No user receives the union
of those grants through access to either physical table. Authorize each
discovery field against its source. Require all contributing permissions
for a combined query, and enforce current parent visibility before count,
filter or pagination. Retain exact historical provenance without treating
it as a current permission. Keep raw control data internal.

**Read budgets.** No additional caller requests. Discovery uses one
bounded set statement in one wave per page over the narrow index. Details
use one set statement in one wave over the selected ranges, excluding
existing independently authorized selector, approval and File resolution.
No per-row or per-revision reads. First claim has zero progress lookups.
Reclaim reads one range per attempt. A conflict ends that attempt before
a bounded retry. Use the existing queue owner for lease revalidation before
takeover and before dispatch, batched across ready claims. No per-block
lease query. A warm direct run adds zero SQL or durability waits.

**Resource accounting.** Admit the smaller of the permitted read envelope
and the recovery memory available per concurrent claim after decoded
expansion, fixed overhead and terminal reserve. Bound entries separately,
including retries and takeover markers. Reserve before freezing new
values. Charge in-flight buffers until acknowledgement or definitive
release. Stream decoded batches into the fold and issue no effects until
validation completes. Never infer a lifetime budget from the
[per-value Variant limit](../../../../../crates/wyrd-spec/src/vala/api.rs#L383-L395).
Reduce new queued admission under pressure. Preserve room for outstanding
settlement and direct recording. Release scarce compute permits before
any queued persistence wait. Handle a lost lease without retracting IO
already issued. Preserve counted refusal, retries and loss.

**Cutover.** Install readers and grant mapping first. Fence old writers,
stop new claims and submissions during the switch, drain active writers,
outboxes and accepted WAL work, and pin the source cut. Convert each retained
execution under one verified identity. Preserve supported state formats
3–7 through the existing decoder. Use the latest complete accepted state
as a recovery base for unfinished work. Preserve the original input, visible
history, private receipts, terminal choice, attempts, deadline and delivery
identities. Keep old status and retry identities distinct from new sequence
numbers. Do not manufacture missing results, re-execute old work or activate
refused inputs. A missing authority blocks that execution's migration.
Validate tenant-scoped counts, details, selection, grants, outstanding work
and replay before enabling new writers. Do not run parallel authoritative
writers. Before switching, rollback can retain the old source. After a new
commit, recovery must preserve the new history. Never point an old reader
at a newer format. Retire superseded destinations only after reconciliation
and the applicable retention and recovery obligations.

## Decision and validation

The two-table design targets linear
change recording, one owner of detailed values, and discovery with no
per-execution replay. The costs are additional queued barriers, a generic per-stream
head, a bounded but larger recovery read and typed projection work.
Throughput and direct latency remain unmeasured. A short run can be cheaper
with a single full state. The first progress batch contains all changes
since admission without forcing a second snapshot.

Before implementation, establish supported history limits and the transaction
proof above. Exercise first claim, concurrent branches, delayed visibility,
lost acknowledgements, cancellation and lease takeover at each boundary,
quiescent waits, cleanup, mixed format recovery and missing payloads.
Compare every reconstructed outcome and published projection with its
original, including negative grants. For discovery target one bounded
statement per page without history. For details target one set statement
over authorized execution ranges per bounded page, with a total byte budget
and no per-row reads. Verify statement counts at 1 and 50 and inspect large
seeded plans for pruning, sort and full scans. Establish the number of
history bytes actually decoded, memory and wait costs under queued contention.
Do not infer speed from statement or table count.

Changing [full revisions and result storage](../../../../../architecture/bifrost-design.md#L467-L535),
queued waits, takeover semantics, SQL surfaces, grants and retention needs an
approved specification. Preserve readable existing results, active executions
and original retry identities through an explicit cutover before retiring
old owners. The research makes no schema or runtime change.
