---
id: SPEC-bifrost-vortex-nextgen-olap
revision: 4
status: approved
---

# Bifrost Vortex: prepared execution, reuse and retirement

## Outcome and scope

Bifrost must reach the structural plan's local ClickBench acceptance targets
without weakening Wyrd's SQL, tenant, durability or resource contracts. The
remaining work makes Oracle consume the prepared Vortex representation through
a fused execution path, reuses predicate work and exact metadata, and removes
the superseded engine. Each optimization remains an attributable experiment
whose failures and lessons are retained for a future paper.

For example, a repeated string aggregation must stop rebuilding the same
dictionary representation and processing full strings for every row. It should
consume charged prepared data and dictionary codes, update exact aggregate
state, and materialize the strings actually needed by its result. A passing
query that silently uses only the old or general path does not prove that this
optimization was delivered.

This specification covers phases 3–5. Phases 1–2 and their Gate 3 R4 remediation
closed on pinned candidate `c7c693caa2` / `0bb9b36842` (Vortex `50bc9d8690`,
Compaction `be6db90f44`), delivering the per-statement source snapshot and
distributed captures, independently sorted immutable Vortex parts (Option A,
whose key ranges may overlap across parts), and a single unified CLOCK
`ImmutableFileCache`. The source-selection prerequisite (per-statement snapshot
including distributed captures) remains mandatory and cannot be waived here.

The agreed solution and rationale are in the finalized
[design](design/notes.md) and [competitor research](design/competitor-grounded-conflicts.md).
The [structural plan](structural-plan.md) remains the selected roadmap over
older plans. This revision records the Vortex-only decision and the agreed
corrections to the older phase documents. Those documents remain research provenance, not competing
requirements. No draft document overrides repository architecture.

The corrections carried into this revision are explicit: preserve SQL
equivalence rather than unconditional integer AVG answers (REQ-006); require
complete, visibility-correct selections (REQ-005); constrain two-pass and
sorted/Top-K elimination to their sound domains (REQ-003); treat per-query
allocations as hypotheses while keeping global thresholds binding (REQ-009);
and use the maintainer's validation sequence below rather than the older gate
numbering. Phase 4 consumes the phase-2 layout rather than rewriting it.

## Connected implementation and boundaries

The caller uses the existing Bifrost SDK/HTTP/MCP surface. Oracle retains
permission checks, the pinned published cut and live-source selection, then
plans through DataFusion. A supported physical subtree consumes Vortex's
existing IO, scan pipelines and charged prepared data. It executes bounded
tiles or dictionary-code operations and returns exact aggregate/Top-K state
through the existing local or distributed result and terminal path.

| Phase | Delivered responsibility |
|---|---|
| 3 | Prepared tile execution and fused consumers, dictionary-domain aggregation, distinct with aggregate riders, restricted two-pass candidate admission, proven-order pruning and late materialization. |
| 4 | Dictionary-expression reuse, exact row-selection reuse and eligible metadata contributions through the phase-3 path. No further persisted-layout rewrite. |
| 5 | Remaining consumer migration and legacy deletion, integrated local qualification, and durable research evidence. |

The prerequisite outputs are charged post-wrapper segments and FlatDicts,
real field-ID/granule statistics with exactness and overflow witnesses,
new-edition geometry and verified sort metadata. Those must come from the
accepted phase 1–2 production writer/reader/cache path, not hand-built
replacement fixtures. A missing prerequisite returns to its existing owner;
phase 4 cannot manufacture evidence to conceal it.

DataFusion and Vortex stay. Reuse Vortex's scan/encoding/expression machinery
and the existing Bifrost query, memory, cache and lifecycle owners. The
Bifrost–DataFusion boundary owns typed SQL eligibility and aggregate consumers;
Vortex owns reusable representation-level operations. Do not create another SQL
engine, source reader, scheduler or expression framework to replace existing
owners. The selected reference columnar engine/ClickHouse algorithms include their eligibility,
visibility, error and resource conditions; a different algorithm needs evidence
of a benefit under the same required behavior.

Fusion remains part of the solution without JIT. Runtime code generation is
excluded from this change. Wyrd's fused implementation remains safe Rust;
hardware-specific kernels stay in Vortex behind its portable runtime dispatch.
A future partial JIT need not cover every SQL type,
but is not required for bounded decoding, reduced intermediates or fused
filter/aggregate updates. A smaller codebase alone is not evidence of speed.

## Requirements

