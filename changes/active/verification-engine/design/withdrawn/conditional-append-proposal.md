> **Withdrawn.** This historical alternative is excluded from the [agreed design](../notes.md), specification and tasks.

# Bifrost conditional append and verification reconstruction



One change packet, two workflows. This earlier design is retained for comparison.
Implementation requires an approved spec. Repository evidence is from
`d7d81b501`. No throughput or latency improvement has been measured.

## Outcome

A Bifrost producer can append a batch only when its key has the expected
revision. A competing write cannot silently replace it. Verification uses
that guarantee to resume a queued graph from accepted outcomes even when
an ordinary query temporarily misses its newest data. Direct verification
runs the same graph without synchronous recording, regardless of step count.

Today transport deduplication expires, a successful analytical read can
miss an accepted tail, and queued flushes repeatedly encode the whole
growing state. The [source comparison](../research.md#one-operation-through-each-system)
and [recovery inventory](../reconstruction.md#what-must-survive) identify the
behavior to preserve. The [database decision](hybrid.md) explains why the
queue stays in PostgreSQL and why we reject a second durable row store,
application WAL replication and a new partition processor.

## Ownership and dependency

| Workflow | Owner and deliverable | Independent proof |
|---|---|---|
| [A · Transactional append](bifrost.md) | Bifrost owns the generic predecessor check, ordered batch, bounded recovery through a known revision and safe retirement. | An unrelated producer races two writers on different Scribes. One successor survives loss of its reply, restart, handoff and compaction. |
| [B · Verification reconstruction](architecture.md) | Verification owns one evaluator, queued history, reconstruction and the authorized execution projections. PostgreSQL retains scheduling and settlement. | The same multi-step graph returns the same judgment in each mode. After failure, queued work reuses the accepted prefix and direct work never resumes. |

A must operate without any verification dependency. B can develop its
deterministic state reconstruction against recorded fixtures independently.
Queued integration and cutover depend on A's full guarantee, including
bounded metadata retirement. Neither workflow changes the UI.

## Connected flow

1. **Ordinary traffic** keeps Scribe's existing WAL sync and shared
   PostgreSQL batch fence. No new key, lookup, writer callback or
   transaction. For opted-in streams only, the fence transaction also
   advances Bifrost-owned metadata. It never reads or writes a producer's
   queue. A conflict affects that append alone.
2. **Direct** reserves bounded staging capacity before effects, runs
   the shared evaluator, transfers the input and outcome to the outbox
   and returns. The background writer records the direct facts and narrow
   summary. No ordered stream, checkpoint, queue retry or new durability
   wait. A response is not a recording acknowledgement.
3. **Queued** writes the immutable start as revision 1. The queue owner
   then commits admission before returning 202. Only a valid claim may
   run. The first claim needs the input and no progress lookup. Persist
   new decisions and outcomes in order. Coalesce independent work, and
   wait for the necessary recorded prerequisites before a dependent
   external effect. Keep pure graph execution in memory.
4. **Takeover** requires a complete prefix and a successful conditional
   marker under a revalidated claim before new effects. A hidden newer
   revision defeats the marker. Wait for the missing data and try again
   within the existing deadline. A matching terminal choice needs only
   delivery and settlement. Never repeat the graph to assemble a result.
5. **Completion** accepts terminal history, acknowledges result publication,
   then commits lease-fenced settlement. Queue cancellation and revocation
   retain their existing authority. Record the committed lifecycle winner
   and close the stream. Unpublished data still needs its retained volume.

## Data boundaries

- `bifrost.verification.execution_history` owns private detailed facts.
  Direct executions use ordinary records. Queued executions use ordered
  revisions. Each fact is retained once at the application level. No
  cumulative directory, repeated full graph, or output pointer table.
- `bifrost.verification.executions` holds sparse searchable metadata.
  Derive one current execution per ID in a bounded query. An index row
  never dispatches work or selects a winner by timestamp.
- Approval decisions and deferred evidence retain their two independent
  tables. Exact File custody, GitHub review history and platform audit
  remain with their existing owners.
- PostgreSQL holds the catalog, Scribe receipts, stream heads and generation
  closure metadata, plus existing queue, lease, authorization, schedule,
  group and dispatch coordination. No evidence, history or result payload.

## Standards and specification handoff

Apply the shared [storage growth limits and retirement tests](../growth.md) to both workflows.

The spec must reconcile these changes at the named owners before implementation.
The current architecture remains authoritative until revised.

| Owner | Decision to encode |
|---|---|
| [Bifrost durability](../../../../../architecture/bifrost-design.md#L766-L872) and [transport](../../../../../architecture/bifrost-design.md#L2455-L2505) | Add an explicit opt-in ordered append and checked range contract. Preserve ordinary receipts, publication, tenant isolation and failure domain. Name all required catalog and coordination changes, tenant-first keys and forced RLS. |
| [Execution](../../../../../architecture/wyrd-design.md#L2760-L2847) and [operations](../../../../../architecture/operations/reliability-and-recovery.md#L294-L338) | Resolve the disagreement in favor of checkpoint-free direct execution and complete accepted-prefix queued recovery. Replace full snapshots. Name new queued waits and takeover checks explicitly. Preserve original deadlines, admission and terminal barriers. |
| [Storage layout](../../../../../architecture/bifrost-design.md#L467-L535) and [access](../../../../../architecture/wyrd-security-posture.md#L316-L348) | Replace four core physical destinations with two. Preserve separately granted logical reads, engine-added citation evidence and the exact authorization parent. Keep same-commit principal cancellation and queue-only authority. |

**Read and resource budgets.** Use [workflow B's bounds and cutover](architecture.md#bounds-and-cutover).
No extra ordinary-path SQL or per-record enrichment. The spec must publish
numerical admission defaults and ceilings from supported fixtures and
available memory before rollout. The policy is fixed. Neither a new product
SLO nor a benchmark run is implied. Exact encodings, statement structure,
internal buffering and test fixture construction are implementation choices
within these limits. Public schemas, stable errors, surface inventory and
migration names belong in the spec.

**Proof of completion.** Cross-check [A's races](bifrost.md#two-workflows-in-this-packet),
[B's terminal and recovery cases](architecture.md#decision-and-validation)
and [shared-capacity effects](fencing.md#direct-isolation-and-proof). Require
equivalent user-visible outcomes, exact replay, permission isolation, bounded
queries and no direct regression hidden by refusals or lost records. The
[capacity model](fencing.md#capacity-model) is illustrative arithmetic.
No new task set, implementation authorization or production changes accompany
this design.
