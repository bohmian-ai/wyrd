# Phase 3 proposal: prepared execution through the real Oracle path

Execution handoff: [TASK-003 — phase 3](../tasks/TASK-003-phase-3.md), proposed against approved spec revision 2.
The design-stage status below records its original context; this supplement is not a second task plan.

Status: design proposal. Depends on accepted phases 1–2 remediation, a finalized
design and approved spec revision. This is a phase design supplement; the
deliverables below are candidates for bounded tasks, not a ready execution
plan. Create the individual phase plan only after [spec](../spec.md) approval.
Its validation sequence is Gate 1 → Gate 2A (one file) → Gate 2B (five files
and profile) → Codex diagnostician → Gate 3 (dist 100M), followed by the
maintainer's end-of-plan `$wyrd-task-review` with Codex.

The caller should get the same analytical answer while Oracle avoids repeated
wrapper dispatch, allocation and string materialization. Retain the structural
plan's `oracle/fused/` destination and existing `fuse_vortex_plans` integration.
Do not build a second query scheduler or IO stack.

Fusion remains enabled as the intended execution approach despite JIT being
deferred. It composes prepared decoding/code reads, predicates and aggregate
updates with reusable bounded scratch; it does not require runtime machine-code
generation or a second implementation of every DataFusion SQL type. Generic
scan/encoding primitives belong in Vortex; typed query fusion and SQL aggregate
state consumption stay at the existing Bifrost–DataFusion boundary.

The old engine already fuses plans. The missing behavior is avoiding its
repeated preparation, intermediates and string work by using the remediated
layout/read path, not obtaining speed by renaming the same executor.

## Entry and actual inputs

Phases 1–2 must supply production-consumed charged unwrapped segments,
FlatDicts, real prepared granule/field statistics, new-edition geometry and
verified sort metadata. Their cache, memory, source coherence and old-edition
proof must close; an accepted code diff without required gates is insufficient.
In particular, the R2 live-source `SPEC_REVISION_REQUIRED` issue cannot be
treated as closed by this plan.

Freeze the remediated candidate and its actual resolved forks as the next
control. Do not reuse E2-Rev4 as if it isolates phase 3: its layout, dispatch
and cache ownership predate remediation. E2-Rev4 remains historical context.

Keep DataFusion parser/logical optimizer, distributed planner, source authority,
runtime and general execution. Reuse Vortex's existing V2 scan pipelines,
expression/mask stages, segment opening and FastLanes scratch machinery. They
already own selection propagation, decode sharing and caller-driven IO. Add
only the missing prepared/tile capability, not an equivalent parallel reader
or morsel framework. Reuse Wyrd's safe aggregate/radix,
distinct and Top-K machinery where its responsibility/invariants fit; relocate
or simplify it instead of rewriting correct code to meet a LOC estimate.

## Proposed connected deliverables

### 3.1 A prepared scalar query executes and repeats correctly

Maps to proposed REQ-001, 002, 004, 007, 008. Input: real phase-2 files opened
under a tenant-bound VortexSource and the query's resource/cancellation context.
Prepare typed encoding descriptors over retained cache owners once per segment;
consume 1,024-value tiles through the minimal fused scan/aggregate path. The
produced aggregate state/result is consumed by DataFusion's existing execution
and terminal path. Rebind and reset it through `oracle/mod.rs`,
`oracle/exec.rs` and follower fusion in the same deliverable.

The current unpacker handles Primitive/BitPacked/FoR and supported slices; it
does not by itself establish every wrapper, Constant, RLE, validity, or
BitPackedV2 promise in the old API sketch. Resolve encoding capability during
preparation, preserving a generic decoder for unsupported file encodings and
general DataFusion execution for unsupported operator semantics. Never replan
the entire query after rows escape.

Journey: an SDK caller queries a written new-edition file, repeats it warm,
then runs the supported analytical form through a follower. Values, schema,
terminal and resource settlement match reference execution; the prepared path
is actually used. Cases include partial final tiles, signed/unsigned widths,
patches, wrappers/slices, null ancestors, old edition and unsupported encodings.
At the cheaper Vortex owner prove tile values/validity and zero per-tile
allocation; at the cache owner reuse retained-byte/single-flight proofs.
Consumer tests prove the charged representation reaches execution rather than
re-proving LRU behavior. Cancellation and OOM cases observe live ownership,
not only a zero final counter.

