---
id: TASK-003
kind: implementation
status: approved
spec: SPEC-bifrost-vortex-nextgen-olap
spec_revision: 4
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011]
depends_on: []
parent_task:
remediates: []
---

# Phase 3 — Prepared execution through real Oracle consumers

This is the single implementation task/plan for phase 3. Its parts are ordered
journeys and experiments, not separate tasks. Contract: [revision 4, approved](../spec.md).
Approach: [phase-3 design](../design/phase-3-plan-proposal.md) §§3.1–3.5 and
[competitor-grounded decisions](../design/competitor-grounded-conflicts.md).

## Entry, outcome and ownership

`depends_on` lists predecessor tasks in this new three-task packet; it is empty
for phase 3 because phases 1–2 and Gate 3 R4 remediation closed on pinned
control **`c7c693caa2` / `0bb9b36842`** (Vortex `50bc9d8690`, Compaction
`be6db90f44`; 16/32 Gate 4 control: `69.88 s` load, `6.95 GiB`, `0 B` dead data,
`11.01 s` best-hot / `79.4 ms` geomean, 43/43 verified; 32/64: `65.75 s` load,
`7.00 GiB`, `8.63 s` best-hot / `75.8 ms` geomean). That control supplies the
per-statement source snapshot and distributed captures, independently sorted
immutable Vortex parts (Option A), and the unified CLOCK `ImmutableFileCache`.
Freeze this pinned Wyrd/Vortex/Compaction control for phase 3 comparisons.
E2-Rev4 remains historical context, not an isolated phase-3 control.

The accepted production writer/reader/cache supplies charged post-wrapper
segments, FlatDicts, exact field/granule statistics and overflow witnesses,
65,536-row segments/8,192-parent-row granules and verified sort metadata.
Missing inputs return to their existing owner. Hand-built fixtures alone do
not establish that these outputs reach execution.

A caller's typed analytical query will consume that preparation through
Vortex's existing V2 pipelines/IO/encoding owners and Oracle's typed fusion
boundary, producing DataFusion-compatible aggregate/Top-K states and results.
The old executor already fuses: this work removes repeated preparation,
intermediates and string work, rather than treating a rename as a speedup.
Keep the agreed `oracle/fused/` destination and existing `fuse_vortex_plans`
integration. Reuse correct safe aggregate/radix/distinct/Top-K support.

Carry each replacement through cold planning, `oracle/mod.rs` cached-leaf
collection/restoration/source rebinding, `oracle/exec.rs` recognition,
the Scribe hot-provider path in `oracle/follower.rs` where applicable, and the
persisted Oracle worker path. On the Oracle worker, use the existing Vortex
stage codec and fuse in `TenantWarehouseReads::rewrite_worker_plan` after
authenticated tenant/source rebinding. Keep the existing serialized stage
contract and partitioning/partial-state semantics. The PeerCluster SDK
journey must show a remote Oracle worker consuming a real prepared persisted
file and its output reaching finalization. Scribe follower evidence is
separate. Retire that
responsibility's old callers with it; distinct unreplaced capabilities can
remain temporarily. No second source reader, scheduler, SQL/expression engine,
JIT, persisted-layout rewrite, benchmark branch or caller engine switch.
Representation kernels stay in Vortex; SQL eligibility/aggregate semantics
stay at the Bifrost–DataFusion boundary. Reuse leader algorithms with their
proof conditions; clean-room algorithm precedent only
source. Preserve the Vortex-only storage boundary in REQ-007.

## Settled implementation seam

### Vortex prepared-tile API (`vortex-fastlanes`)

Extend existing `encodings/fastlanes/src/chunk_unpack.rs` via
`src/chunk_unpack/{prepared,scratch,validity}.rs` in the Vortex fork,
re-exported through `encodings/fastlanes/src/lib.rs` (`pub use chunk_unpack::*`).
Do not create another decoder crate or scan/IO framework.

```rust
pub struct PreparedPrimitive<T: FastLanesChunkUnpack> { /* immutable descriptor + retained owners */ }

pub struct PrimitiveTileScratch<T: FastLanesChunkUnpack> {
    values: [T; FL_CHUNK_SIZE],
    block: [T; FL_CHUNK_SIZE],
    indices: [u16; FL_CHUNK_SIZE],
    valid: [bool; FL_CHUNK_SIZE],
}

pub enum TileValidity<'a> {
    AllValid,
    AllNull,
    Mask(&'a [bool]),
}

pub struct PrimitiveTile<'a, T> {
    pub values: &'a [T],
    pub validity: TileValidity<'a>,
}

impl<T: FastLanesChunkUnpack> PreparedPrimitive<T> {
    pub fn try_new(
        array: ArrayRef,
        ancestors: &[Validity],
        ctx: &mut ExecutionCtx,
    ) -> VortexResult<Option<Self>>;
    pub fn len(&self) -> usize;
    pub fn decode_tile<'a>(
        &self,
        rows: Range<usize>,
        scratch: &'a mut PrimitiveTileScratch<T>,
    ) -> VortexResult<PrimitiveTile<'a, T>>;
}
```

- `try_new` resolves encoding, collapsed slice coordinates (`push_down_slice`),
  global/blocked `BitPacked` offsets (`execute_block_offsets`, unifying
  `BitPacked` and `BitPackedV2`), `FoR` reference, `MaterializedPatches`
  (including patch + `FoR` reference), single-block `rle_decompress::decode_chunk`
  tables, `ConstantData::scalar`, and ancestor-conjoined `Validity::execute_mask`
  **once** (`Ok(None)` = unsupported representation; malformed supported input = `Err`).
- `decode_tile` accepts any in-bounds `0..=1024` logical range with **zero heap
  allocation, zero `ExecutionCtx`, and zero IO**. Returning `TileValidity::AllValid`
  lets non-null tiles skip `scratch.valid` writes and per-row null branches.
- Retain owning `ArrayRef`/`ByteBuffer` handles so `pin_charged_unwrapped_segment`
  keeps `Arc<ChargedEntry<UnwrappedSegment>>` charged across cache eviction and
  async borrows; newly materialized auxiliary buffers and scratch take
  query-owned reservations.

