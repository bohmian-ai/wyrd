---
id: SPEC-bifrost-vortex-comparison
revision: 8
status: approved
---

# Bifrost Vortex experiment

## Problem and outcome

Determine whether Bifrost should adopt Vortex for its persisted analytical
data. Current Bifrost uses Parquet, including learned Variant shredding,
declared Bloom filters, tenant-checked scans and exact Iceberg publication
evidence. A standalone file benchmark would not measure the integration
Bifrost actually needs.

Build a complete experimental Scribe -> publication -> unchanged-object
Iceberg promotion -> Oracle path, preserving existing caller behavior and
resource/durability boundaries. Compare it with unchanged Bifrost and with
Parquet on the candidate's upgraded dependency foundation.

The primary decision is A versus B: keep current Bifrost with Parquet or
proceed with equivalent Bifrost using Vortex. C is an attribution control,
not a replacement for the unchanged baseline. A versus B measures the actual
system change we would own; C versus B isolates the format/integration effect
from the shared dependency upgrade.

For example, ingest spans with nested attributes, query a learned attribute
while the object is hot-published, promote that same object into Iceberg,
and repeat the query. The values, text semantics and row identity remain
unchanged; the physical file and scanner use Vortex. Measure the cost through
the existing Bifrost harness, including the required integration.

The agreed approach is recorded in the finalized [design](design/notes.md).
The [conversion design](design/conversion-analysis.md), sections 9–13,
describes the file/layout/runtime contracts; the
[upgrade analysis](design/dependency-upgrade-analysis.md) supersedes its
earlier dependency-backport proposal. Neither source inspection nor this
draft claims successful compilation, correctness or improved performance.

## Scope, approach and costs

Two tasks deliver the change:

1. Implement and verify the upgraded Parquet foundation and complete Vortex
   candidate, including the required fork changes and harness accounting.
   The first milestone is an actual Bifrost-shaped file/scan proof.
2. Run and report the comparison after the connected correctness/resource
   proof passes.

| Arm | Implementation measured |
|---|---|
| A — baseline | Captured unchanged Bifrost revision and lockfile. |
| C — dependency control | Parquet on the upgraded foundation, retaining required Bifrost/fork behavior. |
| B — candidate | Vortex on that same upgraded foundation, with the integration required below. |

The candidate uses DataFusion 56.0.0, Arrow/Parquet 60.2.0, Vortex 0.95.0
and object_store 0.14.2. Required behavior is forward-ported in the existing
DataFusion/Arrow/Iceberg/distributed/compaction forks. Proven upstream
equivalents are reused. Independently upgrading Iceberg to an older-Arrow
published family is not the selected approach.

Vortex defaults do not supply all required behavior. The candidate needs
file-bound schema identity, owned Variant/List/Bloom layouts, exact Variant
function integration and fallible resource plumbing. Its files require those
registered layout implementations. It therefore measures the proposed
Bifrost Vortex implementation, with all its CPU, memory, metadata and index
costs, rather than untouched upstream Vortex.

Excluded: Forge data-rewriting compaction, existing-file migration, mixed-format
deployment, rollout, full-text search, GPU execution, new SDK/UI workflows,
runtime format selection, a general format framework, an independent benchmark
runner, remote-store qualification and time estimates. Nothing has shipped;
each arm starts with fresh experiment storage. The retained compaction
dependency must still compile on the shared graph, but its workload does not
run. Keep compaction excluded equivalently without hidden failed work in an arm.

## Required behavior

### REQ-001 — Reproducible dependency foundation

Capture A's source identity before candidate changes. C and B resolve one
interacting Arrow/Parquet/Variant/DataFusion source graph using the selected
versions and immutable derived fork revisions. Preserve required Variant,
nested projection, field-ID resolution, planner, IPC/resource and distributed
lifecycle behavior identified in the upgrade design. Do not import a second
upstream Variant family beside the retained fork packages, or replace a
required behavior with a newer default without equivalence proof.
Apply measurement-only harness corrections equally to all arms without
changing A's server behavior.

