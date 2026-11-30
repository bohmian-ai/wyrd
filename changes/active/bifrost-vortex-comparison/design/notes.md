# Bifrost Vortex comparison

Status: finalized

## Problem

Determine whether replacing Parquet with Vortex improves actual Bifrost
behavior enough to justify conversion. A standalone upstream DataFusion
benchmark would not answer that question because Bifrost uses its own pinned
dependency forks, persisted-file metadata, and execution paths.

## Desired outcome

A simple, reproducible comparison of unchanged Bifrost and the equivalent
Bifrost candidate using Vortex, with correctness checked before performance.
Report measured differences and the concrete integration changes required.

The maintainer is leaning toward migration and wants evidence strong enough
to inform that direction. Treat Vortex as a serious replacement candidate:
demonstrate compatibility and expose regressions and ongoing fork obligations,
as well as gains. Preference for migration is not a favorable experimental
result. Within the agreed scope, the experiment can justify proceeding with
migration; it cannot approve untested compaction or deployment transitions.

Nothing has shipped. Existing-file compatibility, rollout, backfill and live
migration are outside this decision. Evaluate the implementation we want to
own, using fresh experiment data. Adoption of Vortex is the current preferred
direction, subject to the experiment; recreating its general-purpose encoded
execution machinery in our forks is not the default proposal.

## Constraints and non-goals

User decisions:

- The baseline is Bifrost as it exists, including DataFusion, Parquet, and
  its existing dependency graph.
- Determine the dependencies needed by the equivalent Vortex implementation;
  do not impose an unrelated pinned upstream stack on both arms.
- Keep this a simple comparison. Exclude full-text search and time estimates.
- Compare Scribe -> publication/Iceberg promotion -> Oracle. Forge compaction
  is outside this experiment (explicitly agreed during design).
- This request designs the experiment; it does not authorize implementation
  or benchmark execution.

## Proposed implementation

### First implementation step: prove the file/scan integration

Build one focused integration proof in Bifrost's existing owning test lane,
using its actual workspace dependencies and forks:

1. Establish the recommended upgraded foundation: forward required fork
   behavior to DataFusion 56.0.0 and Arrow/Parquet 60.2.0, advance the existing
   Iceberg/distributed/compaction forks to that graph, and preserve a working
   Parquet control. Then integrate Vortex 0.95.0. Follow the classified patch
   and API map in dependency-upgrade-analysis.md; do not replay fixes already
   supplied upstream.
2. Encode representative existing Bifrost Arrow batches into a real Vortex
   file: native event data and spans with exact Variant attributes, including
   frequent and residual keys. Carry file-bound tenant metadata through the
   intended native metadata mechanism.
3. Query that file through the candidate DataFusion source, asserting exact
   values and projected/filter results, including nested Variant access and
   tenant-proof rejection before decoding.

The deliverable is a passing integration proof plus the concrete dependency
and fork diff. A successful compile alone is insufficient. A standalone
upstream benchmark, timing comparison or full Scribe rewrite is not this step.
If an invariant requires redesign, report the incompatibility and alternatives
before substituting a different representation or dependency architecture.

This resolves the first technical uncertainty before extending the slice into
Scribe publication and Iceberg promotion. It does not claim that direct-file
queries already prove the complete experiment. Once the slice works, connect
the same writer/reader to the full agreed flow below, then measure it with the
existing benchmark harness.

### Next implementation step: complete the persisted-file journey

Connect the proven writer/scan integration to the existing owners:

1. Submit native rows and spans through the existing SDK/OTLP ingress. Scribe
   writes staged runs and final Vortex objects under its existing claim,
   memory, WAL custody and acknowledgement boundaries.
2. Publish those objects through the real fenced file-list commit using exact
   Vortex writer-derived evidence. Oracle reads them as published hot objects.
3. Extend the existing Iceberg integration and Forge unchanged-object promotion
   to validate and append those same objects, then switch Oracle authority
   through the existing promotion handoff.
4. Query through the SDK before and after promotion. Assert exact values and
   row identity, correct Variant filtering, and no missing or duplicate rows.
   Verify that the files and scans actually use Vortex and that a promoted
   read reaches the Iceberg-backed path rather than silently staying hot.

The deliverable is a passing SDK -> Scribe -> publication -> Iceberg promotion
-> Oracle -> SDK journey on fresh storage, supported by focused failure and
recovery coverage for the changed owners. Compaction remains excluded. Once
that journey and the affected checks pass, the candidate can run the agreed
benchmark comparison; isolated file-scan timings are not substituted for it.

