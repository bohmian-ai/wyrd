# Experiment writes and the Bifrost client

> Superseded by the maintainer's design reset. Only Bifrost client updates and
> table-schema decisions remain approved. Other decisions/recommendations below
> are historical and must not guide implementation. See the
> [replacement TASK-006–008 proposal](tasks-006-008-proposal.md).


The [TASK-006–008 proposal](tasks-006-008-proposal.md) now resolves the
engineering recommendations below and specifies one proposed SQL-budget
amendment. Use it for the current handoff; the earlier open-question wording
here is historical, not an additional design blocker.

Status: exploring. Agreed scope is recorded in decisions 33–48; the remaining
engineering questions below prevent finalization. No production implementation, spec
revision, task plan or Git action is authorized by this document update.

## Problem and desired outcome

Experiment recording and inspection should reuse Bifrost and shared storage,
with no duplicate OLAP client, per-file Artifact Card, or unnecessary domain
state added to generic ingestion. A caller can record a Run, resume it, discover
its outputs, and download/open original files. Required reads must not turn
unavailable live data into a successful assertion that an output is absent.

## Agreed scope

- Files, plots and native table references share `experiments.artifacts`.
  File rows reference stored bytes; native table rows reference an existing
  Bifrost table. Actual bytes and table data stay in their existing stores.
  Typed empty tables remain discoverable. Later native-table calls append to
  the same destination. No `runs.table_outputs` or replacement PostgreSQL
  `table_outputs` column.
- File/plot logging returns a Run file reference (`run_id`, logical `path`).
  Accept local files/directories, not existing Artifact Card references.
  Preserve relative directory structure and use existing upload coordination.
- Keep readable Experiment/Repository names and versions in Run history.
  Remove completeness counters and native-output expected row totals; retain
  lifecycle sequences and retry/close safeguards.
- Metric reads use Run ID and metric name. Hardware reads use Run ID and
  optionally measurement name. Observation-time bounds are explicit, never
  inferred from Run lifecycle dates. Hardware retains sequence/ordinal ties
  for bounded deterministic pages.
- Open a Run by ID in Bifrost, selecting its highest accepted sequence. Keep
  actual recorded start time; do not derive it from UUIDv7.
- Run search uses Wyrd labels, optional start-time bounds, newest-first default
  ordering with a Run-ID tie, explicit ordering/cursors and the agreed existing
  predicate grammar. Full SQL stays on the existing Query surface.
- Warm data requests use zero PostgreSQL statements and Card open about three.
  Necessary cache-expiry, invalidation and recovery reads are counted separately.
- Reuse and extend `wyrd_client::Bifrost` only where a concrete capability is
  missing. Keep domain methods in the Experiment handle. General update/delete
  is a separate Bifrost change, not a prerequisite for this work.

The detailed agreed schemas/semantics remain in
[sql-remediation-decisions.md](sql-remediation-decisions.md) and
[experiment-tables.md](experiment-tables.md). Earlier numbered decisions apply
with their later amendments; this proposal does not introduce a second contract.

## Existing owners and actual guarantees

`wyrd_client::Bifrost` already supports buffered inserts, acknowledged
`write_batch`, SQL/typed/streaming reads, table management and query lifecycle.
The newer Vortex branch adds bulk load to the same facade; integration is still
required before using that branch's implementation here.

Client ingestion follows Gate → Scribe. Scribe writes/syncs the WAL, records
accepted batch fencing and inserts rows into its memtable before acknowledging.
`ScribeShardRuntime::memtables` at `scribe/shards.rs:1059–1064` expressly makes
acknowledged rows available to a later capture. Small writes do not require
immediate file publication; normal background batching continues.

Current Experiment `Tracking::stage` already waits for each staged table's ACK
(`service.rs:539–568`). Its server-produced path uses the process outbox; that
is distinct from direct client ingestion. This proposal does not invent a new
Scribe durability mode or require unrelated producers to wait.

Oracle already reads live Scribe, staged and published data. The unresolved
point is the full cross-replica discovery/capture/coverage guarantee, not a
mandatory wait for files after ACK. Missing coverage and genuine absence must
be distinguished wherever this workflow depends on that distinction.

Existing file uploads already use `storage_multipart_uploads` and, with their
retry key, `storage_idempotency_keys`. `ExperimentRun::log_artifact` currently
reaches them through Card publication; the revised workflow reuses shared
storage without creating that Artifact Card. Retry entries expire; active
upload uniqueness alone is not proof of permanent Run-path uniqueness.

## Proposed connected implementation

