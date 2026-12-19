---
id: TASK-004
kind: implementation
status: approved
spec: SPEC-bifrost-vortex-nextgen-olap
spec_revision: 4
requirements: [REQ-001, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011]
depends_on: [TASK-003]
parent_task:
remediates: []
---

# Phase 4 — Reuse predicates and exact metadata through fused execution

This is the single implementation task/plan for phase 4. Contract:
[revision 4, approved](../spec.md). Approach:
[phase-4 design](../design/phase-4-plan-proposal.md) §§4.1–4.3 and the
[accepted competitor choices](../design/competitor-grounded-conflicts.md).

## Entry, outcome and ownership

TASK-003 supplies accepted prepared execution, typed aggregate states,
selection/payload consumers, source rebinding and lifecycle/follower behavior.
Enter after its end-of-phase review/remediation is accepted. Accepted phases
1–2 supply the real dictionaries, layout, exact statistics and overflow
witnesses. This phase consumes that persisted layout; it does not rewrite it.

A caller repeating a predicate or asking for an aggregate will reuse completed,
equivalent work or exact metadata through the same fused path. Extend
`storage/file_cache.rs::ImmutableFileCache` with dictionary-expression and
row-predicate entry families sharing its single unified CLOCK memory budget
(do not re-introduce static `%` per-namespace walls);
`vortex/evidence.rs` adapts file evidence, the typed planner owns eligibility,
and existing query/source owners apply visibility and finalize states. Current
entry families alone do not prove the new consumers execute. Reuse these
owners rather than introduce another cache manager, expression engine,
metadata SQL service, source reader or scheduler. Missing persisted evidence
returns to the writer/evidence owner, with correct scan fallback meanwhile.

Retire any superseded responsibility/callers with its replacement. Resource,
source authority, permission/non-blocking audit and general DataFusion behavior
remain governed by the spec and owning architecture. No final SELECT cache,
new storage edition, engine toggle or coordination wait.

## Ordered journeys and live evidence