### Wyrd `oracle/fused/` layout & integration points

Create modules incrementally as each journey lands under
`crates/vala/vala-bifrost-redux/src/oracle/fused/`:

- Core (Journey 2): `mod.rs` (exports only), `planner.rs`, `spec.rs`,
  `aggregate_exec.rs`, `scan.rs`, `memory.rs`, `aggregate/{mod,update,output}.rs`,
  `keys/{mod,strings}.rs`
- Journeys 3–6: `dictionary/{mod,front_light,countwalk}.rs`, `distinct.rs`,
  `admission.rs`, `top_k.rs`, `top_k_scan.rs`, `unordered_limit.rs`,
  `merge/{mod,radix,table}.rs`

Pin these six integration points:
1. Cold planning: `super::fused::fuse_vortex_plans` at `oracle/mod.rs:3006`.
2. Cached fused leaves & rebinding: `oracle/mod.rs` (`collect_cacheable_vortex_leaves`,
   `restore_cached_physical_plan`, `is_single_batch_plan`), preserving fresh
   per-execution state and single-leaf two-source Top-K rebinding.
3. Execution recognition & attempt context: `OracleQueryScanStats::visit`
   (`oracle/exec.rs`) and `bind_plan_attempt_context` (`oracle/vortex_scan.rs`).
4. Scribe follower: retain fusion at `oracle/follower.rs` after authenticated
   provider resolution and codec decode.
5. Persisted Oracle worker: call `super::fused::fuse_vortex_plans` after
   `self.bind(event.plan)?` in `TenantWarehouseReads::rewrite_worker_plan`
   (`oracle/exec.rs`), keeping `vortex_stage_codec` unchanged.
6. Reuse vs. retire: relocate `agg_state.rs`/`output.rs`, `DistinctPartitionChunks`,
   `merge/radix.rs`, and `StreamingTopK`. Do **not** carry `MorselScheduler` into
   `oracle/fused/`, and do **not** copy `peel_scan_batch`'s `unmasked_field`
   shortcut (it drops ancestor validity).

## Ordered journeys and live evidence

Implement one journey at a time. Add actual assertion locations, focused
commands, RED/GREEN observations and limitations under that journey. Unit
proofs protect distinct machinery once; real-file seams and SDK journeys
prove their outputs are actually consumed. General fallback-only correctness
cannot prove delivery of a required optimized family.

### 1. A maintainer compares a candidate using the official method

REQ-010. Starting with existing ClickBench result JSON and a disclosed cohort,
the maintainer invokes `benchmarks/clickbench/leaderboard.py` and receives the
official geometric mean of `(0.010 + time)/(0.010 + cohort-best time)`, with
seconds as units. Use the smaller of successful second/third repetitions only
when both succeed; zero is valid. Raw sum/geomean remain separate, without the
reader's 1-ms floor. Disclose category/hardware/tuned filters, complete all-43
eligibility, exclusions and the pinned official method/source. Keep final
SELECT caching disabled and distinguish intermediate reuse from results.

Extend the existing reader, not a reporting service. Cases: zero/very small
times, unequal second/third hot runs, failed/missing hot runs, cohort changes,
complete43 filtering and same-host baseline availability. Arithmetic/selection
owner tests beside the reader plus an actual CLI invocation over fixture
records prove reported values and labels. Expected RED is its old floor/ratio
or hot-run selection, not a runtime benchmark. Use the existing SDK Python
pytest/ruff environment through `mise exec -- uv run --directory
sdks/wyrd-sdk-python ...`, with actual new test paths/selectors recorded
before RED. No benchmark-specific test lane currently owns this reader; reuse
that environment rather than create another framework. This reporting part
records purpose/tests/learning; engine Gate 2/3 are not applicable to it.
Complete it before the first official-score comparison in this program.

**Required acceptance 3.1**

At the reader CLI, create records A, B and C with 43 query slots. All valid
hot times on 42 slots are 10 ms. On the remaining slot, A's hot repetitions
are 0 and 12 ms, B's are 10 and 15 ms, and C has a failed hot repetition.
Give A and B different cold times. Assert that C is excluded and disclosed,
A's hot score is 1, and B's is `2^(1/43)`, within the reader's declared
numeric or display precision. At the computation boundary assert A's selected
hot time is zero and its raw hot sum is 420 ms. The old scoring code must
fail the score or zero-preservation assertion.

**Live evidence (Journey 3.1 — COMPLETE on `d3e4270f0`)**

- Assertions: `benchmarks/clickbench/test_leaderboard.py` (`test_acceptance_3_1_computation_boundary`, `test_acceptance_3_1_cli_invocation`, `test_zero_and_sub_millisecond_times_without_1ms_floor`, `test_unequal_hot_runs_and_failed_hot_run_exclusion`, `test_cohort_change_updates_best_and_shifted_ratios`, `test_complete_43_filtering_and_filter_disclosure_cli`, `test_same_host_local_baseline_comparison_cli`).
- Focused commands:
  - `mise exec -- uv run --directory sdks/wyrd-sdk-python ruff check ../../benchmarks/clickbench/leaderboard.py ../../benchmarks/clickbench/test_leaderboard.py`
  - `mise exec -- uv run --directory sdks/wyrd-sdk-python pytest -v ../../benchmarks/clickbench/test_leaderboard.py`
- RED (`816b83d2bf`, after Codex `$wyrd-task-review` tightened 3 P1 test gaps on `0cdad19f76`): 7 collected, 7 failed (baseline accepted `SystemC`, dropped `0.0`, applied 1-ms floor, used unshifted ratios, omitted disclosures).
- GREEN (`d3e4270f0`, zero edits to `test_leaderboard.py` after handoff): `All checks passed!`, `7 passed in 0.20s`. Engine Gate 2/3 N/A (non-measurement reporting contract).

### 2. A caller executes and repeats prepared scalar SQL