### Agreed task split

Two cohesive implementation tasks are sufficient; do not split the initial
file/scan proof into a separate task merely because it is the first milestone.

1. **Implement the Vortex persisted-file path.** Capture the baseline source
   identity before candidate edits. Resolve dependencies against the actual
   forks, prove the file/scan integration, then connect Scribe staging and
   publication, unchanged-object Iceberg promotion, and Oracle. Include the
   necessary harness file-format accounting/label corrections and focused
   correctness, tenant, promotion and recovery coverage. Complete the affected
   checks. This task ends with a working candidate, not benchmark results;
   Forge compaction stays excluded.
2. **Run and report the comparison.** Depends on the first task's working,
   verified candidate. Use the same existing workload selections and resource
   shape for the captured baseline, upgraded Parquet control and Vortex
   candidate. Follow the agreed repetition,
   validity and reporting protocol; produce the measured comparison,
   tradeoffs, limitations and missing evidence for the maintainer's decision. Integration failures return to the first task
   instead of being worked around inside the benchmark or hidden in results.

This is the agreed grouping, not a generated task packet or authorization to
start either task. Specification and planning preserve it after specification
approval.

### Comparison arms

Implementation uses one dedicated Wyrd worktree. The maintainer explicitly
authorizes scoped fork changes and requires the new branch name `wyrd-vortex`
across Wyrd and every affected fork, each in its own repository checkout.
Record starting revisions; leave original branches and Cargo caches untouched.
Preserve immutable upgraded-Parquet and Vortex checkpoints with exact fork
pins, then benchmark A/C/B in separate clean snapshot worktrees. Branch names
are shared by convention; refs remain repository-local. No Git mutation has
been performed by this design/spec authoring.

- Baseline: current Bifrost implementation and lockfile, captured by immutable
  revision when the experiment is implemented.
- Candidate: that same baseline plus the minimum changes needed for the agreed
  persisted-file path to use Vortex. The recommended family is DataFusion
  56.0.0, Arrow/Parquet 60.2.0, Vortex 0.95.0 and existing object_store 0.14.2,
  with required fork behavior forward-ported. Preserve and advance our existing
  Iceberg/distributed/compaction forks; their independently latest published
  versions are not compatible replacements. See dependency-upgrade-analysis.md
  for immutable release bases and retained/upstreamed patch groups. Dependency
  resolution and compilation remain implementation proof.
- Control: Parquet on that same upgraded foundation. The recommended forward
  port changes shared dependencies, so this arm is required to distinguish
  dependency effects from format effects. Preserve unchanged Bifrost as the
  original baseline; do not move it onto the upgraded stack.

Use separate revisions and fresh harness-owned PostgreSQL, WAL, and object
storage for each arm. No runtime format selector, mixed-format deployment,
existing-data migration, public format option, or new benchmark runner is
needed. The candidate is an experimental replacement in its own revision,
not a second production storage mode. The captured revision and lockfile are
part of every result. Any measurement-only harness corrections needed by both
arms are applied identically and reported separately from server changes.

### Connected implementation flow

1. The existing native/OTLP clients load their existing deterministic rows
   through Gate and Scribe. Authentication, managed fields, canonical IPC WAL,
   batch identities, append acknowledgement, leases, and fences remain intact.
2. Scribe encodes staged runs and final objects using Vortex in the candidate,
   preserving bounded memory, canonical sorting, deterministic claim/object
   identity, partitioning, table version, checksums, and recovery custody.
   Reuse current logical layout policies. Map their Parquet-specific physical
   pieces to supported Vortex equivalents and document any non-equivalence;
   do not silently remove a pruning policy to make the adapter compile.
3. Publication commits actual Vortex file metadata and writer-derived Iceberg
   evidence. Forge's unchanged-object promotion validates that evidence and
   appends the same objects to Iceberg. Do not label Vortex files as Parquet,
   bypass Iceberg, or replace real publication with direct file registration.
4. Oracle reads the files through the existing tenant-bound source/provider
   path, using native Vortex scans and process caches. It validates file-bound
   tenant ownership before decoding, adapts the retained table schema, and
   preserves projection, predicates, exact Variant semantics, memory charging,
   cancellation, and accounting. Keep the existing shared object-store owner.