Preservation covers these existing observable behaviors, not the original
commit count: literal Struct/Variant/List and Unnest leaf selection with UDF
input requirements; field-ID-based schema adaptation; residual/nullable/type
guards on statistics pruning; exact Variant values, JSON integers and malformed
input errors; cast target-field metadata/options through distributed plans;
sound scalar-subquery, singleton and row-bound handling; reusable IPC buffers
with retained-byte accounting; and worker stream/task-cache release and metrics.
The retained catalog/promotion and spill/lease contracts continue under the
other requirements. Carry missing behavior forward and reuse equivalent
upstream implementations; private patch decomposition stays implementation-owned.

### REQ-002 — Real Scribe encoding and durable custody

Native/OTLP ingestion follows the existing authenticated admission and
Arrow-IPC WAL path. Candidate staged runs and final objects are genuinely
Vortex-encoded through the existing bounded sort, staged merge, hashing,
upload and publication owners. Preserve deterministic claim membership,
tie ordering, partition/table-version identity, row totals, leases and fences.

Encoding/upload failure retains recoverable WAL or staged custody. Uncertain
completion retains the original operation identity for reconciliation.
Readers keep their existing leases through handoff/deletion. Encoding,
promotion, result recording and audit add no downstream acknowledgement wait
to execution; the existing explicit append-durability boundary is unchanged.

### REQ-003 — File-bound identity checked before decoding

Every candidate file carries native metadata for the existing tenant key,
the original Arrow IPC schema with nested field IDs/extension metadata, and
the immutable sealing facts: schema digest/fingerprint, table version,
partition/spec, sort identity and exact writer/layout recipe. These are
file-bound writing facts, not a copy of mutable catalog authority or an
independent authorization signature.

Before payload decoding, the common reader proves the file's tenant, as the
Parquet reader does today; missing, duplicated or foreign tenant proof fails
with the existing tenant error and emits no rows. A malformed file fails with
the existing corruption error. Schema, seal, policy and metrics consistency
are checked where Parquet checks them today (writing and promotion), not on
every query open. Caches keep the existing path-keyed footer and range caches
and the existing object-existence/staleness check.
Schema adaptation follows the existing field-ID and retained-definition rules;
renames, permitted widening and nullable additions do not become positional
or name-only matches.

### REQ-004 — Exact values and selective Variant storage

All accepted logical values retain their types, nullability, binary identity,
nested field IDs and Arrow Variant extension. Preserve current learned
shredding, residual values and literal-path read behavior using the owned
Variant/List layouts: validity, metadata, residual and typed children can be
read independently. Supported static-key/element projection must not fetch or
decode unrelated typed sibling leaves. Whole-column and unsupported/dynamic
path cases use the existing semantically correct fallback.

Full reads reconstruct complete Variant values; partial storage is internal
to extraction and cannot escape as an incomplete value. Preserve missing keys,
SQL/Variant null distinctions, mixed types, nested lists and legal constant/
nested Variant representations. Do not stringify storage, flatten the logical
schema or reject accepted data to avoid an adapter limitation.

### REQ-005 — Declared Bloom policy remains physical and sound

Persist the retained definition's eligible Bloom columns and resolved writer
policy using the existing split-block Bloom primitives and shared value-byte
encoding. Versioned per-zone filters record field/type, algorithm, size and
checked row coverage inside the file. Use the existing FPP owner rather than
introducing a divergent candidate default.

Membership is only necessary-condition pruning: no inserted/equivalent value
may be excluded; positive or unsupported/lossy cases retain ordinary predicate
evaluation. Null handling and AND/OR/IN composition preserve SQL semantics.
Promotion checks which columns actually carry filters against the file's
policy, as Parquet promotion does today. An unreadable filter is skipped and
the predicate is evaluated normally, as on Parquet. Do not persist Vortex's unstable
Bloom partials or disable edition enforcement.

Use frozen core formats with the narrow owned versioned Variant/List/Bloom
layouts specified in the design. Unknown or invalid layout/edition evidence
is refused; a changed representation does not reinterpret an existing wire ID.