REQ-001, REQ-002, REQ-004, REQ-007, REQ-008. A tenant SDK caller loads real
new-edition files, issues supported count/sum/average/min/max SQL, repeats it
warm, then executes the applicable analytical plan through a follower. The
result/schema/partial-state/terminal matches pinned DataFusion semantics while
the charged prepared representation actually reaches the replacement.
Preparation resolves encoding once; execution uses reusable ≤1,024-value
scratch with no heap allocation per decoded tile. Cover signed/unsigned
8/16/32/64-bit Primitive, BitPacked/V2, FoR, RLE, Constant, patches, slices,
partial final tiles and logical/ancestor validity. Unsupported encodings and
old editions use the generic read owner. Unsupported SQL shapes stay general
DataFusion before execution; a running failure never restarts another engine
after output escapes.

At the Vortex owner prove tile values/validity and allocation behavior; at the
real writer/file/reader seam prove actual preparation consumption. At tier 1,
`wyrd-testing` Oracle SDK/server journeys prove cold/warm/rebound/follower
results, fresh execution state and cancellation/deadline/pressure terminal
behavior. Inspect retained charges while aliases/async work live, not just a
final zero. Reuse cache-owner proofs instead of repeating LRU tests. Existing
SQL may already return correct answers; missing prepared activation or repeated
tile allocation is the expected gap, not an invented wrong SQL result. Apply the shared RED rule to the activation assertion.

**Required acceptance 3.2**

At the encoding owner, use an offset-3 slice of 1,025 logical rows. For the
patched fixture use source value 7 except at physical indices 1,026 and 1,027,
which are 41 and 43. Assert the decoded patches are at logical offsets 1,023
and 1,024 and that the final tile contains exactly one row. Put an ancestor
null at logical offset 1,022 and assert validity independently of value bits.
For each required width/encoding, assert the actual representation and use
representable values, including extrema where applicable. Check no heap
allocation per tile after admitted scratch setup. The real-file seam asserts
the written edition/encoding and actual consumption of the retained prepared
representation.

At the SDK boundary, use non-null values 2 and 6 plus one null, and check
COUNT(column), SUM, AVG, MIN and MAX return `(2, 8, 4, 2, 6)` with the expected
types. Publish a new eligible source containing 10 and repeat identical SQL
after the cut becomes authoritative. Assert the cached template was rebound
and the result is `(3, 18, 6, 2, 10)`. In the applicable PeerCluster case,
use the existing analytical test setup to make the remote stage eligible.
Assert a remote Oracle worker actually reads prepared persisted input and its
partial state reaches finalization. For cancellation, hold a real query read
in flight before cancelling via its production owner and assert the stable
terminal, charge retention while borrowed, and eventual settlement. A passing
fallback result or cancellation before the read starts cannot pass the case.
In the production SDK streaming journey, consume a known first batch and
confirm the replacement path produced it on that execution. Then trigger
a read failure on a later input through the existing failure seam. Assert that the client saw the first batch, receives the existing
error terminal exactly once, and observes no subsequent or duplicate rows.
Observe that execution does not restart on the ordinary path after output
has escaped. A failure before the first batch cannot pass this assertion.

REQ-011. In this first instrumented milestone, extend the existing
QueryProfile and executed-plan count owners. Pin exact local and remote work
counts for the fixture. Require prepared tiles consumed and zero generic
decode for the fully eligible input, and observe generic decode on a separate
unsupported input. Run identical SQL twice under different
trace identities and arrange distinct, known work counts by changing the
eligible input between invocations. Hold the first profile's settlement or
delivery to the diagnostic collector until the second record arrives. Assert
in the actual capacity diagnostic consumer that each repetition has exactly
one record with its own counts, including the first record when it arrives
after response delivery. In the remote fixture, assert a known nonzero
worker contribution reaches the leader total exactly once. Arrival-order
matching, leader-only totals, or counting a remote contribution twice must
fail. A missing remote contribution or unmatched identity shows as partial
or unavailable in the capacity evidence. Assert the ordinary metrics
recorder alone leaves capture off. The scoped test and CPU diagnostic launch
enable observation only. Preserve the no-allocation tile assertion separately.

### 3. A caller groups strings without processing full values per row

REQ-003, REQ-004, REQ-007, REQ-008. From journey 2's prepared source and actual
FlatDict owners, selected slice-local codes drive front-light counts/touched
values, then live-code countwalk transforms and eligible deferred MIN.
DataFusion consumes exact merged aggregate states and materializes needed
result strings. Merge cross-file values under REQ-003's key identity: routing
collisions compare the complete key image, eligible dictionary strings compare
both words of their process-seeded 128-bit SipHash-2-4 fingerprint without
decompressing a representative and keep an independent output representative,
non-fingerprinted byte keys compare exact bytes, and NULL stays distinct from
every non-null image. Local codes are not global identities. Counter widths cover their actual scope. Preserve
multiplicity, coercion, AVG state, HAVING dependencies and required errors.

The SDK caller groups multiple files whose same strings have different codes,
with null/empty values, filters, multi-key groups and non-injective transforms;
results match reference execution. A forced collision belongs at the cheaper
value-identity owner. Rename fields/change eligible expressions to demonstrate
typed lowering rather than query matching. Cover selected versus unused
fallible values so deferral never hides a required error. Owner tests prove
identity/state; real dictionary seam plus tier-1 Oracle cold/warm/follower
journeys prove consumption. Missing code-domain activation/deferred work is
the expected gap even if the old engine answers correctly.

**Required acceptance 3.3**

Use real written dictionary slices with values `[A,a]` and `[a,b]` in their
actual code orders. Before querying, assert that `a` has different codes and
that one code denotes different values across slices. Use filtered-out
repeats of those values to make the real writer admit both dictionaries if
needed. On the selected input
`A,a,a,b` plus one NULL, group by the eligible lowercase transform and
assert grouped counts `(a,3),(b,1),(NULL,1)`, comparing unordered results as
a multiset. For the `a` group, assert MIN of the original strings is `A`.
Use selected and unselected fallible values to pin the existing DataFusion
error versus success behavior with the same predicate/operation. Assert live
code processing and deferred materialization on the real query. Force a hash
routing-hash collision at the value-identity owner and require distinct
values to stay distinct on both the fingerprinted and the exact-byte paths. A fixture that never creates two real dictionaries fails setup.