5. Run correctness proof through both hot-published and promoted Iceberg
   authority. Query the same rows across promotion and require exactly one
   copy. Then run the existing published-file and write benchmark cases.

Forge's data-rewriting compaction does not run in the experiment. Do not add
compaction support, migration handling, a generic file-format framework, new
SDK behavior, or a new configuration surface. The benchmark setup must keep
this exclusion equivalent in every arm. If current setup permits compaction
to change files during measurement, correct setup consistently; do not leave
the candidate with a hidden maintenance failure or backlog.

### Existing owners to extend

Paths below are relative to `crates/vala/vala-bifrost-redux/src/`:

| Owner | Necessary experiment work |
|---|---|
| `scribe/parquet_writer.rs` (`ParquetBatchEncoder`, `encode_ordered_claim`) | Equivalent staged/final Vortex encoding and bounded reads needed by merge/recovery. |
| `scribe/promotion.rs`, file-list publication | Genuine Vortex `DataFile` evidence rather than Parquet-only validation/reconstruction. |
| `oracle/exec.rs` (`TenantParquetReaderFactory`, `hot_parquet_scan`) | Tenant-checked Vortex scans, schema/predicate adaptation, caches and scan accounting. |
| `parquet/variant_residual.rs`, layout consumers | Equivalent frequent/residual Variant learning and selective access needed by the tested queries. |
| `forge/scribe_promotion.rs` | Validate file-derived Vortex evidence and promote unchanged objects into Iceberg. |
| Current DataFusion and Iceberg forks | Only the adapter, file-format, metadata and scan support the connected path requires. |
| Existing `capacity` query setup and readers | Recognize actual Vortex files and preserve storage-byte and integrity checks; no separate recorder. |

These are responsibility boundaries, not a mandate to preserve Parquet names
for Vortex implementations or invent a trait per format. Private symbol/file
shape and the smallest compatible fork patch are implementation-owned.

### Recommended implementation contracts

The [conversion implementation design](conversion-analysis.md), sections
9–13, supplies the agreed approach rather than leaving the four source gaps as
an option list:

- Forward-port required fork behavior to DataFusion 56.0.0 and Arrow/Parquet
  60.2.0, using Vortex 0.95.0. Retire proven upstream equivalents while
  preserving Variant, field-ID, per-file planning and resource contracts. Use
  frozen core formats plus a narrow owned edition for required layouts;
  do not enable all preview encodings.
- Store the original Arrow IPC schema, nested field IDs and immutable sealing
  facts in native file metadata. Validate them against the actual file and
  retained definition before any payload decoding, using a narrow post-open
  adapter hook and existing tenant/error/cache owners.
- Add an owned Variant layout with independently readable validity,
  metadata, residual and typed children, and a frozen List layout for the
  nested paths. Reuse existing structural decomposition, learned shredding
  and exact Arrow Variant reconstruction. Preserve supported leaf-only reads.
- Add a versioned Bloom wrapper using our existing SBBF primitives and
  resolved writer policy. Store checked per-zone filters inside the file;
  pruning shares exact value encoding with insertion and never substitutes
  membership for the SQL predicate. Promotion verifies actual coverage.
- Share the existing DataFusion Variant helper between its UDFs and the
  native converter/kernel, preserving exact text/JSON/null/path semantics.
- Use streaming V1 scans and existing resource owners. Port selected Vortex
  allocation paths to fallible budget leases, retain charges through Arrow
  output/cache lifetimes, and dispatch CPU work through our admitted lanes.
  This is substantive fork work, not allocator-constructor configuration.
- Derive truthful Vortex DataFile evidence through the existing promotion
  owner. Recompute required missing metrics in a bounded projected scan and
  include that cost; omit optional unavailable metrics honestly. Iceberg keeps
  manifest planning and unchanged fast append; no general byte reader is added.

The candidate includes these integration costs in its measurements.
It preserves logical semantics and current physical policies; it does not
silently substitute native defaults that lack those policies. These contracts
are finalized design decisions, not an approved implementation contract. Source
inspection found no impossibility; dependency compilation, complete selected
allocation-path coverage and runtime proof still belong to Task 1.

### Workload and measurements

Reuse the current full-size `capacity` fixtures, generated through the real
native and OTLP write paths. Keep their row counts, values, query predicates,
client counts, phase/window plans, and expected answers unchanged. Do not
export a simplified corpus or stringify Variant. The existing forced-tier
fixture setup already waits for published data; setup additionally proves
actual encoded format and successful promotion without compaction. The
promotion proof must not be inferred solely from a file count or extension.