### REQ-006 — One definition of Variant query semantics

Share the existing DataFusion Variant helper with the native converter/kernel.
The current operators/functions retain their exact path/index, absent/null,
error and output-type behavior in every Oracle session. Text extraction
returns strings as themselves and other non-null values through the existing
JSON rendering semantics. Typed shortcuts require the existing residual,
type and ancestor-validity proofs.

Supported extraction/filtering runs natively with the required child reads.
Unsupported expressions remain exact DataFusion residuals; no filter is
dropped and a partial result is never mistaken for a full root. Preserve
ordinary surrounding SQL operators and the current error projection.

### REQ-007 — Bounded execution, ownership and cancellation

Use the existing Scribe resources, governed Oracle memory, process caches,
CPU lanes, runtime handle and node-wide object-store client/limiter.
Keep the selected streaming V1 scan path with Vortex's default strategy
concurrency on the existing runtime handle; do not add a new runtime/governor.

Memory governance is the current Parquet path's, unchanged. Oracle charges
the admitted query's DataFusion memory pool at execution through the operators
above the scan, as today; the Vortex scan holds no pool of its own. Scribe
charges its existing claim/category reservations through `ScribeResources`,
as today; process caches keep their existing charges. Vortex allocations are
not individually reserved or made fallible.

Cancellation withdraws queued work, keeps running chunks bounded, discards
unwanted results, and releases task/IO/buffer ownership exactly once.
A one-lane execution cannot deadlock by holding the lane while awaiting child
CPU work. Background work must not block an async request worker.

### REQ-008 — Genuine Iceberg publication and promotion

Publication records actual Vortex format, sink/footer row and byte counts,
file-bound field-ID/schema/partition/sort identity, checksum and truthful
DataFile metrics. Omit unavailable optional metrics and absent split offsets
honestly; Vortex segments are not Parquet row groups. Required evidence lacking
native proof is computed/independently verified through the bounded writing
or background promotion path, with that cost included.

Forge promotes the same object unchanged using existing fenced fast append,
v3 row/sequence assignment and reconciliation. Oracle retains Iceberg manifest
planning and builds its own Vortex scan. Do not relabel Vortex as Parquet,
bypass actual Iceberg publication or add a general Iceberg byte reader.
Queries before/after the authority transition return each eligible row exactly
once, including on retry, restart and ambiguous promotion outcomes.

### REQ-009 — Equivalent existing workloads and honest accounting

Use the existing full-size native/OTLP fixtures, SQL, client counts, pod shape,
local backend and phase/window plans for every arm. Published-read setup proves
the actual format and Iceberg promotion, rather than inferring them from file
extension/size or continuing to read only hot data.

The existing L1 persisted-file reads are the primary performance comparison.
The write cases are a secondary cost check for the same replacement.
Equivalent means the same accepted data, query answers, pruning policies,
durability, tenant isolation and resource limits, with identical workloads
and host configuration; it does not require identical physical encodings or
query plans. Include every required Vortex adapter and fork cost.

Reuse these existing selections:

| Category task | Required cases |
|---|---|
| `benchmark:l1:bifrost-reads` | `parquet/point-c1`, `parquet/point-c64`, `small-aggregate-c1`, `parquet/full-scan-c1`, `parquet/span-trace-c64`, `parquet/span-shredded-c1`, `parquet/span-long-tail-c1` |
| `benchmark:l1:bifrost-writes` | `native-write-c1`, `native-write-c64`, `otlp-spans-c1`, `otlp-spans-c64`, `otlp-logs-c1`, `otlp-logs-c64` |

Run each category through its `mise run` task with the cases passed through
`-- --cases`. Format-neutral selector/reader corrections are allowed
consistently across arms; they do not change workloads or add aliases.

Existing file discovery, storage sizing and reports include candidate files
and auxiliary metadata/index bytes. Report existing query throughput/latency,
CPU, write throughput/durable-ACK latency, memory, stored bytes and outstanding
publication work. Missing evidence is unavailable, never zero. Faster ACKs
with greater undrained debt do not establish faster persistence. Preserve
incremental output and account for conversion/validation/promotion work.