**REQ-001 — The replacement executes through real consumers.** When Oracle
plans a supported persisted subtree, the new path executes it on cold and warm
queries, including cached-plan source rebinding, fresh per-execution state and
applicable follower execution. It preserves schema, partitioning and partial
state contracts. Unproven operator shapes retain general DataFusion execution
before execution starts. Failure after execution begins follows the existing
terminal contract; it never resumes in a second engine after output escapes.

**REQ-002 — Prepared decoding preserves rows without repeated tile allocation.**
For a supported segment, preparation resolves its encoding representation once
and retains its charged backing owner. Execution consumes at most 1,024 values
per tile in reusable scratch, with no heap allocation per decoded tile. The
prepared integer domain covers signed/unsigned 8/16/32/64-bit lanes with the
phase-2 Primitive, BitPacked/BitPackedV2, FoR, RLE and Constant representations,
including patches and slices; dictionary-code consumers use the actual
prepared dictionary owner. It
preserves row positions, final-tile length, patches, slices and logical/ancestor
validity. The new-edition storage/pruning unit remains 8,192 parent rows inside
65,536-row aligned segments. Unsupported encodings and old-edition files have
a correct generic read path; they do not trigger a parallel decoding framework.

**REQ-003 — Fused relational work preserves SQL semantics.** Filtering,
grouping, distinct, ordinary aggregate riders and Top-K/LIMIT return the same
typed SQL results and allowed error behavior as the pinned DataFusion
contract. Preserve nulls, duplicate row multiplicity, HAVING, OFFSET and every
ORDER BY key. Grouping, distinct and merge key identity follows these rules:

- A routing-hash collision is resolved by comparing the complete key image,
  never by routing-hash equality alone.
- An eligible dictionary-encoded string key's identity is both 64-bit words of
  its process-seeded 128-bit SipHash-2-4 fingerprint. Eligible probes compare
  those words without decompressing a representative; each group retains an
  independent output representative for materialization.
- A byte-valued key without that fingerprint keeps exact byte equality.
- SQL NULL is distinct from every non-null key image.
- Local dictionary codes never establish identity across dictionaries.

Revision 4 deliberately supersedes the earlier guarantee that grouping hash
collisions require exact value comparison: for eligible fingerprinted
dictionary strings, equal 128-bit fingerprints define the same group. No claim
of mathematically exact byte identity follows from fingerprint equality.
Sorted skipping and
early stopping require sound bounds/order evidence, not correlation. Scalar
two-pass admission uses the accepted restricted rule, retaining all possible
winners under its supported tie/null semantics; other shapes use ordinary
aggregation. Estimates may choose a cheaper correct algorithm, never eliminate
a possible result. Deferred expression/string work must not suppress an error
the ordinary plan is required to raise.

The delivered families include scalar count/sum/average/min/max, string
dictionary-domain grouped counts and live-code transforms, exact distinct
with ordinary aggregate riders, multi-key grouping, eligible two-pass
count-descending selection, row Top-K/late payload gathering and unordered
grouped LIMIT. Their semantic variants above must remain correct. Joins,
windows, grouping sets, volatile expressions and unsupported nested operations
remain general DataFusion shapes; merely falling back for every required
family does not deliver that family's optimization.

The selected scalar two-pass rule applies to count-descending grouped plans
where its scalar first-pass key belongs to the final group key, and any
secondary ordering relevant to singleton admission follows that scalar key's
order. With bound N including OFFSET, retain every scalar key occurring more
than once and enough singleton keys in the applicable tie order to cover N
possible winners; with no specified tie order any SQL-permitted selection
suffices. Admit NULL conservatively. Counts and membership use all selected
input across files/partitions. Final aggregation consumes every row of admitted
groups. If HAVING, expression errors, ordering or aggregate semantics cannot
support this argument, use ordinary aggregation. Cost estimates affect whether
the proven optimization pays, never which possible winner is dropped.

**REQ-004 — Resources remain owned until their consumers release them.**
Preparation, scratch, aggregate/candidate state, cached representations and
in-flight construction use the existing process/query memory roots. Governed
allocation follows fallible admission, and retained backing allocations stay
charged across aliases, eviction and asynchronous consumers. Refused cache
admission continues through correct uncached execution within admitted query
resources; actual query exhaustion retains existing typed failure behavior.
Workers check cancellation between granules and settle their retained work on
completion, failure, cancellation, deadline or drop under the existing lifecycle.