The existing L1 persisted-file reads are the primary performance comparison;
the write selection is a secondary cost check. The primary decision compares
unchanged Bifrost/Parquet (A) with equivalent Bifrost/Vortex (B). The upgraded
Parquet control (C) is required to explain dependency-upgrade effects.

Use this published-read selection, confirmed with `--list-cases`:

```sh
mise run benchmark:l1:bifrost-reads -- --cases parquet/point-c1,parquet/point-c64,small-aggregate-c1,parquet/full-scan-c1,parquet/span-trace-c64,parquet/span-shredded-c1,parquet/span-long-tail-c1
```

The current `parquet` selectors identify the existing forced-published plan.
They are not proof that the candidate executed Parquet. If the harness must
rename format-specific selectors/report labels, use one format-neutral plan
in all arms, without compatibility aliases, and record the final commands.
Do not alter fixture/load/measurement semantics in that adjustment.

Use this write selection:

```sh
mise run benchmark:l1:bifrost-writes -- --cases native-write-c1,native-write-c64,otlp-spans-c1,otlp-spans-c64,otlp-logs-c1,otlp-logs-c64
```

The write cases measure rows through durable append acknowledgement, including
background encoding/publication cost over their windows. They do not measure
standalone codec throughput or wait for publication per request. Report
outstanding work as recorded by the harness; faster acknowledgements with
greater undrained publication debt do not establish faster persistence.

Use the standard configured pod shape and local object-store backend already
owned by these cases, on the same quiet host, serially. Use existing warmup,
windows, repetition aggregation, integrity checks, sample floors and cleanup.
Keep those per-case plans unchanged. To test repeatability and host-order
effects, repeat the complete selected read and write sweeps three times per
arm. With original baseline A, Vortex B and upgraded Parquet C, use A, C, B,
B, C, A, C, A, B. Each invocation goes through its existing category task; do not
create a script/loop or change a window to implement this protocol. Every
invocation has fresh fixture/storage state. Record all invocations, including
invalid ones; an invalid record is excluded from performance interpretation
with its reason retained, never silently replaced by a favorable run.

Do not add new memory budgets, cache flushes, remote storage, concurrency
levels, synthetic host load, or phase durations. Source
changes are measured as separate revisions with the same task flags. No
profiling in the primary comparison; diagnose later only when reports cannot
explain a result.

Report existing query throughput, server CPU per query, server query p99
(p95 for full scan), write throughput, durable-ACK p99, server CPU per 1,000
rows, available resident/governed memory and stored bytes, plus publication
debt. Verify the existing file accounting includes Vortex: `query/mod.rs`
currently discovers `.parquet` files explicitly. Missing Vortex readings must
be fixed in the existing recorder/reader, never reported as zero or collected
through an ad hoc script. Do not create additional metrics unless an agreed
comparison quantity genuinely lacks an existing reading.

### Correctness, failure, and interpretation

Before performance, exercise the real client -> server -> client path for
both native data and spans. Assert exact expected answers and Variant types,
including binary IDs, null versus missing keys, and shredded/residual access.
Verify missing/foreign tenant file proof is rejected before row decode;
publication/promotion preserve checksum, partition, table version and row
identity; promotion authority changes neither duplicate nor drop rows.
Exercise staged-run/restart recovery for the changed encoder path using the
existing owning tests. Run the affected integration and Scribe/Oracle/Forge
promotion journeys; do not add a new public surface or duplicate all SDK
journeys merely for a physical encoding change.

A build, correctness, tenant, format, promotion, recovery, or harness validity
failure is an explicit integration result, not a timing result. Preserve the
failure evidence; do not bypass the failed property, fall back to Parquet, or
revise the dataset/query to obtain a favorable measurement. Report a required
architectural redesign before taking a different approach.

Each arm must produce valid records under the existing rules. Paste the saved
summary/report output verbatim and interpret its actual readings. The current
L1 reporting contract says formal Comparison is "not available"; do not invent
statistical significance, a new comparison reader, derived percentage tables,
or an automated adoption gate. Present the baseline, candidate and required
control reports together, identify which costs increased/decreased, and label
inconclusive readings honestly. For each case and metric, call a direction
repeatable only when the three complete runs agree and the observed ranges
do not overlap; overlapping readings are inconclusive at this resolution.
Compare reported latency bucket intervals as intervals, not fabricated exact
percentiles. This is a conservative descriptive rule, not a significance test
or a new formal L1 comparison method. If the existing official reports lack
the needed ranges, say that repeatability is unproven rather than deriving
hidden measurements with a script. This reporting limitation must be explicit
in the handoff; additional reader work needs a concrete missing quantity.

