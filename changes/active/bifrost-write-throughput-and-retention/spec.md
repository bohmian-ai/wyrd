---
id: SPEC-bifrost-write-throughput-and-retention
revision: 6
status: approved
---

# Shared Scribe WAL and independent key flushing

## Problem and agreement

Scribe currently freezes every nonempty key on a shard when one shard-wide
limit fires. Many tenants and tables therefore create many tiny staged members,
each paying encoding, lifecycle and fsync costs. Adding shards also splits WAL
group commit. A busy table can repeatedly force a quiet table to stage a few KiB.

The finalized agreement is in design/write-path-redesign.md, introduced by
design/notes.md. One WAL per data volume keeps group commit whole while shards
supply CPU capacity. Keys accumulate independently and flush for their own size,
age or resource pressure. Target-size keys upload directly; smaller keys use
sorted runs and one durable record per publication claim. This removes the
cause of excessive members as well as reducing each remaining member's cost.

The maintainer approved revision 5, including the authority revisions below.
Those architecture revisions are enacted in architecture/bifrost-design.md
and its related operations contracts. The maintainer requested one task for the
whole redesign. TASK-003 remains untouched
as revision-4 history; the new task does not repeat the existing pipeline work.
The earlier retention and CPU work remains existing context and protected
behavior, not new implementation scope. Historical packets stay under
review/revision-3-packet/.

Revision 6, approved by the maintainer, changes how a WAL group fences in PostgreSQL. Checkpoint 5
showed 100-tenant uniform traffic at 0.51× the single-key rate because each
group opened one fence transaction per tenant. Revision 6 fences each group
with one transaction covering all its tenants (REQ-030); the decision and
evidence are in design/group-fence.md. Revision 5 requirements stay approved
except where revision 6 amends REQ-014, REQ-016, REQ-017 and REQ-021.

## Retained pipeline and acceptance behavior

The following revision-4 obligations remain, with two-slot WAL ownership moved
to the volume writer and generation barriers applied to affected keys. The
original pipeline approach is described in design/pipeline-implementation-proposal.md.

**REQ-014 — Repeated bounded overlap.** The volume WAL writer has exactly two group slots,
including collection/preparation, one ordered WAL producer and one group-fencing
operation at a time. After N is synced, N+1 can write and sync while N fences.
After N settles, reuse its slot for subsequent groups whenever eligible input and
resources permit. Only the oldest group may fence or publish visibility. Two
occupied slots stop further dispatch through existing bounded admission.

**REQ-015 — Independent completion and collection.** Publish accepted rows and
inspection visibility and update the committed mirror before success ACK. N's
ACK never waits on N+1's unrelated IO. Service ready head completion before new
preparation; bounded mailbox/preparation work cannot starve it. Preserve tenant/
table fairness, per-table FIFO, existing byte limits and the 64-request cap.
For an overlapping slot, drain eligible requests; below a soft target of 32,
wait for arrivals only until 1 ms from the first collected request. Do not reset
that deadline. Continue draining ready requests above 32 to existing limits.
The soft target ends waiting for new arrivals, not draining already-ready input.
Dispatch once ready input is drained and the target is met, or on cap, deadline
or predecessor completion; idle dispatch has
no intentional delay. These are private initial constants, not public options.

**REQ-016 — Identity and durable acceptance.** Exclude an in-flight
`(tenant, table, batch_id)` from the other slot until its owner settles, preserving
per-table FIFO while other eligible tables proceed. Keep the batched group fence (REQ-030),
retained-version comparisons, conflict classification and cross-pod PostgreSQL
arbitration. Success requires synced SLICE/COMMIT segments, accepted fencing and
visibility. A synced but unfenced attempt remains provisional. No additional
normal ACK-path SQL, sync or cleanup wait is introduced.