### REQ-010 — Repeated comparison and bounded conclusions

On the same quiet named host, run the selected read/write sweeps three times
per arm in order A,C,B,B,C,A,C,A,B, each invocation through its category task
with fresh lifecycle/storage state. Keep existing validity, integrity, sample
floor and cleanup rules; retain invalid records and their reasons without
interpreting their timing values or silently replacing them.
Missed declared phase allowances, failed correctness/integrity checks, missed
sample floors or missing measurement/lifecycle evidence make a case invalid.
Unconfirmed teardown stops the sweep and records subsequent cases as not run.
These use the existing harness rules, not a new time budget or weaker gate.

Use the official readers and paste their saved reports verbatim under the
existing benchmark reporting contract. The current L1 formal Comparison
remains "not available". Interpret supported per-case readings across arms;
do not invent a comparison reader, derived statistics, significance or an
automated adoption threshold. Describe direction as repeatable only when the
three runs agree and reported ranges do not overlap; otherwise report no
measured change/inconclusive at the available resolution.

The answer leads with current Bifrost versus the Vortex candidate (A vs B),
then separates dependency effects (A vs C) from format/integration effects
(C vs B). It identifies gains/regressions/uncertainty per case and records
exact fork/edition/configuration identities and maintenance costs. Report
measured results, tradeoffs, limitations and missing evidence. The maintainer
decides whether to switch to Vortex or stay on Parquet; the experiment does
not produce an adoption recommendation.
A trustworthy unfavorable/inconclusive result is a valid experiment outcome.
No result certifies excluded compaction, remote storage or production adoption.

## Authority and approval boundary

