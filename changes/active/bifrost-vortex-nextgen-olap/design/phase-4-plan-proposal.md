# Phase 4 proposal: reusable selections and proven metadata contributions

Execution handoff: [TASK-004 — phase 4](../tasks/TASK-004-phase-4.md), proposed against approved spec revision 2.
The design-stage status below records its original context; this supplement is not a second task plan.

Status: design proposal, dependent on phase 3's accepted execution path and
the eventual approved spec revision. All requirement IDs below refer to
[the draft versioned spec](../spec.md). This remains a design supplement;
create its execution plan only after spec approval. Use the spec's Gate 1 →
Gate 2A (one file) → Gate 2B (five files and profile) → Codex diagnostician →
Gate 3 (dist 100M) sequence, with separate maintainer-run `$wyrd-task-review`
with Codex at the end of the individual plan.

The caller repeats a predicate or asks for an aggregate. Oracle reuses work
only when its cached evidence proves the same rows and values; cold misses,
unknown metadata and refused cache admission still execute correctly.

## Existing owners and inputs

Extend the existing `ImmutableFileCache` and its dictionary/condition entry
families. Phase 3 supplies an executing tile scan, typed aggregate state,
source rebinding and cancellation. Phase 2 supplies actual exactness/overflow,
field/granule identity and persisted sums. `vortex/evidence.rs` adapts file
evidence; the typed planner owns semantic eligibility. Do not add another
cache manager, predicate engine or SQL answer service.

This phase does not rewrite persisted Vortex layouts. The phase-2 dictionaries,
compression, segment/granule geometry and statistics must already be accepted
inputs. Phase 4 adds reuse and evidence consumption on phase 3's existing
pipeline: dictionary-evaluation reuse, condition-mask reuse, then eligible
metadata contributions. Keep representation-level kernels in Vortex and SQL
eligibility, tenant-scoped cache ownership and aggregate semantics in their
current Bifrost/DataFusion owners. No new format edition, parallel source reader,
generic expression framework or scheduler is justified by this phase.

If a required persisted witness is missing or inexact, use the correct scan
path and route that predecessor gap back to its existing writer/evidence
owner. Do not repair it with a new layout abstraction, invented metadata or a
query-specific branch. Reuse the leader algorithms with their proof conditions;
an alternative needs a measured benefit under the same semantics/resources.

## Proposed connected deliverables

### 4.1 A repeated dictionary predicate consumes a shared exact evaluation

Maps to REQ-004, 005, 007, 008. Input: bound typed expression, actual dictionary
slice, tenant/object and adapted field semantics. Canonicalize using existing
expression machinery, retaining semantic equality so a hash collision cannot
reuse another expression. Literal parameters, expression options and relevant
schema/coercion context must distinguish meanings, not just SQL text.

Evaluate eligible dictionary expressions once; return an admitted charged
bitset/transform mapping to phase 3's actual predicate consumer. Infallible
does not mean “we did not see an error on ClickBench”; unsupported/fallible
evaluation retains the normal row semantics, including filtering order.

Journey: a caller repeats a predicate over multiple dictionary slices, another
caller changes a literal/field interpretation, and another tenant uses identical
bytes. Each gets its own correct answer; only equivalent scoped evaluations
share work. Cases include nulls, empty strings, dictionary values absent from
selected rows, expression errors, cache refusal, concurrent misses, leader
failure and cancelled waiters. The shared cache owner tests admission and
coalescing once; the scan proves it consumes the entry and keeps its charge.

Experiment: dictionary-expression reuse alone over the phase-3 control. Use
separate candidate trees rather than a new user-visible optimization switch.
Distinguish cold construction from warm reuse and record full-SDK effect.

### 4.2 A repeated row predicate reuses exact coverage before decoding

Depends on phase 3 selection execution; 4.1 supplies dictionary reuse where
applicable. Maps to REQ-004, 005, 007, 008. Input: pinned immutable rows,
visibility/delete state and canonical predicate semantics. Output: proven
None/All/Mixed selections consumed by scan, payload gathering and count folding.

Bind coverage to exact row positions, object identity and relevant schema/
visibility. Do not invent a new distributed visibility service: use the
existing pinned-cut/deletion owner, or leave entry eligibility unknown.
Record unexamined granules separately from None. Publish a complete selection
only after its required coverage finishes. An interrupted LIMIT scan does not
populate a whole-file result. A negative Bloom result can prove None only
when it implies the complete predicate is false, including OR/NOT/null cases.

Journey: a caller repeats a filter, then queries after source/visibility/schema
changes; a concurrent query is cancelled during population. Warm results
match a fresh scan, incomplete work cannot become a false empty/count answer,
and another tenant cannot hit the entry. Bloom misses populate reusable
negative evidence where sound. Exercise a generic non-ClickBench predicate,
partial coverage, cache pressure and a changed bound literal.