Experiment: preparation/tile execution versus the remediated control with the
same stored objects and SQL. Prediction: repeated decode dispatch/allocation
cost falls; a tile allocation or generic-path-only profile falsifies delivery,
not the performance hypothesis. No numeric speedup is asserted in advance.

### 3.2 Dictionary-domain work produces exact SQL aggregates

Depends on 3.1's executing prepared source and lifecycle. Maps to REQ-003, 004,
007, 008. Inputs: actual FlatDict owner, slice-local codes, visibility/selection,
typed expressions. Outputs: exact grouped states and final row locators,
consumed by the same aggregation/finalization path.

Implement `code.front_light` as local-code counts plus compact touched-value
records, merging files by hash with byte equality. Use counts wide enough for
their scope: a bounded slice counter is not a global row-count type. Resolve
strings at final materialization. Implement countwalk by applying eligible
expressions to live selected codes with multiplicity, preserving DataFusion
coercion/error and floating-accumulation semantics. Weighted integer lengths
cannot silently replace AVG's actual state. Deferred MIN may postpone value
materialization only when it preserves every supported HAVING dependency and
error behavior.

Journey: a caller groups string data spanning files/dictionaries, with repeated
values under different codes, null/empty values, and source selections.
Returned counts, MIN and riders match reference execution, including a forced
hash collision and non-injective transforms that map different strings to one
group. Fields/expressions are renamed or changed in semantic tests to prove
general typed lowering rather than ClickBench matching. Unsupported expression
semantics retain the general plan.

Measure local-code aggregation and live-code transforms as separate successive
ablations. Q28's ≤25 ms/≥24× historical falsifier is a hypothesis, not permission
to change regex or AVG semantics. Compare to the remediated control and retain
the historical denominator explicitly when quoting the old speedup.

### 3.3 DISTINCT and rider aggregates preserve every input row

Depends on 3.1; uses 3.2 only for dictionary-valued keys. Maps to REQ-003, 004,
007, 008. Inputs: selected typed group/distinct keys and rider values from the
actual tiles. Reuse/extend the owning pair-dedup and aggregation machinery;
output partial/final states through the existing aggregate boundary.

Journey: a caller combines COUNT(DISTINCT) with SUM/COUNT/AVG across repeated
pairs, null distinct values, multiple distinct domains and files/partitions.
Each pair contributes once to its distinct domain while every selected row
contributes to riders. Preserve a group with only null distinct values and
valid rider rows. Unsupported multi-distinct combinations keep DataFusion.
Exercise Single and follower Partial→Final, plus resource refusal/cleanup at
the state owner. Do not use a passing COUNT(DISTINCT) assertion alone to prove
rider multiplicity.

Experiment: pair reduction versus ordinary aggregation with the same prepared
reader. Observe rows/pairs admitted and affected aggregate CPU using existing
metrics/profiles. Q09 is a useful workload probe; its correctness has priority
over the provisional time allocation.

### 3.4 Candidate admission reduces work only with an exact proof

Depends on 3.1's ordinary exact aggregate; shared key states from prior outcomes
are reused where needed. Maps to REQ-003, 004, 007, 008. Inputs: actual filtered
scalar keys, the complete typed aggregate/HAVING/order/limit, and the pinned
files. Output: a conservative candidate superset consumed by the second pass,
or ordinary aggregation chosen before unsafe elimination.