**REQ-017 — Explicit failure ownership.** A known failure with no accepted or
uncertain batches drains submitted IO, refuses affected waiters and releases
settled ownership before allowing progress. Normal per-batch conflicts retain
rollback/reoffer behavior, now at group scope (REQ-030). A fence transaction
commits all its batches or none, so a group never holds some tenants accepted and others failed. If
bounded SQL reconciliation cannot resolve a group's acceptance, stop dispatch and later fencing, retain both slots and charges,
drain submitted IO and use existing fail-closed restart recovery. Apply the
same retained-ownership rule to post-fence insertion failure. Recovery restores
canonical accepted batches, including lost responses, and suppresses unfenced
attempts. Never undo a prior group's visibility or ACK because a later group fails.

**REQ-018 — Lifecycle and resource barriers.** Charge both slots and conversion
ownership through existing global/tenant/table accounting until actual settlement
or transfer. Project pending key bytes exactly once before later WAL
mutation. When a per-key flush or pressure-driven key mutation
requires a barrier, stop replenishing slots, settle dispatched ownership, then
mutate that key through the existing owner. Shutdown drains submitted work
and preserves unresolved durable ownership for restart. Preserve existing FlushAll
queue semantics. Client cancellation and event-loop selection must not abandon
submitted operations. Receipt cleanup and recovery-safe frontier advancement
remain governed by actual durable custody, never provisional WAL progress.

**REQ-019 — Prove progress before performance qualification.** Deterministic
handshakes through the production coordinator and real WAL/SQL boundaries must
prove repeated slot reuse, later writes during earlier fencing, independent ACKs,
ordering, bounded work and failure recovery. No elapsed-time speed threshold or
quiet host is required for these tests. This establishes the pipeline's ability
to increase throughput by removing serial dependencies under controlled stage
blocking; it does not establish measured production throughput or CPU gains.

## Write-path redesign requirements

**REQ-021 — Shared volume WAL.** All shards on one data volume submit encoded
SLICE and COMMIT records to one WAL writer. Its reused two-slot pipeline performs
one sync covering waiting work from multiple shards; adding CPU shards does not
split group commit into per-shard WAL streams. Each group fences in one
PostgreSQL transaction (REQ-030). Single-volume delivery comes first; multiple volumes are deferred until
a deployment asks for them, with one WAL per volume.

**REQ-022 — Retirement and WAL cap.** Each key tracks its earliest unflushed WAL
position. A segment may retire only after the minimum of those positions passes
it and replacement custody is durable. WYRD_MAX_FILE_SIZE_ON_DISK is rescoped
to total WAL bytes per volume, with no replacement setting; it defaults to
4 × the memtable budget (8 GiB) and an explicit value overrides that. When that
cap is exceeded, flush only the keys pinning the oldest segment, rather than all keys
on a shard. This bounds retained WAL and replay work through flushing; it does
not authorize dropping acknowledged evidence. Existing recovery-safe receipt
handoff and cleanup remain protected across the ownership change.

**REQ-023 — Key routing.** Route by hash(data_tenant_id, canonical_table) modulo
the configured shard count. All new batches for one tenant/table use one shard
and one key's memtable is not replicated across shards. Retries retain their
recorded shard; replay maps recorded shard IDs onto the running shard count.
Shard count supplies CPU capacity rather than separate disk sync capacity.

**REQ-024 — Independent flush triggers.** Remove whole-shard rotation. A key
freezes on the first of its own bytes reaching the hot object target (512 MiB),
its own age reaching the dwell (600 seconds by default), memory pressure
selecting the largest keys first, or WAL-cap pressure selecting the
oldest-segment pinning keys. WYRD_MAX_FILE_SIZE_IN_MEMORY is the pod-wide
memtable budget, 2 GiB by default: above 7/8 of it the largest keys flush, and
at the full budget writes receive retryable pressure. Startup refuses a budget
below 4 × the hot object target. A quiet
key does not freeze just because another key reaches its trigger. Preserve
ScribeAdmission and the exact tenant/table/version/physical-partition separation;
key routing does not relax compatible-run or publication boundaries.