REQ-011. On the exact cross-slice fixture, observe selected code-domain
rows and actual deferred materializations. Distinguish full-string fallback
work at the same query scope. Any extra prefix-scan count needs a diagnostic
question that the existing counts cannot distinguish.

### 4. A caller combines exact distinct with ordinary aggregate riders

REQ-003, REQ-004, REQ-007, REQ-008. Journey 2's selected tiles and journey 3's
dictionary identity, where needed, supply group/distinct keys and rider values.
Reuse the owning pair-dedup/aggregate machinery and produce existing Single or
Partial→Final states. The SDK caller combines COUNT(DISTINCT) with SUM/COUNT/AVG
across files/partitions: repeated pairs affect distinct once, while **every**
selected row affects riders. Preserve groups with only null distinct values
and valid riders; supported distinct domains cannot interfere with each other.
Unsupported combinations retain general execution.

Use focused state-owner tests for dedup versus multiplicity and pressure/
cleanup, a real-file integration seam and tier-1 local/follower query results.
A distinct-only assertion cannot prove riders. The expected delivery gap is
missing replacement execution or wrong rider multiplicity, whichever the
current path actually exhibits; do not manufacture RED for already-correct
semantics.

**Required acceptance 3.4**

Make two real inputs with rows `(a,x,10),(a,x,20)` and
`(a,y,30),(a,NULL,40),(b,NULL,5)`. Group by the first column and select
COUNT(DISTINCT key), SUM(value), COUNT(*), AVG(value). Assert typed results
`(a,2,100,4,25)` and `(b,0,5,1,5)`. Require both input contributions and actual
fused state consumption, including applicable remote Partial→Final. A replay
that counts distinct correctly but drops repeated or NULL-key rider rows
must fail.

REQ-011. Bind the distinct and rider result assertions to selected rows
actually consumed by fused state. Use a declined shape to prove the
ordinary path at its actual scope.

### 5. A caller gets exact grouped Top-K through restricted two-pass admission

REQ-003, REQ-004, REQ-007, REQ-008. Journey 2's ordinary exact aggregate and all
selected pinned files/partitions supply a scalar first pass. For the approved
count-descending domain, its key belongs to the final group key; relevant
secondary singleton ordering follows that key. With N including OFFSET, retain
all repeated scalar keys plus enough singleton keys in the applicable tie order,
conservatively admit NULL, and aggregate **all** rows of admitted groups. Write
the adapted proof before enabling elimination. Estimates choose profitability,
never candidate correctness. HAVING/errors/order/aggregate shapes without the
proof use ordinary aggregation before elimination. Enable elimination only
when a single admission owner can prove its first pass covers the complete
selected domain. Decline on split worker input without that proof. No new
cross-worker candidate exchange or coordinated second read is in scope.

The SDK caller requests composite grouped Top-K over adversarial splitting,
all-singleton input, boundary ties, secondary order, NULLs, filters, OFFSET and
cross-file/partition counts. Expected output is a SQL-permitted exact result;
no possible winner is lost. Focused admission-owner tests prove candidate
supersets and decline conditions. Real-file and tier-1 journeys prove active
second-pass execution on eligible multi-partition input and ordinary
aggregation for split Oracle workers when coverage cannot be proven. In the
split case, put the same scalar key once on each worker, each alongside a
different earlier singleton, and assert that the globally repeated key wins.
Cancellation/pressure settle retained first-pass state. Expected gap: missing
proven replacement activation or a demonstrated admission defect; ordinary
fallback for all eligible cases does not deliver the optimization.

**Required acceptance 3.5**

For `GROUP BY scalar, composite ORDER BY COUNT(*) DESC, scalar ASC LIMIT 1`,
put `(X,p),(A,p)` on one Oracle worker and `(X,p),(B,p)` on another. Assert
the actual worker split, ordinary aggregation, and winner `(X,p,2)`. In the
eligible complete-domain case, keep these rows under one admission owner
across files, with enough additional singleton losers to make the path
profitable. Require the same winner, an observed eliminated singleton, and
both X contributions in the second pass. For a singleton tie, use
`(A,p),(B,p),(C,p)` and `LIMIT 1 OFFSET 1` with the same order, requiring
`(B,p,1)` even when files are visited in reverse order. The complete-domain
and split-worker checks are both required.

REQ-011. On the eligible fixture observe admitted keys and eliminated
selected rows. Observe a decline on the split-worker fixture and prove the
same global winner through ordinary aggregation.

### 6. A caller receives the right ordered rows and complete limited groups

REQ-003, REQ-004, REQ-007, REQ-008. Actual sort-prefix/minmax evidence and
selected row locators from the prepared source feed pruning/boundary search,
ZoneWalk/Top-K and late payload gathers; dictionary ordering uses journey 3's
actual owner. Because Phase 1–2 emits independently sorted immutable Vortex
parts (Option A) whose leading-key ranges may overlap across parts, cross-part
pruning and ZoneWalk must use per-part/per-granule bounds and never assume
globally disjoint parts. Prove remaining bounds exclude every better row, including
secondary ties, before stopping. Adjacent run folding cannot globally close a
group. Dictionary Top-K counts occurrences, not unique codes. Unordered grouped
LIMIT may choose candidates, but their final aggregates still consume all
contributing selected rows.

The SDK caller requests ordered payload rows or limited groups across files
and slices: repeated smallest values, filtered-out codes, null order, equal
leading keys/different secondary keys, a winner in the last granule, OFFSET
and LIMIT 0. Inexact/stale evidence retains ordinary execution. Results and
payloads stay bound to the same cut/selection and resource/cancellation owner.
Focused pruning/state tests plus actual persisted-evidence seams and tier-1
Oracle local/follower journeys prove legality and late gathers. Missing
activation or premature stopping/gathering is the expected gap, not a renamed
operator. General joins/windows/grouping sets/volatile or unsupported nested
shapes remain outside fused eligibility.