1. The Experiment SDK retains output names/references in its existing Run
   handle, validates repeated use, and restores registered outputs from
   Bifrost on sequential resume. Reuse existing stable batch identities for
   transport retry. This does not claim client state is durable server authority.
2. Local file/directory logging uses existing shared upload initialization,
   transfer and completion. Register completed file references in
   `experiments.artifacts`; register native table references there too.
   Reuse existing acknowledged writes instead of publishing a snapshot per row.
3. Keep the server's existing Run lifecycle/sequence gate and close safeguards.
   Domain behavior remains server-owned. Establish the metadata-acceptance and
   close handoff before replacing the current output-binding representation.
4. Read/list/search/download/open use existing Oracle and storage owners under
   the caller's permissions. Restore/output checks must not treat missing live
   source coverage as absence. No new read engine or custom client data cache.
5. Use the shared Bifrost facade for missing general client projections and the
   existing Experiment handle for domain operations. Server services invoke
   their owners directly rather than calling their own public HTTP routes.

There is no proposed fixed 50 ms polling loop or new polling configuration.
The existing 50 ms outbox linger is a batching delay. The request timeout
currently defaults to 30 seconds; Experiment ACK waiting uses half of it
(15 seconds by default). These are existing bounds, not a measured visibility
latency or an approved new timeout contract. A timed-out write may have been
accepted; retry with the same identity, never claim automatic rollback.

## What still needs to be settled

### Settled rules

Decision 48 settles the policy: no duplicates, reuse existing paths and finish
recording before closing the Run. Retries must not create duplicate records;
an output is registered once, while additional native table calls append data
to its existing destination. Complete uploads, register references and
drain/acknowledge pending recording before close; failed delivery must not
report successful closure. No upload-record extension, generic key registry
or new output coordination table is approved. The remaining work is to trace
and verify these rules at the existing owners, not ask for another policy choice.

### 2. Read consistency: establish the existing guarantee before adding machinery

Use focused real Gate/Scribe/Oracle evidence to determine whether a read begun
after ACK, on another replica, includes the accepted rows across first write,
rotation, publication, restart and source loss. Inspect discovery and coverage
as well as memtable insertion; the local post-ACK capture guarantee alone is
not cross-replica proof.

Recommendation: require complete results for output restoration and other
absence-sensitive reads. Reuse current Oracle coverage/refusal behavior and fix
any concrete handoff gap at its owner. A distinct public consistency option or
receipt barrier is not selected unless this investigation proves one necessary.
This is engineering investigation, not a request for the maintainer to invent
an implementation. Do not claim read-after-write is verified or that a new
polling wrapper is needed before this work.

### 3. Output acceptance and Run close: complete the owner-level handoff

After removing the old `state` output bindings, trace output registration,
transport retries, resume and end together. The design must retain binding to
the same native table and prevent close from overtaking already accepted work.
It must specify what an upload/metadata timeout leaves behind and how retry
settles it. Checking Run status, releasing the lock and performing an untracked
write is insufficient.

Recommendation: reuse existing registration, Run sequencing and shared-storage
owners; preserve their safeguards rather than add another ledger. Source-design
this handoff under the chosen duplicate-path policy before implementation
readiness. No atomic transaction across PostgreSQL, object storage and Bifrost
is implied. Route a material behavior/ownership change back to the maintainer;
ordinary private mechanics remain implementation-owned.

## Deferred and withdrawn

General Bifrost update/delete is outside this Experiment change. A later change
can compare rewriting immutable files with deletion vectors/indexes, including
hot-row handling, concurrency, read cost and compaction. Neither copy-on-write,
a table-wide write pause nor a delete-vector design is selected now.

The generic retained-key fence extension and separate PostgreSQL output table
were suggestions, not approvals; neither is in the current proposal. Do not
create a second OLAP client, generic CRUD stubs, per-row bulk-load publication,
or a visibility polling service to fill an unproven gap.

## Handoff and proof

Apply the settled no-duplicates policy and finish source design/proof for read
coverage and the output/close handoff. Reconcile the React/Vortex integration
baseline with the existing packet before implementation. Use the agreed schema,
SDK and UI behavior for revision 20 plus the owning architecture updates; obtain
spec approval before affected implementation and use `wyrd-plan` afterward.
Do not make general update/delete a predecessor.

Required journeys retain real SDK record/resume/discover/download/open, typed
empty outputs, retries, end races, caller RBAC and tenant separation. Verify
read coverage across replicas and hot-to-published transitions, and distinguish
unavailable evidence from absence. Reuse existing targeted lanes and tracing;
no benchmark or new runtime experiment was run for this document update.