Use reusable masks as the authoritative intermediate; derive any cached count
from their proven coverage. Adopt the reference columnar engine's full-cache model: unknown granules
remain unknown and a part total exists only after complete coverage. Keep
physical predicate masks separate from visibility where the existing source
owner supports it; apply deletes/visibility before using a total. The direct
source evidence and distinction from ClickHouse's negative-only granule cache
are in [the competitor research](competitor-grounded-conflicts.md#2-condition-caching-conservative-granules-versus-exact-row-reuse).
Existing official intermediate-cache rules still govern submission claims;
source precedent alone is not an official acceptance verdict.

Experiment: condition reuse separately from 4.1. Pre-register the Q19 ≤0.5 ms
full-SDK falsifier and the exact warmup/visibility conditions. Observe path
activation even when a submillisecond path receives few profiler samples;
existing counters/plan diagnostics may prove wiring more reliably than a
requirement that its symbol appear among the top CPU frames.

### 4.3 Metadata and scanned contributions share one exact accumulator

Depends on phase 3 aggregate state and prepared evidence; uses 4.2's proven
selection when available but must work on cold/no-cache execution. Maps to
REQ-003, 004, 006, 007, 008. Input: typed aggregate plus exact per-file/granule
statistics and actual visibility. Output: the same Single or Partial state
consumed by existing DataFusion finalization.

Use this execution order before data decoding: consult prepared file evidence
for sound pruning and complete eligible aggregates; use exact visible counts
for unfiltered COUNT; consult complete condition coverage before Bloom/data
work; then evaluate surviving granules, folding proven metadata contributions
and scanning the rest. Prepare metadata on a miss through the existing IO path.
“Zero opens” applies to avoided data segments when evidence is resident; it
does not waive required object-existence/source-authority checks.

Keep eligibility per aggregate/contribution. A mixed query such as integer SUM
plus scan-only AVG can reuse SUM evidence while scanning AVG inputs, without
pretending the whole query was metadata-only. Unknown, overflowed or invalid
statistics scan correctly. Preserve wrapping on the combined integer result
and the exact state layout; a sum fitting each granule can still overflow
when combined. COUNT(column) includes ancestor validity and null semantics.
Do not make integer-wide sums stand in for floating AVG without proof. Adopt
typed sum/count contributions where a whole-aggregate bound proves identical
Float64 conversion/accumulation/finalization; otherwise retain the scan. The
proposed sufficient bound and competitor evidence are in
[the AVG recommendation](competitor-grounded-conflicts.md#1-avg-metadata-arithmetic-versus-datafusion-semantics).
Float/decimal SUM and COUNT(DISTINCT) remain scan based under the proposal.

Journey: a caller aggregates data split across an exact granule and a partial,
deleted or inexact granule. The combined answer equals scanning, through both
Single and real Partial→Final execution. Distinct cases protect positive/
negative/unsigned wrap across contributions, empty/all-null input, nullable
struct ancestors, old-edition absent stats, field-ID changes, exact bounded
integral AVG, unproven-domain AVG fallback and scan-only floating AVG/SUM
including NaN/Inf. At the shared state owner test arithmetic;
at the real-file seam prove persisted evidence reaches the accumulator; at
the SDK boundary prove delivered results and terminal behavior.

Experiment: metadata contributions alone versus the cache-complete predecessor.
Record columns/bytes avoided and full-SDK timing using existing readers.
Treat Q02/Q03's AVG-containing timing allocations as hypotheses under the
accepted design, keeping global acceptance binding; do not implement different
arithmetic merely to achieve those allocations. Test Q29
with the resolved DataFusion rewrite and overflow semantics; naming
`FoldSumConstant` is not proof it ran or was legal for every input type.

## Exit and handoff

Use the same exact-test/TDD/managed-Postgres discipline as
[phase 3](phase-3-plan-proposal.md#verification-and-phase-exit). Primary lanes:
focused owner tests, `test:bifrost:integration:redux`,
`test:bifrost:journey:sdk`, `test:bifrost:journey:oracle`, format/lints and
affected boundary checks. The final language/MCP regression coverage remains
in `verify:bifrost`. New test names are left to implementation.

Require complete all-43 parity and path-activation evidence on small runs,
owner resource/cancellation/cache tests, real metadata/scan composition proof,
and the spec's implementation/profile diagnostician before the Gate-3 full
measurement. Preserve separate verdicts for dictionary reuse, selections and
metadata arithmetic. Run the intermediate global stop/go gate here, before
spending phase 5 on final retirement/qualification. If it misses, diagnose
wiring versus a falsified prediction and return the concrete result to the
maintainer. Never compensate by weakening semantics or dropping a slow query.