**REQ-025 — Direct target-size publication.** A frozen key already at the
existing hot object target is encoded and uploaded as its own claim without a
local run or merge. Append ACK does not await that upload. Preserve durable
custody until publication commits or is reconciled; an upload alone is not
publication authority. The hot object target does not change when the WAL
setting is rescoped.

**REQ-026 — Footer runs and claim records.** A smaller frozen member becomes one
sorted Parquet run with its facts in footer key-value metadata, without a
separate per-member record file. Compatible members of one key still merge at
publication. One durable claim record per claim is written at claim formation
and at commit, replacing per-member lifecycle rewrites. Recovery joins claims
to runs: an unclaimed run is Ready; a claim without a commit resumes under its
original identity. Reconcile uncertain publication against file_list using
publication_operation_id derived only from the claim ID. Do not duplicate or
lose accepted rows across either recovery path.

**REQ-027 — Portable fsync policy.** Sync the WAL group before ACK; it is the only
fsync on the append hot path. Issue staged-run and directory fsyncs together,
once before the WAL segments they replace retire. Sync the durable claim record
at claim formation and commit. No other fsync is introduced by the lifecycle.
A crash interrupting the staging fsync batch before WAL retirement must leave
acknowledged evidence recoverable from its retained WAL. Acknowledged evidence
survives a VM or host crash; neither fsync-off nor platform-specific syncfs is
permitted.

**REQ-028 — Sequenced hot-key decision.** After shared WAL, while batch routing
still applies, measure A using the full writes sweep at 8 shards and at 1 shard
on clean trees. After key routing, repeat both runs as B, without adding a
routing toggle. Compare otlp-logs-c64 rows/s at 8 shards; inspect Scribe.shard_wait
and one profiled B run's owning shard thread busy time. Hot-key spreading is
needed only if B is more than 10% below A and B shows shard saturation: owner
thread near 100% busy or shard_wait occupying most request time. Otherwise keep
key routing and record the evidence. Spreading remains outside this task's
implementation scope until that measurement justifies it. The conditional
design is spreading only a key whose admitted rate exceeds one shard's measured
capacity over k shards by batch ID, multiplying only that key's members by k.

**REQ-029 — Connected verification and closeout.** Exercise crash recovery for
minimum-unflushed-position retirement, uncommitted claims, unclaimed runs and
interrupted staging fsync before WAL retirement through test:bifrost. Preserve
the existing single-key otlp-logs-c64 and uniform otlp-logs-tenants-c64 cases;
add one big tenant plus 1,000 small tenants and one tenant with 100 tables.
Case records include rotations by trigger and members per rotation. Measure
single-tenant/many-table and skewed traffic against the single-key result, and
uniform traffic against its current cost; do not invent an additional numerical
performance threshold. Closeout requires a wait list of every PostgreSQL,
Scribe, object-storage or Vault wait added or moved, with none beyond the
sanctioned append WAL sync and fence, and a full clean writes sweep, every case
VALID, compared with the newest same-experiment, same-host record in
benchmarks/history/. Profiled, partial, smoke or dirty runs cannot replace it.

REQ-020's designated pipeline baseline and prohibition on intermediate
benchmarks are superseded for this redesign by REQ-028–029. The closeout sweep
remains the maintainer-run last required execution step after correctness,
journeys and format/lint checks; recording and reviewing its evidence may follow.
Retain repeatable concurrent-write improvement beyond observed variation and
no repeatable regression in single-client behavior, CPU efficiency or existing
read protections. Required read or sustained-load qualification, where
applicable, precedes the final sweep. A VALID exit alone does not establish
improvement. Mixed,
incompatible or inconclusive evidence leaves performance qualification pending.