**REQ-005 — Cached selections represent only completed, equivalent work.**
Extend `ImmutableFileCache` with tenant-scoped dictionary-expression and
condition reuse. Identity binds the immutable object, adapted field/schema,
dictionary slice and bound expression semantics, including relevant options.
Only evaluations safe to reuse without changing volatility or error semantics
are eligible. Condition entries distinguish Unknown, None, All and Mixed;
interrupted or unexamined coverage is never published as a negative result.
A part total is available only after complete coverage. Apply visibility the
source supports before returning rows or using a count. Physical predicate
masks may be reused separately when that source owner supports it. Oracle
continues to refuse published snapshots carrying Iceberg delete files before
mask or metadata reuse. Bloom evidence contributes only what it proves for
that predicate.
Concurrent misses coalesce, and cancelling one waiter does not cancel other
queries. Cache predicate intermediates, never final SELECT results.

**REQ-006 — Metadata contributes only a proven typed answer.** For a pinned
file/granule, exact counts and aggregate evidence may replace decoding when
they reproduce the scan's result and partial state. Unknown/inexact evidence,
unaccounted supported visibility, schema incompatibility or ancestor validity
falls back to scanning the affected contribution on a readable source. Integer SUM uses actual
persisted wide-sum/overflow evidence and composes metadata/scanned contributions
with DataFusion's null and wrapping behavior, including cross-contribution
overflow. AVG uses sum/count metadata only under a whole-aggregate proof of
equivalence to its Float64 state and finalization; otherwise it scans.
Float/decimal SUM and COUNT(DISTINCT) remain scan based. Preserve empty/all-null
COUNT versus SUM/AVG results. No metadata answer bypasses source authority,
permission, field-ID adaptation or required stale-object detection.

**REQ-007 — Existing Wyrd behavior remains intact.** Preserve the owning
[Bifrost architecture](../../../architecture/bifrost-design.md) and
[security posture](../../../architecture/wyrd-security-posture.md): tenant
separation, permission/non-blocking audit behavior, complete persisted/live
source selection, fenced durable publication, WAL/fsync, terminal streams,
old-edition reads, nested/Variant types and field-ID evolution. General joins,
windows and unsupported shapes retain DataFusion behavior. Add no new hot-path
coordination/recording wait, per-query PostgreSQL statement, platform gate,
caller-selected engine/format mode or benchmark-specific production branch.
Vortex is Bifrost’s only persisted data-file format. Preserve supported older
Vortex editions. Iceberg v3 remains the publication authority. Migration of an
existing Parquet warehouse requires a separate decision.

**REQ-008 — Retire replaced responsibilities once.** Each delivered replacement
retires its superseded production responsibility and callers together. During
migration the old tree may retain distinct unreplaced capabilities, but not a
selectable duplicate for an already replaced capability. At phase-5 exit,
`crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/` is absent and no
consumer depends on it. Preserve necessary behavioral coverage and old-edition
reads at their real owners. Historical file counts, net LOC forecasts and a
new module name cannot substitute for this closure or measured improvement.

**REQ-009 — Meet the fixed local acceptance contract.** Qualify the integrated
candidate on the 9950X at 16 effective CPUs and 32 GiB, default `tuned = no`,
using the official 100-file, 99,997,497-row input and all 43 queries. The final
record must meet every threshold below with correct results in every measured
repetition. A reused-state query run cannot establish a new load-time result.

| Measurement | Intermediate stop/go | Final acceptance |
|---|---:|---:|
| Sum of per-query best hot times | ≤ 2.00 s | ≤ 1.39 s |
| Raw hot geometric mean | ≤ 14.0 ms | ≤ 8.7 ms |
| Total measured storage-root bytes, including metadata | ≤ 7.0 GiB | ≤ 7.0 GiB |
| Dead data-object bytes | 0 B | 0 B |
| Fresh durable sorted load through publication | ≤ 75 s | ≤ 75 s |

Raw hot times use the smaller of the second and third successful repetitions;
raw geomean uses the existing runner's documented log-domain calculation,
not the official shifted ratio score. Report active data separately; zero
dead data compares live versus total data-object bytes, not active payload
versus metadata-inclusive storage. Account for other applicable submission
costs separately rather than declaring WAL/Postgres outside the root to be zero.

Phase 3 exit applies the Stage 1 qualification matrix in TASK-003. Check the
intermediate global threshold after phase 4, before final phase-5
qualification. A miss pauses advancement for diagnosis and a maintainer
decision. Passing it alone is not completion, and missing final targets
remains unmet acceptance. Per-query allocations/speedups are registered
hypotheses, including Q03's unproven allocation; do not change SQL, omit queries,
move global thresholds or substitute projections to report PASS.