**Required acceptance 3.6**

For row Top-K, put `(a,4,40),(a,3,30)` in an earlier span and
`(a,1,11),(a,2,20),(b,1,10)` in the last span of a file sorted on the
leading key alone, with a separate filtered-out
`(a,0,99)` row. For `ORDER BY key, secondary LIMIT 2 OFFSET 1` require payload
IDs `[20,30]` in that order. Assert the actual span layout, repeated leading
code occurrences, and payload work limited to the admitted Top-K locators
including any locators needed for OFFSET. For unordered grouped LIMIT, give
each of two pilot groups one early row and two later rows, and use
`SELECT key, COUNT(*) ... GROUP BY key LIMIT 1`. Accept either group paired
with count 3 and require observed completion of that chosen group's
contributions. A test that permits a first-span count of 1 fails.

REQ-011. Count actual payload rows gathered for the ordered fixture. Verify
that the gather consumes only admitted locators, including those needed for
OFFSET. A correct output after decoding all payloads fails this work assertion.

## Experiments and phase exit

Keep successive parts attributable: prepared scalar execution; front-light
aggregation; live-code transforms/deferred materialization; distinct riders;
exact two-pass admission; sorted pruning/ZoneWalk; late materialization/grouped
LIMIT. Register each hypothesis and log each part's tests/results/learning.
Use actual prior accepted candidate as control and label confounds. Preserve
historical per-query predictions as hypotheses, not replacement acceptance.
Run the shared sequence for each experimental implementation milestone;
measurements are verification, not extra user scenarios.

Phase exit requires connected proof for all six journeys, all43 parity and
activation evidence, resource/lifecycle/follower coverage, replaced
responsibilities retired, explicit experiment verdicts and the Stage 1
qualification below. REQ-009's global intermediate check still belongs after
phase 4.

### Stage 1 phase-exit qualification

The phase-3 exit candidate qualifies on the official local method: 9950X, 16
effective CPUs, 32 GiB, `tuned=no`, the official 100-file corpus of
99,997,497 rows and all 43 queries. Use unrounded successful observations; a
failed or missing repetition invalidates qualification.

| Requirement | Stage 1 |
|---|---:|
| Best-hot sum | ≤ 3.00 s |
| Raw hot geomean | Report |
| Verified queries | 43/43 |
| Successful official repetitions | 129/129 |
| Complete diagnostic repetitions | 129/129 |
| Peak process RSS | ≤ 20.90 GiB and ≤ matched reference budget |
| Mimalloc peak committed | ≤ 15.9 GiB |
| Mimalloc total committed | ≤ 31.8 GiB |
| Governed/live memory parity | Required |
| Governed shutdown balance | 0 B, explicitly settled |
| Exact requested allocation traffic | Report separately, matched instrumentation only |
| Total storage-root bytes, dead data-object bytes, fresh durable sorted load | Report |
| Scaling, 32 vCPU / 64 GiB | Required |
| Historical comparison against `c7c693caa2` with recorded fork identities | Required |
| Matched diagnostic control | Required |
| Independent milestone diagnosis | Required |

The 15.9 GiB peak-commit ceiling is the maintainer-ratified interpretation of
matched peak-commit parity. The scaling run demonstrates the actual resource
configuration, absence of oversubscription, correctness and per-query scaling;
it sets no speedup threshold. A missing required parity measurement blocks
that parity claim and the certification that depends on it. A Stage 1 miss
pauses advancement for diagnosis and a maintainer decision; do not weaken
targets.
Close its experiment entry and provide the immutable candidate/task evidence
to the maintainer for their `$wyrd-task-review` with Codex at this plan's end.
This is separate from pre-Gate-3 diagnosis. No automatic implementation review,
commit, push or next-phase execution is authorized by planning.

## Shared execution protocol


This section applies to all three phase tasks.

### Review the required tests before production changes

For each implementation milestone, prepare a test-only diff on the accepted
baseline for that milestone. The required acceptance cases in these tasks
are the minimum proof, including their fixture preconditions and path
assertions. Keep the other listed scenario variants. Record the exact fixture
or seed, SQL and parameters, physical preconditions, expected typed results or
error, required execution/ownership evidence, assertion locations, exact
positive selectors with managed setup, and what would fail on the baseline.
Use the existing journey entries as the evidence record.

First run each changed-behavior test on the baseline and record its
meaningful RED. For optimization of existing behavior, require RED on the
missing work or path assertion when observable, even if SQL parity is already
green. A setup or compile failure, a skipped test or a zero-selected command
does not count. Existing correct regression behavior may be green and
identified as such. Use the repository's `NOT_APPLICABLE` rule for genuinely
new work or static proof, with the reason recorded and the required acceptance
assertions still present. Test-only instrumentation must observe exercised
behavior and cannot force the implementation to pass.

Then have a maintainer-designated reviewer, independent of production
implementation, accept the test-only handoff before production changes for
that milestone begin. Record who accepted which test diff and when, with
the baseline Wyrd and resolved fork identities and selected-test output.
The reviewer checks that each fixture reaches the named production path and
that the assertion rejects the specified shortcut. Tests may share an accepted
handoff across milestones whose fixtures are already executable. Author
dependent tests against the accepted predecessor when its production behavior
is needed. This handoff is distinct from the pre-Gate-3 diagnostician and
the maintainer's end-of-phase task review.

After implementation, run the same accepted tests and affected owner lanes
on the exact Wyrd/fork candidate. Record GREEN and selected case counts. If
the test or fixture needs a material change, have the independent reviewer
accept the new proof and record the reason before relying on it. Preserve
prior evidence and repeat the meaningful RED where applicable. Report TDD
compliance separately from behavioral results. No after-the-fact run can
establish historical RED. If a required case is missing, skips, selects no
tests, fails its fixture precondition, or permits the stated shortcut, the
journey cannot be accepted. The implementer submits evidence. The
maintainer's independent task review decides completion.