**REQ-030 — One fence transaction per group.** After a group's WAL sync, Scribe
records the fences of every batch in the group, across all its tenants, in one
PostgreSQL transaction: one multi-row insert, at most one batched read of
conflicting identities, and one commit. Without a conflict or an ambiguous
commit, a group uses exactly one fence transaction whether it carries one
tenant or many; this prevents fence cost, and so acknowledgement latency, from
growing with tenant count.

- Tenancy: the transaction runs on the audited operator session. Each fence
  row's `data_tenant_id` is the authenticated tenant of its batch, and every
  statement names `data_tenant_id` explicitly. The fence returns only each
  batch's own outcome (committed, idempotent replay or conflict) to that batch's
  waiter; no tenant's fence row is returned to, or classified for, another
  tenant's request. Tenant-scoped fence reads elsewhere stay on `TenantConn`.
  The operator use is confined to the fence owner and declared to the
  tenant-isolation check like the existing operator reads.
- Conflicts: classification stays per batch by full durable key, in original
  group order, under the batch's retained table version. A contradictory
  duplicate refuses only its own batch: it rolls back the group's transaction,
  and the group's other batches, from every tenant, are re-offered together in
  one new transaction. They are never refused because of it.
- Ambiguity and failure: an ambiguous commit result is resolved by one batched
  read for the whole group in a fresh operator transaction; identical absent
  fences are retried and unavailable or contradictory authority poisons, as
  today. Each fence transaction commits all of its batches or none, so an
  operational failure never leaves some of a group's tenants accepted and
  others failed (the partial-acceptance case of REQ-017).
- Waits: the append path still waits only on the WAL sync and this one fence
  commit, both sanctioned. No migration, new table, column, policy or function
  is added; the existing `operator_access` policy admits the write.

## Scope and implementation flow

Delivery order is shared WAL, key routing, per-key flush, then staging and
publication. The A baseline is taken between the first two; B follows key
routing. The shared-WAL increment includes minimum-position retirement and
WAL-cap pinning-key flushes from design step 1, using the existing custody
path. The later per-key-flush increment removes whole-shard rotation for the
normal size, dwell and memory-pressure triggers. A therefore includes the
shared WAL and its cap, while retaining batch routing and the old normal
rotation triggers. Extend the existing WAL writer pipeline, shard/memtable owners,
ScribeHotStage, StagingAssembler and persistence/recovery path. Per-shard WALs
cannot let one sync cover multiple shards, so shared writer ownership changes;
reuse the existing IO pipeline rather than adding duplicate orchestration.

One key's decode, insert, sort and encode are limited to one shard's CPU; the
A/B determines whether that cost warrants a later spreading change. Uniform
many-key traffic still has members limited by available memory divided among
keys; lower member cost is the expected improvement, not unlimited capacity.

Production object storage remains GCS, S3 or Azure; local disk holds WAL and
staging. Forge, Oracle live-tail reads, file_list shape, the hot object target,
public routing toggles and unrequested multiple-volume deployment are excluded.
No migration is proposed. Existing tenancy, admission, retry, accepted-only
recovery, receipt-retention and custody guarantees remain mandatory. Neither
append ACK nor producer recording gains a staging, publication, audit or
cleanup wait. Private helpers, module layout and fixtures remain implementation
choices.

## Enacted authority revisions

The maintainer approved these revisions with revision 5. They are enacted as
current authority in architecture/bifrost-design.md; related operations contracts
use the same custody and recovery model.

- Durability and visibility: independently frozen keys use the shared volume
  WAL, with staged runs or direct claims leading to published objects. ACK
  remains at WAL sync plus batch fence and visibility.
- Ingest: Scribe / Shards and hierarchical ownership: routing is
  hash(data_tenant_id, canonical_table), with recorded-shard retries and replay
  mapping. All shards share one WAL and two-slot writer per data volume.
  WYRD_MAX_FILE_SIZE_ON_DISK caps total WAL per volume; only keys pinning the
  oldest segment flush under that cap. The size-boundary table distinguishes
  the volume WAL, active key and unchanged independent hot object target;
  age is per-key dwell, not shard-generation age.