**REQ-010 — Preserve reproducible experiments and honest comparisons.** Every
phase and each bounded part of its plan updates the existing
`experiment-log.md` as the work proceeds, rather than waiting for phase or
program closeout. Before implementation/test execution, record the current
hypothesis, expected outcome/falsifier and planned test or measurement. For
measured changes, identify the principal variable, fixed workload/method and
exact Wyrd/fork candidate/control identities, including dirty patch identity
for diagnostic trees.

After each part's tests, mini benchmarks, profile diagnosis, full benchmark or
remediation, update that entry with the exact commands and evidence links,
actual results, verdict, failures, limitations, learning and resulting next
step or revised hypothesis. Retain failed attempts and explain material
revisions; never overwrite them into a success-only history. Mark evidence
not run, deferred or not applicable with its reason instead of implying PASS
or fabricating a result. A non-measurement part still records its purpose,
validation outcome and learning; it need not invent a performance hypothesis.

Append official measured-run records to the existing `results/ledger.jsonl`,
linking them from the log; diagnostic/test-only updates do not become official
full-scale records. Report actual correctness, cold/hot, load/storage and
applicable regression observations. Diagnose wiring/sizing failures before
declaring an algorithm falsified or discarding it. Successive changes establish
conditional gains, not absence of interactions.

The future reader task must follow official ClickBench scoring and hot-run
selection before the first official-score comparison: use the geometric mean
of `(10 ms + query time) / (10 ms + cohort-best time)` and disclose the selected
cohort/method. Keep this distinct from raw local acceptance metrics. Follow
official source/intermediate-cache rules with final-result caching disabled.
Cross-host scaling is a projection; no local result establishes public #1.

Before normal packet completion, preserve the curated log, ledger and compact
reproduction evidence at `research/bifrost-vortex-nextgen-olap/` and repair
links. Canonical L1 records remain with their existing `benchmark-records`
owner; large disposable captures remain outside Git under benchmark policy.
Agent execution stops at local phase-5 closeout. AWS E5 and submission remain
manual maintainer work.

**REQ-011 — Diagnostic work evidence identifies the execution that produced
the result.** In scoped tests and ClickBench CPU diagnostics, collect work
observations through the existing Oracle execution profile and executed-plan
metrics. Count work at its consumer and fold applicable remote observations
once after execution settles. Capacity associates the settled profile to the
exact query repetition by the propagated trace identity. Report evidence as
complete, partial, unavailable, or not applicable. In a complete observation,
a zero count means no work was observed for that counter. Missing work
evidence never becomes zero. Capture failure may limit the diagnosis but does
not alter query results or terminal behavior.

The observations establish prepared and fused work, candidate elimination or
decline, payload gathering, predicate reuse and mixed metadata/scan execution
at their applicable scope. Tests distinguish eligible, mixed and declined
paths. Compare work only across matched diagnostic runs, with unavailable
counts disclosed. Operator measurements and CPU samples aid diagnosis of
elapsed time and do not partition wall time.

Tests and the CPU diagnostic runner explicitly opt in participating processes.
An ordinary metrics recorder alone cannot enable these observations. Disabled
execution adds no diagnostic state allocation, per-unit update, lock, clock
or emission. Instrumentation changes neither execution eligibility nor public
or peer contracts, adds no query delivery wait, and leaves official ClickBench
result JSON intact. Scope Phase 5 format proof to Bifrost's physical storage
paths. See the [finalized design](design/query-work-diagnostics.md) for owner
boundaries and the specific work observations.

## Validation sequence and acceptance observations

Each experimental implementation milestone follows the maintainer's sequence:

| Step | Exercise and required observation |
|---|---|
| Gate 1 | Format, lints and affected tests pass. Exercise SQL parity, real reader/consumer wiring, tenant/resource isolation and applicable lifecycle/follower behavior at their owning tiers. |
| Gate 2A | One-file mini ClickBench executes all 43 queries with result verification; missing activation, wrong results or failure prevents advancement. |
| Gate 2B | Five-file mini ClickBench executes all 43 queries with verification, with CPU and per-repetition work evidence for the implemented path. Compare with a matched diagnostic control for work deltas. Keep unprofiled timings separate from the diagnostic capture. |
| Codex diagnostician | A read-only diagnostician examines the implementation against the task/plan and approved spec, together with Gate 1/2 results, work observations and CPU profile evidence. It determines whether the intended implementation actually ran correctly; explain absent activation, wrong ownership or remaining costs and remediate/recheck before Gate 3. |
| Gate 3 | Quiet-host dist 100M ClickBench, three repetitions per query and full result verification. Record the actual multi-axis outcome against the fixed control and milestone hypothesis with the new work capture off. |