### Capture query work in the existing diagnostic run

Use the [finalized diagnostics design](../design/query-work-diagnostics.md)
and REQ-011. The existing capacity ClickBench runner opts its local server
into capture for CPU diagnostics. Managed peer tests opt in each participating
Oracle at startup. Reuse SDK trace propagation and the settled profile to join
each record to query index and repetition. Save typed work counts and evidence
status in the diagnostic artifacts and summarize them through the existing
ClickBench owner. Keep the official result JSON intact. Zero fallback applies
only to the operation and input scope proven fully eligible. Mixed cases need
positive evidence for both paths.

Before **each bounded part**, including a distinct ablation or remediation,
update [experiment-log.md](../experiment-log.md) with hypothesis, expected result,
falsifier, principal variable, fixed method/workload, candidate/control
identities and planned tests. After tests, mini runs, diagnosis and full runs,
update that entry with commands, linked evidence, results, verdict, failure,
learning and next step. Retain failures and revisions. Non-measurement parts
record purpose/validation/learning instead of an invented speed hypothesis.
Mark not-run/deferred/not-applicable evidence and why. Each phase's closing
entry reconciles its parts; it does not replace them. Append official full-run
records to [results/ledger.jsonl](../results/ledger.jsonl), not diagnostic records.

For every experimental implementation milestone, in order:

1. **Gate 1:** `mise run fmt`, `mise run lints`, affected owner tests and
   boundary checks. Credential-free Rust owner tests use the repository nextest
   form through `mise`; use the actual new fully qualified selector. Bifrost
   seams use `mise run test:bifrost:integration:redux`; SDK/server journeys use
   `mise run test:bifrost:journey:oracle` and, where affected,
   `mise run test:bifrost:journey:sdk` / `test:bifrost:integration:server`.
   Use their managed Postgres/server environment. Tests at
   `crates/wyrd/wyrd-testing/tests/bifrost/oracle/` drive real SDK →
   WyrdTestServer + repository Postgres → SDK. Redux seam tests do not replace
   that journey. Changed fork code also runs its owning focused checks.
   Run `check:deps` / `check:tenant-isolation` for affected boundaries;
   generated projections change only if their source contract actually changes.
2. **Gate 2A:** `mise run benchmark:bifrost:clickbench -- --files 1 --runs 3 --verify`.
   Verify all 43 queries. Establish activation through Gate 1 path assertions
   and existing Gate 2A evidence where available. New work capture stays off
   in this unprofiled run.