- Ingest: Scribe / Append, rotation, and staging: keys flush on own size, own
  dwell, largest-first memory pressure or oldest-segment WAL-cap pressure;
  there is no whole-shard rotation. Smaller members use sorted Parquet runs
  with footer metadata and no separate per-member record. Retirement follows
  the minimum unflushed position and durable replacement custody. WAL-group
  sync before ACK is the only hot-path fsync; staged runs and directories sync
  together before their segment retires, and claim records sync at formation
  and commit. No other lifecycle fsync or syncfs is introduced.
- Ingest: Scribe / Assembly and publication: target-size keys encode and upload
  directly without a local run or merge; compatible smaller runs merge. One
  durable claim record owns membership and commit state, preserving fenced
  file_list publication and claim-derived publication_operation_id.
- Ingest: Scribe / Live tail, recovery, and shutdown: volume-WAL recovery maps
  recorded shards, joins footer runs and claim records, restores unclaimed
  runs as Ready, and resumes uncommitted claims under their original identity.
  Canonical acceptance, uncertain-publication reconciliation and Oracle
  live-tail behavior remain intact.
- Ingest: Scribe / Receipt handoff and cleanup: custody and safe frontiers use
  volume-stream coordinates; shutdown freezes keys independently. Retry
  limits, safe deletion and cleanup health remain unchanged.

## Enacted authority revisions (revision 6)

The maintainer approved these with revision 6; they are enacted.

- architecture/bifrost-design.md, Shards and hierarchical ownership (line 844):
  "while fences remain per tenant and group" becomes "and each group fences in
  one PostgreSQL transaction across its tenants".
- architecture/bifrost-design.md, Append, rotation, and staging (lines 971–977):
  each group's fences use one multi-row INSERT and at most one batched conflict
  SELECT in one operator-session transaction with one COMMIT, rows naming their
  batch's authenticated tenant; a contradictory duplicate refuses only its own
  batch; ambiguity uses batched resolution in a fresh operator transaction.
  "One COMMIT per tenant remains" and "RLS, group ownership and transaction
  counts do not change" are replaced. The sentence on a later tenant's fence
  failing after earlier tenants' acceptance (lines 960–963) is removed, since a
  group's fences commit together.
- architecture/wyrd-security-posture.md, tenant transaction section (after
  line 1241): name the Scribe group fence as a confined operator-session write
  of server-authored control rows for authenticated tenants, beside the
  existing Scribe WAL-stream operator reads; it is not a general RLS bypass and
  returns no tenant's rows to another tenant.

## Acceptance and approval

The single new task carries the ordered test-first scenarios against these IDs.
Retained behavior needs focused regression proof where the redesign touches it;
existing pipeline behavior is reused rather than reimplemented. The hot-key A/B is the only
remaining conditional design decision. The WAL-cap setting and delivery order
are settled. The maintainer approved revision 5 and the proposed architecture
revisions; those authority revisions are enacted. Affected implementation may
proceed under TASK-004.

Revision 6 acceptance, delivered as a TASK-004 remediation task:

- A journey with many tenants in one WAL group: every batch is acknowledged and
  visible to its own tenant only, and the group used one fence transaction.
- A contradictory duplicate from one tenant in a mixed group refuses that batch
  only; other tenants' batches in the group are acknowledged.
- An ambiguous group commit resolves every batch to its true outcome; an
  unresolvable one poisons and recovers through restart as today.
- A tenant reading fences through `TenantConn` still sees only its own rows.
- otlp-logs-tenants-c64 and the skewed case (one big tenant plus 1,000 small
  tenants, REQ-029) are re-measured on a clean full
  writes sweep and compared with the single-key case and with record
  `20261129t170327902z-05e951243`. Pass bar, approved with revision 6:
  otlp-logs-tenants-c64 reaches at least 0.9× the single-key otlp-logs-c64
  rows/s in the same clean sweep, every case VALID.