The existing ClickBench task owns `bench:build` and dist binaries, including
mini runs. These gates change dataset scale, not the repository's build
contract; no ad hoc debug runner is required. Gate 3 is the full benchmark,
not the diagnostician. Its unprofiled record supplies performance evidence;
profiles diagnose execution and never qualify timings. A separate 100-file
diagnostic replay may answer a documented question that depends on scale.

The maintainer runs `$wyrd-task-review` with Codex at the end of each individual
phase plan. That review is separate from the pre-Gate-3 diagnostician. Neither
this specification nor implementation completion automatically launches a review.
Final local closeout also owes `verify:bifrost` and the complete current
L1 read/write sweeps on the exact final Vortex candidate. Record the actual
cases, validity and physical-format evidence from the storage owners showing
that the sweeps read and write Vortex. Use current L1 report
semantics and disclose its lack of a quantitative comparison reader; do not
invent an unapproved regression tolerance or call VALID a speedup.

The eventual plans carry one scenario/evidence list against these obligations:

| Requirements | Observation that proves the promised behavior |
|---|---|
| REQ-001, 007 | Real SDK → WyrdTestServer + repository Postgres → SDK returns correct schema/results and terminal across cold/warm, persisted-plus-live, old-edition and applicable authenticated follower execution; complete shipped language/HTTP/MCP coverage passes through Bifrost lanes. |
| REQ-002 | Real writer/file/cache/prepared-reader flow yields reference-equal values and validity for tiles, wrappers, patches and trailing rows; supported tile decoding allocates no heap per tile. |
| REQ-003 | Reference and fused execution agree on collisions, duplicate strings, nulls, ties, offsets, HAVING, rider multiplicity and Single/Partial→Final states; unsupported shapes remain correct through general execution. |
| REQ-004, 005 | Actual consumers retain backing charges through sharing/eviction; refusal remains correct, incomplete/cancelled population cannot create false warm answers, and tenant/semantic/visibility changes cannot reuse an invalid selection. |
| REQ-006 | Mixed metadata/scanned contributions reproduce the ordinary accumulator for overflow, empty/all-null and nullable ancestors. Metadata never bypasses the existing refusal of Iceberg delete files. Proven-domain AVG qualifies while unproven domains and excluded aggregates scan correctly. |
| REQ-008 | Current caller inventory closes, the legacy directory is absent, and preserved old-edition/fallback/query journeys still pass. |
| REQ-009 | The valid full-scale unprofiled candidate record satisfies all global targets, with the required functional and complete L1 evidence. |
| REQ-010 | Every phase/plan part has an updated log entry linking its hypothesis or purpose, planned test, actual outcomes, verdict, learning and next step; a reader can reproduce measured candidates, identify missing evidence and retained failures, render supported records and follow links after packet completion. |
| REQ-011 | A local and real remote query prove exact work counts and one matched settled record. Missing evidence remains explicit, and an ordinary recorder leaves collection disabled. Gate 2B keeps work/CPU evidence separate from qualifying timings. Applicable L1 evidence identifies actual Vortex publication and decoder consumption. |

Use existing mise owners: `fmt`, `lints`, `test:vala`, affected
`test:bifrost:integration:redux` and `test:bifrost:journey:{sdk,oracle}` lanes,
`verify:bifrost`, `benchmark:bifrost:clickbench` and
`benchmark:l1:{bifrost-reads,bifrost-writes}`. Exact new test names/selectors
belong to implementation; plans must preserve managed Postgres setup and
record focused commands for named existing tests. Use `capacity profile` for
CPU evidence. No gate or experiment is executed by this specification step.

## Approval and handoff

Revision 2 was approved by the maintainer. Revision 3 records the maintainer’s
decision to use Vortex as Bifrost’s only persisted data-file format and
qualify that format in the complete L1 sweeps. Revision 4 incorporates the
maintainer’s agreement to opt-in query work diagnostics and their proof
boundaries, the 128-bit fingerprint identity contract in REQ-003, the Stage 1
qualification matrix in TASK-003 and separate CPU and heap profiling in
TASK-004. The maintainer approved revision 4 on 2026-12-18. Existing gates,
numerical targets and experiment recording continue to apply. Phase 1–2 acceptance remains a prerequisite,
and AWS qualification remains manual.