3. **Gate 2B:** `mise run benchmark:bifrost:clickbench -- --files 5 --runs 3 --verify`;
   separately capture the same candidate/workload with
   `mise run benchmark:bifrost:clickbench -- --files 5 --runs 3 --verify --profile cpu`.
   Verify all 43. Keep unprofiled timings separate from diagnostic timings.
   Compare work in matched five-file diagnostic runs at the same query and
   repetition. Record comparable candidate/control identities, settings and
   workload state. Mark unsupported or older control observations unavailable.
   A 100-file CPU diagnostic replay is separate and only serves a documented
   question that cannot be answered at five-file scale.
   Read CPU captures with the documented `capacity profile` reader through
   `mise exec`, following [benchmark profiling](../../../../benchmarks/README.md#profiling).
4. **Read-only Codex diagnostician:** examine implementation against task,
   plan and approved spec, Gate 1/2 results, work records and CPU profile. Establish real
   activation, ownership, allocation/resource behavior and remaining costs.
   Missing activation or incorrect behavior requires remediation and affected
   rechecks before Gate 3. This is not the end-of-plan task review.
5. **Gate 3:** on a quiet host,
   `mise run benchmark:bifrost:clickbench -- --runs 3 --verify` for the official
   100-file corpus, all 43 queries, three repetitions and full verification.
   Leave the new work capture off in this qualifying run.
   Record correctness and actual cold/hot, storage/load and hypothesis outcome
   against the fixed control, including counterexamples and interactions.
   At each **phase exit**, also run a `32 vCPU / 64 GiB` scaling check
   (`WYRD_CPU_LIMIT=32 WYRD_MEMORY_LIMIT_BYTES=68719476736`) on the same pinned
   candidate to confirm scaling without oversubscription.

The ClickBench task owns `bench:build`, dist binaries and resource limits at
every scale. Do not replace it with debug builds or scripts. Use `--allow-dirty`
only when needed and record the actual Wyrd/fork patch identities. Runs and
builds are sequential on a quiet host. A reused-state run may diagnose queries
but cannot qualify a fresh durable load. Use the existing task's safe state
handling; never overwrite another experiment's state. Read/report records with
their owners, not ad hoc parsers. Relevant authorities are
[benchmark policy](../../../../benchmarks/AGENTS.md),
[commands](../../../../benchmarks/README.md), and
[implementation execution](../../../implementation-execution.md).

Fixed acceptance is REQ-009, including default tuned=no, 9950X/16 effective
CPUs/32 GiB, verified corpus and metadata-inclusive storage accounting. Raw hot
sum/geomean are separate from journey 1's official shifted-ratio score.
Per-query allocations, including Q03, remain hypotheses. A result failing to
improve needs wiring/sizing diagnosis before rejecting the algorithm; a
material redesign or changed contract returns to the maintainer. No JIT,
new persistent layout, engine toggle, benchmark production branch or new
coordination wait is authorized here.

## Mandatory Closeout Gate: Orthogonal Logical-Grouping Parity Record & Dual Independent Signoff

Phase 3 is **NOT complete** until a written **Orthogonal Parity Record** is completed and signed off for all 7 logical groupings below. SQL output parity alone is never sufficient, and **no qualifying benchmark run may occur until independent audits sign off**.

### Required Written Closeout Record (Every Column Must Be `YES`) — Signed Off on `e5dfb5c26`

| # | Logical Grouping | Bifrost Owner | Comparison Reference Owner | Algorithm | Execution | Memory | Tests | Reviewer 1 (Codex `gpt-6.1-sol` medium, Parity) | Reviewer 2 (Codex `gpt-6.1-sol` medium, Adversarial) |
|---|---|---|---|---|---|---|---|---|---|
| 1 | Scan Decode & Lane Publication | `vortex-fastlanes`, `oracle/fused/scan.rs`, `oracle/fused/aggregate/update.rs`, `oracle/fused/distinct_exec.rs` | Reference scan/lane decoder | YES | YES | YES | YES | PASS (0 P0, 0 P1) | PASS (0 P0, 0 P1) |
| 2 | Work Claiming & Parallel Scheduling | `oracle/vortex_engine/morsel.rs`, `oracle/fused/top_k_scan.rs`, `oracle/fused/unordered_limit_exec.rs` | Reference claim/width/walk driver | YES | YES | YES | YES | PASS (0 P0, 0 P1) | PASS (0 P0, 0 P1) |
| 3 | Key Identity, String Reps & Dict Fronts | `oracle/fused/keys/`, `oracle/fused/dictionary/` | Reference dict/code-front/rep layer | YES | YES | YES | YES | PASS (0 P0, 0 P1) | PASS (0 P0, 0 P1) |
| 4 | Hash Table, Probing & Local Pre-Agg / Prefilter | `oracle/fused/keys/mod.rs`, `oracle/fused/distinct.rs`, `oracle/fused/admission.rs`, `oracle/fused/two_pass_exec.rs` | Reference table/bypass/prefilter layer | YES | YES | YES | YES | PASS (0 P0, 0 P1) | PASS (0 P0, 0 P1) |
| 5 | Parallel Merge, Owner Regions & Bounded Top-K | `oracle/fused/grouped_exec.rs`, `oracle/fused/merge/`, `oracle/fused/two_pass_exec.rs`, `oracle/fused/top_k.rs` | Reference merge/section/top-k layer | YES | YES | YES | YES | PASS (0 P0, 0 P1) | PASS (0 P0, 0 P1) |
| 6 | Memory Governance, Pre-Admission & Lifecycle | `oracle/fused/memory.rs`, `FusedReservation`, `RetainedBatchStream`, `oracle/fused/contract_tests.rs` | Reference memory-grant/lifecycle layer | YES | YES | YES | YES | PASS (0 P0, 0 P1) | PASS (0 P0, 0 P1) |
| 7 | Late Materialization & Phase-4 Cache Seam | `oracle/fused/top_k_scan.rs` (Phase-2 gather), `oracle/fused/unordered_limit_exec.rs`, `storage/file_cache.rs` (Phase-3 boundary) | Reference fetch-site / cache boundary | YES | YES | YES | YES | PASS (0 P0, 0 P1) | PASS (0 P0, 0 P1) |

### Hard Closeout Rules (Task 003)

1. **All `YES` across all 4 dimensions:** Every grouping must score `YES` on **Algorithm**, **Execution**, **Memory**, and **Tests** (non-cheatable proofs via `oracle/fused/test_support.rs`: live barrier overlap, live in-flight cancel/error 0-settlement with park gates kept closed, boundary-OOM pre-admission, worker-scoped allocator-level zero-alloc hot-path proof, and exact zero-work / zero-copy / zero-fallback counters).
2. **Shared Enforcement Foundation & Exhaustive Operator Registration (Required Before Phase 3 Closeout):**
   - **Compile-Time Single-Owner Types:** Lock production invariants in shared types: `#[cfg(test)]`-gate unreserved `MorselScheduler::new`, centralize one shared `estimate_flat_tag_table_bytes` helper matching `ceil(n * 4 / 3)`, add compile-time `const _: () = assert!(...)` proving radix/subdivision hash-bit slices never overlap `FlatTagTable` H1 (`0..16`) or H2 (`57..64`), and provide one shared `RetainedBatchStream` wrapper in `oracle/fused/memory.rs` used by every fused operator so output reservation retention is enforced by construction.
   - **Parametric `FusedOperatorContract` Harness (`oracle/fused/test_support.rs`):** Register every fused `ExecutionPlan` (`FusedScalarAggregateExec`, `FusedDictGroupExec`, `FusedDistinctRidersExec`, `FusedTwoPassGroupExec`, `VortexTopKScanExec`, `FusedUnorderedLimitExec`) into one shared parametric conformance suite proving: (a) stepped OOM boundary sweep from `0` to peak (`ResourcesExhausted`, `peak <= limit`, `0` settlement), (b) active-stream-drop cancellation at a live `Barrier` with I/O gates kept closed and no external parent cancel (`current_active == 0`, `reserved == 0`), (c) live output-batch reservation retention until next poll / EOF / drop, and (d) worker-scoped allocator instrumentation around every exercised worker hot loop, aggregated across all spawned workers, plus a self-test proving that an injected worker-thread allocation fails the assertion.
3. **Mandatory Pre-Review Mechanical Sibling-Sweep (Zero-Hit Gate Before Review):** Before launching any closeout review round, run an automated cross-operator sweep across all of `oracle/fused/` and `oracle/vortex_engine/` proving **0 remaining instances** of:
   - Unreserved `MorselScheduler::new` or un-admitted scheduling/seed vectors in production paths
   - Hardcoded worker, thread, or owner concurrency caps (`MAX_THREADS`, `.clamp(1, N)`, `.min(N)` on parallelism)
   - Hash-table byte estimators diverging from `FlatTagTable::with_capacity` (`ceil(n * 4 / 3)`) or `StringArena` slab rounding
   - Radix/subdivision hash-bit slices overlapping `FlatTagTable` H1 (`0..16`) or H2 (`57..64`)
   - `JoinSet`s missing shared `CancelOnDropGuard` / `abort_and_drain_join_set` or active-stream-drop tests with park gates kept closed
   - Emitted `RecordBatch` streams dropping output `FusedReservation` before next poll or stream drop
   - Retired duplicate operators or red `--lib` tests
4. **Dual Independent Two-Lens Reviewer Consensus (14 Independent Reviews Total):** **2 independent read-only reviewers** must audit each of the 7 logical groupings separately using two distinct lenses and **agree (`PASS`, 0 P0, 0 P1, all 4 columns `YES`)** before Phase 3 closes:
   - **Reviewer A (Parity Lens):** Audits algorithm, execution flow, memory layout, and test coverage against the target reference mechanics.
   - **Reviewer B (Adversarial Invariant & Mutation-Cheatability Lens):** Audits cross-operator invariants (consuming the mechanical sweep output) and verifies that reverting any guarded invariant actually breaks its regression test.
5. **Code Quality:** All code must be clean, maintainable, well-structured, idiomatic Rust following repository best practices (`mise run fmt`, clippy `-D warnings`, full rustdoc, zero hacks).
6. **Scope Boundary:** This parity record adds to, and never replaces, the phase exit above: Phase 1–2 prerequisite acceptance, the Stage 1 qualification matrix, the `32 vCPU / 64 GiB` scaling run, comparison against `c7c693caa2` with recorded fork identities, matched diagnostic controls with independent milestone diagnosis, a maintainer decision after any target miss and the maintainer's end-of-phase `$wyrd-task-review` approval. Warm caching, metadata short-circuiting, REQ-009's intermediate targets and 43-query side-by-side reference profiling belong to Task 004.

### Grouped distinct merge follow-up

The working tree based on `b65b4b28c` covers groups 5 and 6 above. The original
27-test selection passed before the change. The expanded
`runtime_partition_distinct_owner_fold_100m_rows` first exposed a 48-byte plan
for a 24-byte string-group stream. The final run verified 100 million consumed
rows (320,000 varied rows plus 99,680,000 hot-group duplicates), one visit per
retained pair, concurrent typed and dictionary table charges, and zero working
bytes after completion, refusal and active cancellation. It also verified a
single scratch construction across recursive group splits, zero refused string
copies and one successful copy, and multiple dictionary leaves feeding a
width-one LIMIT 1 heap over 8,192 groups. The grant matched the available
working share. No PostgreSQL, Scribe, object storage or Vault waits changed.

Formatting and strict Clippy passed. The requested selection passed 27/27 and
the remaining distinct tests passed 43/43. The renamed grouped fold test also
passed alone. These checks cover the local remediation only.

```sh
mise run fmt
mise exec -- cargo clippy --locked -p vala-bifrost-redux --all-features --all-targets -- -D warnings
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib --no-tests=fail -E 'test(=oracle::fused::distinct::tests::runtime_partition_distinct_owner_fold_100m_rows) | test(=oracle::fused::contract_tests::fused_operator_contract_work_budgets) | test(=oracle::fused::cost_contracts::cost_contract_distinct_merge_131k_groups_bounded_reservations_and_allocs) | test(/^oracle::fused::merge::/) | test(/^oracle::memory::/) | test(/^oracle::hash_partition::/)'
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib --no-tests=fail -E 'test(/^oracle::fused::distinct::/) and not test(=oracle::fused::distinct::tests::runtime_partition_distinct_owner_fold_100m_rows)'
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib --no-tests=fail -E 'test(=oracle::fused::distinct::grouped_fold_tests::grouped_distinct_single_hash_sparse_batch_fold_budget)'
```

### Output construction admission (REQ-004, P1-16)

Against the staged candidate on `b65b4b28c`, the three new regressions failed
before the fix. The plain builder retained 16,384 bytes, locked selection reached
the key gather, and compressed output entered the decoder on a destination-only
grant. The unstaged fix passed all seven selected debug tests, formatting and
strict Clippy. No external waits changed.

- `plain_output_sizes_payload_before_append` verifies an 8,193-byte payload
  capacity under a 9 KiB grant and refusal before construction on a smaller grant.
- `locked_output_refuses_before_numeric_gather` verifies refusal before reading
  selected keys and successful decoding of 1,024 UInt32 keys with native scratch.
- `compressed_output_refuses_before_decode` verifies refusal at 9 KiB and
  success at 17 KiB with simultaneous scratch and destination backing.

All three assert typed exhaustion and zero outstanding bytes. The format and
Clippy commands above were unchanged. The focused selector was

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/vortex_engine::output::|vortex_engine::unordered_limit::|variable_width_output_refuses_before_decode|sliced_output_retains_one_backing_charge|composite_views_refuse_before_build|locked_output_refuses_before_selection/)'
```

### Runtime partition memory follow-up (REQ-004)

Unstaged changes over the index at `b65b4b28c`. No PostgreSQL, Scribe,
object storage or Vault waits changed.

- P1-37. `nested_row_bytes_count_admits_before_decode` reached construction
  with 4 KiB before the fix. It now checks refusal at 4 and 96 KiB before
  decoding and a 64 KiB List<Utf8> key with COUNT(*) at 512 KiB.
- P2-05. `grouped_grant_keeps_only_populated_columns_and_staging` found
  163,840 extra bytes in the first case. It checks exact grant-time backing
  at 2,048 partitions for integer, general and dictionary groups.
- P2-06. `consumed_block_lists_release_only_their_own_capacity` found 96
  excess bytes after the first list dropped. It checks spare and grown lists,
  peer payload retention and settlement across typed and dictionary routes.
- P2-07. `global_partial_consolidates_after_worker_grant_retires` checks the
  exact live bytes at output admission and verifies that a retained grant
  would exceed the pool during consolidation. The first fixture failed at
  worker growth with 1,458.8 KiB available for a 1,536 KiB replacement.
  The corrected budget allows that overlap. The initial failure did not
  establish a pre-fix failure at consolidation, so test-first proof for
  this finding is incomplete.
- P2-08. `wide_empty_string_scatter_transfers_only_live_backing` measured
  16,405 excess bytes before the fix. It checks scratch, assembled SUM
  blocks, a 512-byte merge grant and zero settlement at 2,048 partitions.

Formatting and strict Clippy passed with the commands above. The requested
debug selection passed 60/60, including all five regressions.

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/vortex_engine::output::|vortex_engine::ingest::worker::|vortex_engine::merge::|fused::distinct::owner_region_distinct_tests::|runtime_partition_distinct_owner_fold/)'
```