The governing [Bifrost architecture](../../../architecture/bifrost-design.md#persisted-format-experiment-authorization)
records the narrow experimental authorization for this packet. It covers the
format-specific System boundary, Table and row identity, Storage format and
Variant, Assembly/publication, Oracle scans and Scribe hot promotion
provisions, while preserving the production Parquet contract. It authorizes
only the fresh-storage candidate and unchanged-object promotion specified here;
it adds no production format option or data-rewriting compaction support and
does not authorize production adoption.

The remaining unchanged invariants are owned by
[Bifrost durability](../../../architecture/bifrost-design.md#durability-and-visibility),
[resource/failure rules](../../../architecture/bifrost-design.md#resource-and-failure-invariants),
[tenant isolation](../../../architecture/wyrd-security-posture.md#tenant-and-data-isolation)
and [benchmark rules](../../../benchmarks/AGENTS.md).
No PostgreSQL migration is authorized. A discovered schema or architectural
boundary change returns for specification revision rather than being silently
added during implementation. The selected CPU path preserves the repository's
three-platform behavior; one-host timing is not multi-platform qualification.

## Acceptance observations

These observations specify proof, not execution already performed. Use the
existing owning integration/SDK journeys and fork regressions; unit tests
cover pure negative branches, not replacements for the connected path.

| Situation exercised | Observable result / requirement mapping |
|---|---|
| Upgrade the retained forks and run the Parquet control's existing behavior | One interacting source graph; required query/schema/resource/lifecycle regressions remain correct and upstream-equivalent fixes are not duplicated. REQ-001. |
| Write actual native-event and span batches, reopen the Vortex file through Oracle's source, extract a learned key and read the complete Variant | Exact expected values and wire types; the unrelated typed sibling segment remains unread for the supported extraction. Foreign/missing tenant proof refuses before any payload request. REQ-003, REQ-004, REQ-006. |
| Query mixed/residual/null/nested/list/constant values and literal/dynamic paths, with full reads as reference | Same rows and exact text as existing Variant semantics; conservative fallback and typed-statistics guards never discard matches. REQ-004, REQ-006. |
| Write declared Bloom types, probe inserted/equivalent/absent values and inspect malformed policy evidence | Every inserted value survives pruning; ordinary SQL establishes final matches; promotion refuses Bloom columns that differ from policy; an unreadable filter falls back to ordinary evaluation. REQ-005. |
| Refuse an over-budget Oracle query or Scribe claim through the existing reservations, and cancel queued/running work | The existing resource error as on Parquet, no leaked reservation or poisoned state; one-lane execution completes/cancels without deadlock. REQ-007. |
| Merge staged runs, interrupt upload/publication/restart and hold an active reader | Existing ordering, exact rows, custody and operation identity survive; deletion waits on the reader lease; ACK has no encoding/promotion/recording wait. REQ-002, REQ-007. |
| Read through the SDK before and after real promotion, including retry/reconciliation and a distributed participant | The same object enters a genuine Vortex Iceberg manifest with exact evidence/lineage; hot and snapshot-backed results agree without row loss/duplication. Existing tenant refusals hold. REQ-003, REQ-008. |
| Run A/C/B through the selected existing cases and inspect saved official reports | Format/residence evidence, all storage bytes and publication debt are visible; equivalent controls and repetition/validity rules hold; conclusion uses the reported evidence and states its limits. REQ-009, REQ-010. |

## Handoff and revision

### Execution arrangement

The maintainer authorizes the scoped dependency-fork changes. Use a new branch
named `wyrd-vortex` in Wyrd and every affected fork repository, with dedicated
checkouts/worktrees. This is the same branch name in separate repositories,
not a shared Git ref. Do not modify their original branches or Cargo caches.
Record each repository's starting revision before edits. Preserve the
upgraded-Parquet and Vortex checkpoints as immutable revisions and pin exact
fork commits in each Wyrd checkpoint, so rollback and measurement do not depend
on moving branch heads. Benchmark worktrees use the captured A/C/B revisions;
implementation proceeds in one dedicated Wyrd worktree.

Revision 1 records the finalized design and selected forward-upgrade family;
revision 2 adds the explicitly approved cross-repository branch arrangement;
revision 3 makes the primary A-versus-B adoption decision and read-primary,
write-secondary comparison explicit without changing the agreed workloads;
revision 4 reserves the adoption decision to the maintainer and removes the
requirement for an adoption recommendation;
revision 5 puts Vortex under the current Parquet path's memory governance
(REQ-007) and removes per-allocation fallible budget admission, which
Parquet does not have and parity does not need. Revision 5 is **approved** by
the maintainer's explicit agreement to this amendment.
Revision 6 removes checks the Parquet path does not perform: full
consistency validation on every query open, versioned/composite cache keys,
Bloom header/coverage attestation at promotion, fail-closed Bloom read errors
and a blanket ban on CPU work on Tokio workers. Rule: the Vortex path does
nothing the current Parquet path does not do. Revision 6 is **approved** by
the maintainer's explicit agreement.
Revision 7 drops the per-file concurrency cap: Vortex uses its default
in-file parallelism on the existing runtime handle. The cap existed for the
withdrawn per-chunk budget. Revision 7 is **approved** by the maintainer's
explicit agreement.
Revision 8 reports Vortex pruning in the existing Oracle pruning evidence
under Vortex's own units: `files_pruned` is DataFusion's
`files_ranges_pruned_statistics` at the pre-open file decision; row-group
fields count Vortex scan splits pruned by statistics; the Bloom subset counts
splits removed by the Bloom reader alone; page-index rows count rows zone maps
remove inside retained splits. Scan sizing prunes whole files by the footer's
file statistics, then sizes the rest from their zone maps through the shared
segment cache the scan reads. Field and metric names are unchanged; journey
assertions keep their form with counts from the Vortex layout. Revision 8 is
**approved** by the maintainer's explicit agreement.
Revision 4 is **approved** by the maintainer's instruction to write tasks
based on this spec and the agreed design, following the stated approval
prerequisites. The narrow architecture authorization is recorded before this
approval status. This approval does not itself run implementation, change
dependencies, create branches/commits or execute tests/benchmarks.

Independent comprehension check completed after clarifying the preserved fork
behavior, exact workload selections and invalid-run outcomes. No material
comprehension gaps remain; this is not specification approval or implementation
acceptance.