There is no user-approved numerical threshold
for adopting Vortex. The maintainer decides whether measured benefits warrant
the integration burden.

The final answer must separately state:

- Compatibility: whether exact schemas, Variant semantics, tenant proof,
  publication, promotion and recovery worked; enumerate any unsupported case.
- Performance: repeatable gains, repeatable regressions and inconclusive
  cases, with latency, CPU, memory, stored size and publication debt visible.
  Keep individual cases visible; an aggregate win cannot hide a regression.
- Attribution: baseline-to-candidate system effects and
  control-to-candidate format effects. Do not attribute a shared-stack upgrade
  to Vortex.
- Adoption work: exact dependency/fork revisions and retained patches,
  unsupported upstream integration used, required platform validation, and
  remaining compaction and transition work. Unsupported upstream status is
  a maintenance obligation, not a performance failure or an automatic veto.

Report measured results, tradeoffs, limitations and missing evidence. The
maintainer decides whether to switch to Vortex or stay on Parquet; the
experiment does not produce an adoption recommendation. No result declares
the production migration complete.

Success for the experiment is a trustworthy answer: whether the candidate
works on the agreed path, what it changes, and the observed performance and
resource differences. Vortex need not win for the experiment to succeed.
The conclusion is limited to this host, local storage, fixtures, and workload
plans; it does not certify remote-store performance, Forge compaction, mixed
files, live migration, or production readiness.

## Evidence and rationale

The [dependency upgrade analysis](dependency-upgrade-analysis.md) compares
released DataFusion 56, Arrow/Parquet 60.2 and Vortex 0.95 against our actual
fork patches. It recommends the forward port, identifies fixes already
upstream, and maps still-required features and changed APIs, including the
Parquet morsel planner. Retaining our Iceberg/distributed fork contracts is
necessary; their independently latest published versions target older
families. This supersedes the earlier current-graph-backport recommendation.
No manifests or fork sources changed; no dependency resolution, builds, tests
or benchmarks were run.

The completed [conversion implementation analysis](conversion-analysis.md)
establishes a possible current-graph backport and recommends streaming V1 at
its inspected revision. Its dependency recommendation is superseded by the
upgrade analysis. Revalidate exact APIs against release 0.95 rather than
assuming develop-only conveniences. Its physical/runtime design remains
applicable. It identifies four incorrect automatic-parity
assumptions: Arrow field metadata/IDs are not preserved natively; default
Variant layout does not make shredded keys independently readable; stable
persisted Bloom support is unfinished; and our Variant UDF contract differs
from the built-in converter. Sections 9–13 now design their replacements:
file-bound schema/seal validation, owned Variant/List/Bloom layouts, shared
operator semantics and fallible CPU/memory integration. Oracle already uses
Iceberg for file planning and owns its byte scans, so a general native
Iceberg Vortex reader is unnecessary for this scope. These are source
conclusions and proposed implementation contracts, not runtime evidence.
Equivalent selective access is supplied by the proposed owned layout, not
assumed to be a demonstrated capability of the default native writer.

The [remaining conversion gaps](conversion-gaps.md) identify what broad source
research has not settled: exact adapter/fork changes, trusted native file
metadata, bounded encoding, Variant/pruning, Iceberg evidence, Oracle resource
ownership, recovery and harness proof. A focused worker investigation owns
the supporting `conversion-analysis.md`; this research does not authorize
implementation or benchmark execution.

The [repository-wide Vortex source research](vortex-research.md) traces the
CPU encoding, compute, writer, file/I/O, scan and Arrow/DataFusion boundaries
at upstream commit `fbcb7f91dfdc4fe494c9fc6e19117f1a68fa2915` and surveys the
remaining workspace areas. It separates transferable techniques from benefits
requiring Vortex representations. It also records actual integration risks:
host-wide writer defaults, memory admission, file metadata/tenant validation,
Arrow materialization/copying, cache lifetimes, and the opt-in V2 scan path.
These are source findings; none has been measured in Bifrost. Use them to
preserve the existing execution and resource boundaries in the agreed
experiment, not to add unrelated features or assert an unproven speedup.