Execute in this order. Add actual assertions, focused commands, observed
RED/GREEN and limitations inline. Use TASK-003's
[shared execution protocol](TASK-003-phase-3.md#shared-execution-protocol)
for test ownership/runners and experiment upkeep.

### 1. A caller repeats a safe dictionary expression

REQ-001, REQ-004, REQ-005, REQ-007, REQ-008. A tenant caller queries real
phase-2 dictionary slices through TASK-003, repeats the bound predicate or
transform, then changes a literal/field interpretation. Extend the existing
cache so equivalent safe evaluations produce charged bitsets/transform maps
that the actual predicate/aggregate consumer uses. Identity includes tenant,
immutable object, adapted field/schema, dictionary slice, bound expression and
relevant options, with semantic equality beyond a hash. No stale schema or
another tenant's identical bytes may hit the entry.

Cases: null/empty values, values absent from selected rows, fallible/volatile
expressions excluded when sharing would change evaluation/errors, cache
refusal, concurrent misses, leader construction failure and cancelled waiters.
Refused cache admission continues correct uncached execution within admitted
query resources; one cancelled waiter cannot cancel other queries. Charge
retained backing until the last borrower releases it, including after eviction.

At the shared cache owner test new identity/admission/coalescing/lifetime
behavior once, reusing valid existing proofs. A real dictionary/reader seam
proves the cached representation reaches the fused consumer. Tier-1 Oracle
SDK → WyrdTestServer + Postgres → SDK proves cold/warm answers and changed
literal/schema/tenant isolation, with actual reuse evidence. Expected RED is
missing shared evaluation consumption or an actual demonstrated identity/error
bug; correct old answers alone do not prove reuse. Apply the shared RED rule to the reuse assertion.

**Required acceptance 4.1**

Use separately written tenant-bound Vortex inputs with equal dictionary
values and identical SQL. Assert no cross-tenant reuse, then warm reuse
within each tenant. At the dictionary-expression cache owner, hold the
object identity, field, schema, slice and expression key components fixed,
and vary only the tenant. Prime tenant A's entry. Tenant B must miss that
entry and consume its own build. A repeat by B must hit B's own entry.
Distinct sealed objects in the SDK case also vary object identity, so keep
this owner case to detect a missing tenant key component. For a same-tenant
literal change, use dictionary values
`red` and `blue` at row IDs 11 and 31. Bind equality first to `red`, then to
`blue`. Require row ID 11 followed by 31, a miss for the new binding, and a
hit on its repeat. For overlapping same-key requests, pause actual admitted
construction at a barrier. Once a second request is attached, cancel the
initiating request. Assert exactly one build and a correct result for the
surviving query. If initiating and joining requests have different lifecycle
paths, also cancel the joining request in a separate attempt. A failed builder
publishes no reusable entry. At the cache owner, keep a borrower across eviction and verify exact
backing charge before and after its final release. Execute the same query
with cache admission refused and require correct uncached output.

REQ-011. Record actual dictionary-expression hits, builds and refusals in
the corresponding fixtures. Warm reuse consumes the intended entry without
a new build. Use owner charge and lifetime evidence across eviction rather
than comparing pointer addresses alone.

### 2. A caller repeats a row predicate after partial and complete population

REQ-001, REQ-004, REQ-005, REQ-007, REQ-008. From the same pinned immutable
rows, typed predicate and existing visibility/delete owner, the query populates
Unknown/None/All/Mixed coverage and consumes reusable row-position masks before
decoding/payload gathering. Journey 1 supplies dictionary reuse when applicable.
Publish only completed coverage; derive part totals only when every required
granule is known. An interrupted LIMIT or cancellation cannot publish unknown
rows as a negative. A Bloom negative can imply None only if it proves the
whole predicate false, including OR/NOT/NULL semantics.

The SDK caller repeats a filter, interrupts a population, then reissues it
and queries after visibility/schema/source or bound-literal changes. Returned
rows/counts equal a fresh scan. Where the existing source owner supports it,
keep immutable physical predicate masks separate from visibility; apply current
supported query visibility before rows or counts. Leave eligibility unknown
where visibility cannot be proven. Published snapshots with Iceberg delete
files retain Oracle’s existing refusal in both cold and warm SDK queries.
Assert that populated masks or metadata cannot bypass source refusal. Cache pressure still permits
correct uncached execution. Include a generic predicate, not only ClickBench.

Focused coverage-owner tests prove partial coverage/count/Bloom logic and
cache-owner lifecycle once. Real-file seams and tier-1 cold/warm/interrupted
SDK journeys prove scans/counts/gathers consume exact masks under their pinned
source authority; applicable follower execution preserves the same behavior.
Expected RED is missing reuse or a demonstrated incomplete/visibility-wrong
answer. Require consumption evidence even if ordinary scanning already passes.

**Required acceptance 4.2**

Use a real Vortex file with an early mixed granule containing matching ID 11,
a no-match granule, and a last mixed granule containing matching ID 31. Give
all padding rows distinct IDs that do not match the predicate. Assert the
actual granule placement. Exercise fully covered All at the coverage owner
with an independent exact count assertion for an all-match granule.
Pause the real SDK query after recorded coverage and before the last granule
is visited. Assert that boundary first. Cancel through the normal query owner
and require the existing terminal, no complete part total, and Unknown for
the unexamined granule. Resume with a new query and require matching IDs 11
and 31 and count 2. Repeat warm and require the completed mask to be consumed
without predicate re-evaluation for covered granules. Include an OR whose
Bloom-negative arm cannot hide a match on the other arm. For the delete case,
first prove reuse on a readable cut, then advance to a delete-bearing cut.
On the same process, repeat identical SQL and assert the newly pinned cut
is refused before prior masks or metadata can contribute and before any
rows are returned. Separately assert the same refusal from a cold process
on the delete-bearing cut.

REQ-011. Observe predicate granules evaluated, reused, or answered by
complete None/All coverage. Check the interrupted path cannot count the
unvisited granule as known. The warm fixture must show actual reuse without
re-evaluating the covered granules.

### 3. A caller combines metadata and scanned contributions exactly

REQ-001, REQ-003, REQ-004, REQ-006, REQ-007, REQ-008. An SDK caller aggregates
real persisted files spanning exact complete granules and partial/inexact
contributions. Phase-2 evidence and journey 2's masks, when available,
feed TASK-003's existing typed accumulator; cold/no-cache execution must also
work. Consult exact eligible evidence before decoding, fold eligible
contributions and scan the rest into the same Single or Partial→Final state.
No answer bypasses source authority, permission, field-ID adaptation or
required stale-object detection. Resident evidence may avoid data opens;
metadata misses still use existing IO rather than pretending no IO is needed.

Integer SUM consumes actual persisted wide-sum/overflow witnesses and preserves
DataFusion wrapping across metadata and scanned contributions, not merely
within each granule. COUNT(column) includes ancestor validity. AVG sum/count
substitution requires a whole-aggregate Float64 equivalence proof; use the
accepted sufficient bound from the design (absolute contribution bounds total
≤2^53, exact count and matching finalization) only where established over all
partitions. Unproven domains, including large UserID/Q03 inputs, scan. Do not
substitute wide integer arithmetic for Float64 AVG. Float/decimal SUM and
COUNT(DISTINCT) scan. Mixed queries may fold eligible SUM while scanning AVG.

Cases: signed/unsigned and cross-contribution wrap, empty/all-null input,
nullable ancestors, field-ID evolution, old-edition absent metadata, exact
bounded integral AVG, unproven AVG and scan-only floating NaN/Inf inputs.
At the evidence owner, reject metadata folding when delete evidence cannot
be accounted for. Arithmetic/state-owner tests protect distinct type rules; a real
writer/file/evidence seam proves persisted witnesses reach the accumulator;
tier-1 local and remote Oracle SDK journeys prove mixed contributions/results
and terminal behavior. Use TASK-003’s authenticated post-bind worker path
and assert actual metadata consumption plus Partial→Final parity. Expected gap is missing legal metadata consumption or an
actual arithmetic defect. Do not manufacture RED for already-correct scans,
nor count scan-only success as metadata activation.

**Required acceptance 4.3**

For a pinned i64 SUM/COUNT query, include a selected exact
contribution containing `i64::MAX` and a partially selected contribution
with selected `1` and at least one excluded nonzero value. Use NULL as the
aggregate input for any extra selected rows needed by the physical fixture. Assert
`COUNT(n) = 2` and `SUM(n) = i64::MIN` with the pinned output types. On the
same execution, at the evidence-to-accumulator seam, trace the exact
granule's `i64::MAX` metadata contribution and the partial granule's selected
`1` scan contribution into the same SUM state. Assert that SUM does not decode
the exact granule's input to supply that same contribution and that each
contribution is consumed once. A fold counter followed by discarding its
state and scanning both granules must fail. Reads required by other
aggregates or source authority can still occur. In the remote case prove
these mixed states reach real Partial→Final consumption. For AVG, use a fully covered positive input of 2 and 6 with
expected 4.0 and metadata activation. For the decline case put `2^52` and
`2^52 + 1` on separate workers. Assert
that the individual bounds qualify, the combined absolute bound exceeds
`2^53`, and the query uses ordinary AVG with pinned DataFusion parity.
Separate metadata-only and scan-only queries cannot prove the mixed case.

REQ-011. Record metadata folds and scans for the asserted aggregate on
the same execution, and observe the AVG proof decline on its negative case.
Keep aggregate scope explicit because a granule can be folded for one
aggregate and scanned for another. Use the shared five-file diagnostic
capture to compare the affected work with the matched control.

## Experiments, intermediate gate and phase exit

Keep dictionary-expression reuse, completed condition reuse and metadata
contributions as separate successive experimental parts. Before each part,
update [experiment-log.md](../experiment-log.md) with hypothesis/falsifier,
fixed inputs/method and exact candidate/control identities; after each test,
mini benchmark, profile, diagnosis, full run or remediation record results,
failures, learning and next step. Preserve failed attempts and mark missing
proof honestly. Reconcile parts in the closing phase entry. Follow TASK-003's
shared Gate 1 → Gate 2A → Gate 2B + separate CPU profile → read-only Codex
diagnostician → Gate 3 for each experimental implementation milestone, with
this explicit build rule for Gate 2A/2B:
- **Gate 2A & Gate 2B always use `--debug`** (`bench:build:debug`, e.g.
  `mise run benchmark:bifrost:clickbench -- --debug --files 1 --runs 3 --verify`,
  `--debug --files 5 --runs 3 --verify`, and `--debug --files 5 --runs 3 --verify --profile cpu`)
  to catch correctness, activation, and work-count issues quickly without paying
  for a full LTO `bench:build` before Gate 3.
- **Gate 3 (100-file qualifying run & `32/64` phase-exit check)** always uses
  the official `dist` build (`bench:build`, no `--debug`).

Q19's ≤0.5-ms full-SDK prediction is a registered hypothesis under disclosed
warm/visibility conditions; sparse CPU samples do not substitute for or negate
activation evidence. Q02/Q03 timing allocations remain hypotheses, including
AVG eligibility limits. Use real observed costs, not different arithmetic to
meet a predicted time. Global REQ-009 acceptance remains binding.

After the final part, the integrated fresh-load Gate-3 candidate must pass
REQ-009's intermediate stop/go: hot sum ≤2.00 s, raw hot geomean ≤14.0 ms,
total metadata-inclusive storage root ≤7.0 GiB, dead data-object bytes 0 B and
fresh durable sorted publication ≤75 s. Use the specified 9950X/16 effective
CPUs/32 GiB, tuned=no, 100 files/99,997,497 rows, all43 verified in every
repetition. Reused-state query runs do not establish load time. A miss pauses
advancement for diagnosis and a maintainer decision; do not weaken targets.

Exit with all journeys proved, reuse/metadata activation and resource/lifecycle
coverage recorded, intermediate qualification established and replaced owners
retired. Hand the immutable candidate and evidence to the maintainer for
`$wyrd-task-review` with Codex at this individual plan's end, separately from
the pre-Gate-3 diagnostician. Phase 5 requires accepted review/remediation.

---

## Mandatory 4-Pillar Like-for-Like Mechanics Contract & Anti-Shortcut Invariants

Phase 4 extends the accepted Phase 3 fused execution engine with dictionary-expression caching (Journey 4.1), row-predicate condition caching (Journey 4.2), and exact metadata + mixed metadata/scan aggregate contributions (Journey 4.3). Every journey and operator MUST satisfy all four pillars below. SQL output parity alone is never sufficient.

### 0. Entry Prerequisite & Unified Ownership

- **Entry prerequisites:** Entry requires accepted Phase 1–2 prerequisites, the maintainer-accepted TASK-003 end-of-phase review/remediation including its Stage 1 qualification, the accepted Phase 3 execution-parity remediation candidate (all 5 tracks), its resolved fork identities, and its recorded Gate 3 evidence. Phase 4 MUST preserve bounded spawned parallel CPU workers (`MorselScheduler` + `tokio::task::JoinSet` / `SpawnedTask`, zero sequential `for file in files` loops and zero unspawned CPU-bound `.buffer_unordered()`), prepared primitive/dictionary tiles with zero per-tile heap allocation, compact grouping/distinct/rider tables, profitability gates, and exact cancellation/ownership settlement.
- **Single cache & budget owner:** All dictionary-expression and row-predicate entries live in `storage/file_cache.rs::ImmutableFileCache` sharing its single unified CLOCK memory budget. Do not introduce a second cache manager, an independent completeness/count cache, static `%` per-namespace budget walls, or duplicated per-worker evaluation tables.
- **No query-number dispatch:** ClickBench `Q00–Q42` identify evidence fixtures; production eligibility MUST come strictly from typed plans, expression properties, and persisted source evidence.

---

### Pillar 1: Like-for-Like Mechanics (Valid vs Violation)

#### Journey 4.1 — Dictionary-Expression Cache & Code-Domain Dispatch
- **Explicit shape-based dispatch (no blanket per-entry fallback):**
  - Sorted-code equality / `IN` / prefix / range: use code-domain binary search / interval lookup whenever dictionary ordering holds.
  - Substring `LIKE` / `ILIKE` / `contains`: classify pattern shape once per query (`Any`, `Exact`, `Prefix`, `Suffix`, `Contains`, `Segments`, `General`). For `Contains` over a contiguous dictionary payload, scan the contiguous payload once and map matched byte offsets back to dictionary code ordinals rather than invoking per-entry string matching. Preserve entry-boundary safety, empty strings, NULLs, backslash escapes, negation, and UTF-8 / ASCII case-folding semantics.
  - Byte/character length (`OCTET_LENGTH` / `CHAR_LENGTH`): derive from dictionary offset/index metadata rather than materializing strings.
  - Generic per-entry evaluation: permitted *only* for safe infallible shapes without a specialized kernel.
  - Transform maps (`DictEvalEntry::Transform`): evaluate once per dictionary/live code, preserving non-injective multiplicity merging; exclude `ExprFallibility::Fallible` and volatile expressions from caching.
  - Once a dictionary bitset or transform map is consumed, perform **zero** per-row re-evaluation of that expression.
- **Full semantic key equality:** Migrate `DictFilterKey` (`storage/file_cache.rs:549`) from hash-only identity to full semantic equality over `(tenant_id, object, adapted_field_schema, dict_slice_id, canonical_expr, bound_types_and_literals, coercions, eval_options)`. Hashes accelerate lookup only and never replace equality.

| Journey 4.1 Check | Valid | Violation (Automatic Reject) |
|---|---|---|
| Key identity | Full semantic equality over tenant, object, adapted field/schema, slice, canonical expr, bound literals/types, coercions, options | Hash-only `expr_hash` equality, SQL-text keys, or missing tenant/schema/slice components |
| Dictionary predicate build | Shape-dispatched (sorted code range, single-pass contiguous payload scan, offset-based length, generic only when unspecialized) | Blanket per-entry string decode + generic DataFusion eval for all shapes, or per-row re-evaluation after cache hit |
| Fallible / volatile exprs | Excluded from cache (`ExprFallibility::Fallible`); errors depend only on selected rows | Caching fallible casts/divisions or surfacing errors from unselected dictionary entries |

#### Journey 4.2 — Row-Predicate Condition Cache, Completeness & Short-Circuit Cascade
- **Single completeness authority:** Migrate `GranuleMatch` (`storage/file_cache.rs:609`) to include `Unknown` distinct from `None` (`Unknown | None | All(u32) | Mixed { bitmap, sparse, count }`), bind file/granule geometry and final-granule row count, and replace unconditional `ConditionEntry::part_total() -> u64` (`storage/file_cache.rs:660`) with `part_total() -> Option<u64>` returning `Some(total)` *only* when every granule is known (`known_granules == total_granules`). Mask off padding bits past `granule_rows` before `None`/`All`/popcount classification; partial windows (interrupted `LIMIT` or cancellation) must never mark an incomplete granule as known.
- **Full semantic key equality:** Migrate `ConditionKey` (`storage/file_cache.rs:596`) from hash-only identity to full semantic equality over `(tenant_id, object, adapted_schema, canonical_predicate, bound_types_and_literals, coercions, eval_options)`.
- **Normative 6-step short-circuit cascade:**
  1. Authorize caller, pin/rebind cut, and check source/delete visibility (delete-bearing Iceberg cuts are refused *before* any cached mask or metadata can contribute).
  2. Consult prepared file/granule statistics for legal pruning/metadata.
  3. Answer eligible unfiltered counts (`Q00`, `Q02` count component).
  4. Consume complete condition-cache entries *before* Bloom or predicate decoding (skip complete `None` files without Bloom/data reads; answer complete filtered `COUNT(*)` via `part_total()` without decoding predicate lanes).
  5. Evaluate only unresolved (`Unknown`) granules, using Journey 4.1 dictionary reuse where applicable.
  6. Fold eligible metadata aggregate contributions and scan only remaining required inputs.
- **Physical-mask vs visibility boundary:** Keep immutable physical predicate masks separate from visibility where supported by the source owner; use a physical `part_total()` directly *only* when the pinned source proves zero deletes/unfiltered visibility, otherwise intersect with current visibility before counting or emitting rows; refuse unsupported delete-bearing cuts cleanly in both cold and warm processes.
- **Conservative Bloom negatives:** Publish `GranuleMatch::None` from Bloom evidence *only* when it disproves the entire predicate (respecting `OR`, `NOT`, `NULL` semantics). Conservative negative-only evidence may never prove `All` or `part_total()`.
- **Consumer-wide integration:** The same bound predicate and cached selection MUST reach scalar, grouped, distinct/rider, Top-K/gather, cached plan rebinding, and authenticated remote followers, while preserving any residual predicates outside the cached conjunct.

| Journey 4.2 Check | Valid | Violation (Automatic Reject) |
|---|---|---|
| Completeness state | `GranuleMatch::Unknown` distinct from `None`; `part_total() -> Option<u64>` returns `Some` only when all granules known | Unconditional `part_total() -> u64`, treating unvisited granules as `None`, or wrapping legacy API with a second authority |
| Cascade order | Complete condition cache short-circuits *before* Bloom/predicate decode; delete/visibility refusal precedes cache lookup | Evaluating predicate or reading Bloom/data lanes before consulting a warm complete mask, or serving warm cache on a delete-bearing cut |
| Bloom / compound preds | Bloom implies `None` only when whole predicate is disproved; residual predicates outside cached conjunct still execute | Hiding an `OR` arm match via Bloom negative, or marking a compound predicate covered from one cached conjunct |

#### Journey 4.3 — Exact Metadata & Mixed Metadata+Scan Aggregate Contributions
- **Per-aggregate, per-contribution eligibility matrix:**
  - `COUNT(*)`: exact persisted row count under proven unfiltered/visible scope; filtered `COUNT(*)` via complete `part_total()`.
  - `COUNT(col)`: exact persisted non-null count including ancestor validity and field-ID adaptation; missing adapted fields count as all-null.
  - Integer `SUM`: requires persisted exact wide-sum/overflow witness (`SumI128`, never conflated with a widened scalar); preserves DataFusion wrapping across combined metadata + scanned contributions in the same `Single` or `Partial -> Final` typed accumulator state.
  - `MIN`/`MAX` (`Q06` explicit activation): requires exact persisted min/max evidence (not conservative pruning bounds) matching adapted type/null semantics.
  - `AVG` (`Q02` proven vs `Q03`/split-worker declined): requires a **global pre-substitution `<= 2^53` proof** over the complete pinned contribution set (all files/workers, checked arithmetic, exact count, matching Float64 finalization) *before* any worker substitutes metadata. Missing bounds, overflow, unbounded live sources, or incomplete evidence decline that `AVG` globally to ordinary prepared Float64 scanning. Never qualify workers independently and fail at `Final`, never replace Float64 `AVG` with wide-integer arithmetic, and never add a distributed coordination service.
  - `FoldSumConstant` (`Q29` explicit activation): prove via plan inspection that legal linear `SUM` expressions rewrite, repeated `SUM`/`COUNT` states deduplicate, rewritten states consume metadata, NULL/overflow semantics hold, and unsupported narrow-width/unsigned-sub/volatile shapes decline.
  - Mixed queries: fold eligible aggregates while scanning ineligible ones (`AVG`, float/decimal `SUM`, `COUNT(DISTINCT)`) on the same execution; reject metadata folding when delete evidence cannot be accounted for or old-edition files lack exact witnesses.

| Journey 4.3 Check | Valid | Violation (Automatic Reject) |
|---|---|---|
| Mixed fold + scan | Exact granule folds once into accumulator state without decoding its aggregate input; partial granule scans into the same state | Fold-then-discard-and-rescan, double-counting a contribution, or scanning exact granules for the folded aggregate |
| `AVG` substitution | Global `<= 2^53` proof decided once over complete pinned cut before worker substitution; unproven domains scan in Float64 | Per-worker independent qualification, wide-integer `AVG` substitution, or late `Final`-stage repair |
| `Q06` & `Q29` activation | Explicit positive activation fixtures for `MIN`/`MAX` and `FoldSumConstant` state deduplication + metadata consumption | Passing SQL output via 90 independent scans/states or unverified `MIN`/`MAX` full scan |

---

### Pillar 2: Memory Layout & Pre-Admission Accounting

1. **Flat, compact representations:**
   - Dictionary bitsets use packed 64-bit words (`Box<[u64]>` / `Vec<u64>` sized to `dict_len.div_ceil(64)`); transform maps use flat `Box<[u32]>` / `Vec<u32>`. Zero per-entry heap `String`/`Vec` allocations.
   - Condition entries use flat per-granule state arrays (`Box<[AtomicU8]>` + lazy `Box<[OnceLock<MixedGranule>]>`). Sparse survivor lists (`Box<[u16]>`) are persisted *only* under the accepted density threshold (`count <= list_max`), never duplicating dense bitmaps and large sparse lists unconditionally.
   - Metadata folding writes directly into each worker's existing flat typed accumulator (`ScalarAggAccumulator`) with zero per-file/per-granule heap-allocated intermediate structs.
2. **Strict pre-admission before allocation (`try_grow` first):**
   - Pre-admit cache keys, bitsets, transform tables, `ConditionEntry` headers/arrays, `Mixed` bitmaps/sparse lists, builder temporaries, and fallback scratch *before* allocating or growing backing buffers.
   - Never allocate first and charge retroactively.
3. **Exact ownership transfer & bounded eviction:**
   - On cache publication, transfer the exact admitted byte charge from builder/query scope to the unified CLOCK cache entry; racing-loser allocations drop immediately and settle their temporary charge to `0`.
   - Eviction unlinks the entry from the CLOCK table without releasing borrower-held bytes; retained backing stays charged until the final borrower handle drops. Zero query-lifetime pinning of evicted entries past borrower release.
   - Cache admission refusal continues correct uncached execution strictly within admitted query memory without uncharged allocation.

---

### Pillar 3: Algorithm Flow & Concurrency Design

1. **Shared query-wide CPU worker budget:**
   - All scan, dictionary-build, condition-evaluation, metadata-fold, and merge CPU work executes under the query's bounded `MorselScheduler` + `tokio::task::JoinSet` worker budget (`W = target_partitions.max(1).min(morsels.len())`).
   - Zero nested `P x W` or `W x 8` thread/task explosions, zero sequential `for file in files` loops, zero unspawned CPU-bound `.buffer_unordered()`, and zero serial coordinator bottlenecks.
2. **Lock-free single-flight cache construction:**
   - Dictionary bitset/transform and condition construction MUST execute completely *outside* CLOCK/map locks so independent keys and unrelated queries make uninterrupted progress.
   - Cooperative `CancellationToken` polling MUST run inside all dictionary-build, granule-evaluation, and metadata/scan CPU loops.
   - Waiter lifecycle: cancelling an initiating or joining waiter MUST NOT cancel surviving waiters; cancelling *all* waiters, hitting a deadline, or encountering a builder error MUST remove the in-flight slot cleanly (no poisoned slot), leave no detached unbounded background work, settle reservations to `0`, and allow subsequent retries to build normally.
3. **Monotonic, idempotent concurrent partial publication:**
   - Condition-cache granules transition `Unknown -> {None, All, Mixed}` atomically via `OnceLock` payload publication followed by `CAS(Unknown -> state, Release)` and `Acquire` reads; `known` and `total` counters update strictly once on the winning CAS.
   - Overlapping or disjoint concurrent producers can never lose completed granules, regress a completed granule to `Unknown`, double-count totals, or expose partially initialized state.
4. **Sibling-error child cancellation & distributed consistency:**
   - Worker pools bind a child `CancellationToken` cancelled immediately on first sibling error so peer workers abort promptly and settle reservations to `0`.
   - Coordinator computes global `AVG` eligibility once over the pinned cut before dispatching `Partial` worker plans; authenticated remote followers consume their own warm dictionary/condition entries and emit exact `Partial` states without extra coordination waits or hidden coordinator-only fallbacks.

---

### Pillar 4: Non-Cheatable Test Coverage

**Mandatory Shared Test Harness (`crates/vala/vala-bifrost-redux/src/oracle/fused/test_support.rs`):** All Phase 4 concurrency overlap, in-flight cancellation/error, boundary-OOM, and zero-work proofs MUST reuse the shared `#[cfg(test)]` harness:
- `ControlledObjectStore` (`with_overlap_barrier`, `with_park_gate`, `with_fail_on_read`, `with_fail_on_path`, RAII active-worker tracking),
- `PeakTrackingPool` (exact peak reserved bytes and `grow_calls`/`shrink_calls` for boundary-OOM pre-admission and zero-alloc/0-settlement assertions),
- Zero-work and zero-fallback diagnostic counters (`WorkDiagnosticCounts`),
- SQL-level plan-admission and bound-pushdown assertions through `ProjectionExec` and real DataFusion wrappers,
- Ordered-output parity against independent reference oracles, and
- Live OOM + live cancellation 0-settlement on every operator and cache builder.

Per-file ad-hoc harnesses, participation counters, pre-cancelled tokens, trivial fixed-byte OOM limits, or output-only SQL checks are an **automatic Codex FAIL**.

Every Phase 4 track MUST ship tests across all four verification classes (Plan Admission/Rejection, Multi-Worker Concurrency/Width-Invariance, Zero-Fallback/Work-Counter Proofs, Memory Pre-Admission & Lifecycle) including these discriminating assertions:

| Fixture | Positive Proof | Forbidden Work (Zero-Work Proof) |
|---|---|---|
| Warm dictionary predicate | Cached bitset/transform consumed; no new build; forced hash-collision misses on distinct expr/schema/slice | Zero repeated expression evaluation or full-string predicate scan |
| Single-flight cancel/error | Leader cancel lets joiner finish (1 build); joiner cancel isolated; all-waiter cancel & builder error leave no poisoned slot; retry succeeds | Zero stranded reservations (`reserved() == 0`), zero leaked active workers, zero duplicate builds |
| Warm condition cache | Covered granules consumed from cache; concurrent overlapping/disjoint publishers monotonic | Zero covered-predicate re-evaluation; zero lost granules or double-counted totals |
| Interrupted condition cache | Park gate mid-file + live cancel leaves unvisited granules `Unknown` and `part_total() == None`; resume completes exact count | Zero premature `part_total()` or `Unknown -> None` corruption |
| Complete filtered `COUNT(*)` (`Q01`/`Q20`) | Complete `part_total()` contributes directly to delivered count under proven visibility | Zero predicate-lane decoding or row-by-row recount |
| Complete `None` file (`Q19`) | File skipped from complete sound evidence | Zero Bloom/data/payload reads for skipped file |
| Mixed selection & delete refusal | Exact survivors reach scalar/grouped/distinct/Top-K/gather; delete-bearing cut refused before cache reuse (warm & cold) | Zero rejected-row payload materialization; zero cached bypass of delete/stale-object checks |
| Metadata-only / mixed aggregate (`Q02`/`Q06`) | Persisted exact stats fold once into final state (`COUNT`, wrapping `SUM`, `MIN`/`MAX`) | Zero aggregate-input decode for folded granules; zero fold-then-rescan |
| Proven vs declined `AVG` (`Q02` vs `Q03` / split `2^52`+`2^52+1`) | Global `<= 2^53` proof activates or declines globally before worker substitution | Zero AVG-input scan when proven; ordinary prepared Float64 scan when declined |
| `Q29` linear `SUM` rewrite | Plan inspection proves legal `FoldSumConstant`, shared states, metadata fold, and unsupported-shape decline | Zero 90 independent scans/states |
| Remote worker reuse | Authenticated follower consumes its own warm dictionary & condition entries and emits `Partial -> Final` parity | Zero hidden coordinator-only fallback or uncounted observations |
| All-43 Gate 3 regression check | Intermediate gate (`<= 2.00 s` sum, `<= 14.0 ms` geomean, `<= 7.0 GiB` root, `0 B` dead, `<= 75 s` load) | All 43 per-query deltas reported vs Phase 3 & `c7c693caa2` with recorded fork identities; no hidden family regression |

---

### Hard Verifier Exit Gate: Wave-0 Parametric Contract, Orthogonal Parity Record, Dual Independent Signoff & 43-Query Side-by-Side Profiling

Phase 4 (and each individual journey 4.1, 4.2, and 4.3) is **NOT complete** until ALL of the following closeout requirements are satisfied:

1. **Extend the Phase-3 Shared Enforcement Foundation & Parametric Registry (Required Before Phase 4 Journeys Close):**
   - **Compile-Time Single-Owner Types:** Preserve `MorselScheduler::new` as `#[cfg(test)]`-only, preserve the shared `estimate_flat_tag_table_bytes` helper and compile-time `const _: () = assert!(...)` radix hash-bit disjointness bounds, and route every new Phase 4 operator through the shared `RetainedBatchStream` wrapper in `oracle/fused/memory.rs` established in Phase 3.
   - **Parametric `FusedOperatorContract` Harness (`oracle/fused/test_support.rs`):** Extend the Phase-3 exhaustive operator registry with every new Phase 4 cache/metadata operator path so all operators pass the same contract suite: (a) stepped OOM boundary sweep from `0` to peak (`ResourcesExhausted`, `peak <= limit`, `0` settlement), (b) active-stream-drop cancellation at a live `Barrier` with I/O gates kept closed and no external parent cancel (`current_active == 0`, `reserved == 0`), (c) live output-batch reservation retention until next poll / EOF / drop, and (d) worker-scoped allocator instrumentation around every exercised worker hot loop, aggregated across all spawned workers, plus a self-test proving that an injected worker-thread allocation fails the assertion.
2. **Written 7-Grouping Orthogonal Parity Record (All Columns `YES`):**
   Complete the same 7-grouping parity table mapped to Task 004 requirements/goals (`1. Scan Decode & Lane Publication`, `2. Work Claiming & Parallel Scheduling`, `3. Key Identity, String Reps & Dict Fronts`, `4. Hash Table, Probing & Local Pre-Agg / Prefilter`, `5. Parallel Merge, Owner Regions & Bounded Top-K`, `6. Memory Governance, Pre-Admission & Lifecycle`, `7. Warm Caches, Metadata Short-Circuit & Late Gather`), recording Bifrost Owner, Reference Comparison Owner, and separate `YES/NO` columns for **Algorithm**, **Execution**, **Memory**, and **Tests**. **Every column must be `YES`.**
3. **Mandatory Pre-Review Mechanical Sibling-Sweep (Zero-Hit Gate Before Review):**
   Before launching any closeout review round, run an automated cross-operator sweep across all of `oracle/fused/`, `oracle/vortex_engine/`, and `storage/` proving **0 remaining instances** of every known sibling-drift defect class:
   - Unreserved `MorselScheduler::new` or un-admitted scheduling/seed vectors in production paths
   - Hardcoded thread, worker, owner, or cache-entry concurrency caps (`MAX_THREADS`, `.clamp(1, N)`, `.min(N)` on parallelism)
   - Hash-table byte estimators diverging from `FlatTagTable::with_capacity` (`ceil(n * 4 / 3)`) or `StringArena` slab rounding
   - Radix/subdivision hash-bit slices overlapping `FlatTagTable` H2 (`57..64`) or low H1 (`0..16`) bits
   - `JoinSet`s missing shared `CancelOnDropGuard` / `abort_and_drain_join_set` or active-stream-drop tests with park gates kept closed
   - Emitted `RecordBatch` streams dropping output `FusedReservation` before next poll or stream drop
   - Retired duplicate operators or red `--lib` tests
   - Warm-cache bypasses of delete/visibility/generation checks or un-governed cache allocations
4. **Dual Independent Two-Lens Reviewer Consensus (14 Independent Reviews Total):**
   **2 independent read-only reviewers** must audit each of the 7 logical groupings separately using **two distinct lenses** and **agree (`PASS`, 0 P0, 0 P1, all 4 columns `YES`)** before Phase 4 closes:
   - **Reviewer A (Parity Lens):** Audits algorithm, execution flow, memory layout, and warm-cache/metadata semantics line-for-line against the target reference mechanics.
   - **Reviewer B (Adversarial Invariant & Test-Cheatability Lens):** Audits cross-operator invariants (consuming the mechanical sweep output) and attempts to falsify every regression test by checking whether removing or weakening the guarded invariant would still pass.
5. **Full 43-Query Side-by-Side Comparison & Profiling (`Q00`–`Q42`):**
   Run and record a side-by-side timing comparison for **every single query (`Q00`–`Q42`, all 43 queries)** against the reference baseline, with CPU and heap evidence from two separate, mutually exclusive diagnostic executions of the same candidate and workload: one with `--profile cpu` and one with `--profile heap`. Never combine them in one run (`--profile both`); keep both diagnostic runs separate from unprofiled timings and compare each only with a matched diagnostic control.
6. **Performance Goals & Code Quality:**
   Meet Task 004's quantitative Gate 3 goals (`<= 2.00 s` best-hot sum, `<= 14.0 ms` geomean, `<= 7.0 GiB` root, `0 B` dead, `<= 75 s` load, plus `32 vCPU / 64 GiB` scaling check), with matched diagnostic controls and independent diagnosis recorded for every milestone, with clean, maintainable, well-structured Rust code (`mise run fmt`, clippy `-D warnings`, full rustdoc, zero hacks) and all non-cheatable `test_support.rs` proofs passing on the final pinned commit.

Any P0, P1, `NO` column, reviewer disagreement, or unverified 43-query parity gap blocks Phase 4 exit and prevents advancement to Phase 5 until remediated and re-verified. A missed intermediate target pauses advancement for diagnosis and a maintainer decision; it never weakens the target. Phase 5 also requires the maintainer's accepted end-of-phase `$wyrd-task-review`.