Adopt the reference columnar engine's restricted scalar two-pass rule and its proof conditions,
documented in [the competitor research](competitor-grounded-conflicts.md#3-two-pass-candidate-admission-abbreviated-rule-versus-actual-proof).
Do not invent a universal admission algorithm. Specify the adapted candidate
proof before enabling it.
Use globally combined selected-key counts, not a per-worker/part estimate.
For count-descending queries, repeated scalar keys bound possible composite
counts; singleton groups still require enough eligible candidates and every
specified secondary-order winner. A repeated scalar can split into many
composites. HAVING and non-count riders are not interchangeable with count.
Keep the conservative ordinary path when those facts cannot establish the
required superset. Profitability estimates decide cost, never correctness.

Journey: a caller asks for composite grouped Top-K; dominant keys, all-singleton
data, adversarial splitting, boundary ties, secondary ordering, NULLs, HAVING,
filters and cross-file distribution preserve all possible winners. The
unprofitable case uses ordinary aggregation without a second materialized
engine. Two-pass cancellation/pressure cannot leak retained first-pass state.

Experiment: exact admission alone, compared with the preceding ordinary
aggregate candidate on the same files. Report the admitted fraction and saved
composite work if existing diagnostics expose them; add only a needed bounded
reading through the existing benchmark recorder/reader. Keep radix tuning a
separate experiment if profiles establish a remaining cost.

### 3.5 Sorted selection and late materialization return the right rows

Depends on 3.1; grouped LIMIT also consumes completed aggregation semantics.
Maps to REQ-003, 004, 007, 008. Inputs: actual pinned sort order, per-file/granule
evidence, selected row positions and complete SQL ordering. Outputs: winning
row locators followed by payload gathers, or complete selected group states.

Use proven sort-prefix ranges for disjoint-file pruning and boundary search.
Local adjacent-run folding may reduce updates even without global sorting;
it cannot close a group globally. ZoneWalk terminates only when conservative
bounds exclude every better remaining row, including secondary-key ties.
Dictionary Top-K selects occurrences, not unique codes. For unordered grouped
LIMIT, pilot groups are candidates whose full aggregates still need all
contributing rows; do not return partial first-granule counts.

Journey: a caller requests ordered rows or limited grouped results from
multiple slices/files. Cases include repeated smallest dictionary values,
filtered-out codes, null ordering, a better row in the last granule, equal
leading sort keys with different secondary keys, OFFSET and LIMIT 0. Stale or
inexact sort evidence retains ordinary execution. Payload fetch stays bound
to the same cut/selection and cancellation/resource owners.

Measure sorted pruning/ZoneWalk and late materialization separately. Their
legality is proved at the owner; their usefulness is measured through the SDK.

## Verification and phase exit

New test names remain implementation-owned. Establish behavioral RED before
changing existing behavior; for wholly new capabilities report the repository's
NOT_APPLICABLE TDD case honestly. Unit tests belong inline at the semantic
owner; real Vortex writer/file/reader seams use real-file integration; delivered
behavior uses SDK → WyrdTestServer + repository Postgres → SDK, including
applicable follower cases. Language/HTTP/MCP regression coverage comes through
their existing Bifrost lanes, without duplicating every kernel case per SDK.

Discover runners with `mise tasks ls --hidden`. Focused Rust tests use
`mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E
'test(=<actual fully qualified name>)'`; this is a command template, not a
claimed existing test. Postgres work retains its owning managed setup through
`test:bifrost:integration:redux`, `test:bifrost:journey:sdk` and
`test:bifrost:journey:oracle`. Run format/lints and applicable dependency/tenant
checks. Fork verification follows its owner and the approved execution scope.

Before full measurement, run the approved small unprofiled all-43 verification
and all-43 CPU diagnostic through the existing ClickBench task, inspect with
`capacity profile`, and provide the implementation/task/profile evidence to
the Codex diagnostician before Gate 3, as the draft spec defines. End-of-plan
task review is separate and maintainer-run. Record unsupported
paths and their general fallback explicitly; do not count fallback-only
correctness as proof the optimization executed.

Phase 3 exits with all 43 queries correct and the prepared/fused paths proven
through real consumers, the phase's resource/lifecycle/distributed cases
passing, replaced responsibilities retired, and separate experiment verdicts.
Run the agreed phase measurements on a quiet host after authorization. The
Q19 selection-cache falsifier belongs to phase 4; do not force it here. The
accepted design uses explicit per-query time allocations as hypotheses rather
than contradictory rounded speedup gates; global acceptance remains binding.
No final sum/geomean target is claimed from summed per-query predictions.
