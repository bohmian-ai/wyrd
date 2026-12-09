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
diagnostician → Gate 3 for each experimental implementation milestone.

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