The preceding read-only investigation identified Parquet-specific ownership
in Scribe, Oracle, promotion, Variant layouts, and Forge compaction. The actual
dependency graph combines a DataFusion 55.1 fork with Arrow 60; published
Vortex adapters do not establish drop-in compatibility. These are source
findings, not build or runtime verification.

Repository evidence:

- [Benchmark contract](../../../../benchmarks/AGENTS.md) and
  [existing setup, metrics, phases and reporting](../../../../benchmarks/README.md).
- [Current dependency pins/fork rationale](../../../../Cargo.toml), with
  DataFusion 55.1, Arrow/Parquet 60, object_store 0.14.2 and Iceberg 0.10.
- `capacity/query/isolated.rs::Isolated::prepare` loads the real fixtures and
  calls `Residence::settle`; it also collects Parquet-specific stored bytes.
- [Bifrost storage, Variant and promotion authority](../../../../architecture/bifrost-design.md).
- `mise run benchmark:l1:bifrost-{reads,writes} -- --list-cases` was executed
  during design to verify selectors; it performs no build or benchmark.

Upstream findings carried from the read-only investigation, not experimentally
verified: [Vortex 0.93](https://github.com/vortex-data/vortex/blob/0.93.0/Cargo.toml)
uses the DataFusion 55/Arrow 59 family, while
[0.94](https://github.com/vortex-data/vortex/blob/0.94.0/Cargo.toml) uses
DataFusion 56/Arrow 60.1. Neither establishes compatibility with Wyrd's
DataFusion 55/Arrow 60 fork. The
[Iceberg Rust Vortex preview](https://github.com/apache/iceberg-rust/pull/2835)
and [Variant conversion limits](https://github.com/vortex-data/vortex/blob/0.94.0/encodings/parquet-variant/src/arrow.rs)
explain why real build and journey proof belong in this experiment.

## Decisions and alternatives

The user rejected a standalone format benchmark and hardcoded upstream
dependency versions because those would not compare current Bifrost with its
equivalent Vortex implementation.

The maintainer agreed to proceed to specification with the complete design
and the upgraded dependency foundation. Earlier numeric performance thresholds
were not adopted: retain per-case evidence for the maintainer's decision,
without an arbitrary automated adoption gate.

Selected scope: unchanged-object Iceberg promotion is included; Forge
compaction is excluded by explicit user agreement. This tests actual Bifrost
publication and query integration without expanding into a full conversion.

## Standards conflicts

The architecture currently specifies Parquet and Parquet-specific tenant
proof and Variant layout behavior:

- `architecture/bifrost-design.md`, system boundary: Iceberg-managed Parquet
  is the analytical system of record.
- Table/row identity: tenant ownership is proven from the
  `wyrd.bifrost.tenant` footer key before decoding.
- Storage format and Variant: Iceberg v3 and standard Variant representation
  and shredding semantics.
- Assembly/publication and Scribe hot promotion: exact writer/footer-derived
  Iceberg `DataFile` evidence, unchanged-object promotion and authority handoff.

The agreed scope is an experimental candidate preserving tenant safety,
semantics and durability, not approval of a production conversion. The
authority change carried into specification is a narrow experimental
authorization for this packet while leaving the production Parquet contract
in place. That narrow authorization is now recorded in the owning architecture for
specification revision 4; production adoption remains unapproved.
Do not edit architecture to match candidate code or imply that the current
Parquet contract already permits Vortex production storage.

## Open questions

None that materially changes the agreed solution. The required experimental
authority update is recorded in the Bifrost architecture for the approved
specification. Builds, exact compatible API corrections, allocation-path coverage
and runtime results are implementation proof, not reasons to keep designing.

Dependency patch versions, private Vortex adapter shape, actual metadata API,
and exact fork edits are evidence-driven implementation choices. If Vortex
cannot preserve a required invariant without a material redesign, return that
finding to the maintainer rather than silently weakening the experiment.

## Handoff

The approved specification carries this agreement into the two-task grouping:
complete and verify the upgraded Vortex candidate, then benchmark the three
arms. Link conversion-analysis.md and dependency-upgrade-analysis.md as
supporting implementation research; the selected family in the latter
supersedes earlier backport references. [Specification revision 4](../spec.md)
is approved, and its two-task packet carries this flow into implementation
and measurement. No Vortex implementation, builds or measurements have run.
