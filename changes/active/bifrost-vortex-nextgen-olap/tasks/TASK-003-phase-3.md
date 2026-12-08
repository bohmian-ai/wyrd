---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-nextgen-olap
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-007, REQ-008, REQ-009, REQ-010]
depends_on: []
parent_task:
remediates: []
---

# Phase 3 — Prepared execution through real Oracle consumers

This is the single implementation task/plan for phase 3. Its parts are ordered
journeys and experiments, not separate tasks. Contract: [approved revision 2](../spec.md).
Approach: [phase-3 design](../design/phase-3-plan-proposal.md) §§3.1–3.5 and
[competitor-grounded decisions](../design/competitor-grounded-conflicts.md).

## Entry, outcome and ownership

`depends_on` lists predecessor tasks in this new three-task packet; it is empty
for phase 3 because phase 1–2 remediation belongs to the existing packet.
That external prerequisite remains mandatory: enter after accepted phases 1–2
remediation, including its per-statement source
snapshot and distributed captures, not merely landed code. Use the current
[remediation packet](../review/phase1-2-decision-complete-remediation/phase1-2-R2-complete-remediation.md)
and accepted amendments/evidence; this task does not close that work. Freeze
the actual remediated Wyrd/Vortex/DataFusion revisions and patches as control.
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
`oracle/follower.rs` fusion and applicable codec/state consumers. Retire that
responsibility's old callers with it; distinct unreplaced capabilities can
remain temporarily. No second source reader, scheduler, SQL/expression engine,
JIT, persisted-layout rewrite, benchmark branch or caller engine switch.
Representation kernels stay in Vortex; SQL eligibility/aggregate semantics
stay at the Bifrost–DataFusion boundary. Reuse leader algorithms with their
proof conditions; pgrust is clean-room algorithm precedent, not copied AGPL
source. Update the owning architecture's experiment scope as required by
REQ-007 before affected implementation; do not broaden production adoption.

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
tile allocation is the expected gap, not an invented wrong SQL result. New
capability-only checks may record TDD NOT_APPLICABLE.

### 3. A caller groups strings without processing full values per row

REQ-003, REQ-004, REQ-007, REQ-008. From journey 2's prepared source and actual
FlatDict owners, selected slice-local codes drive front-light counts/touched
values, then live-code countwalk transforms and eligible deferred MIN.
DataFusion consumes exact merged aggregate states and materializes needed
result strings. Merge cross-file values by hash plus exact bytes; local codes
are not global identities. Counter widths cover their actual scope. Preserve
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

### 5. A caller gets exact grouped Top-K through restricted two-pass admission

REQ-003, REQ-004, REQ-007, REQ-008. Journey 2's ordinary exact aggregate and all
selected pinned files/partitions supply a scalar first pass. For the approved
count-descending domain, its key belongs to the final group key; relevant
secondary singleton ordering follows that key. With N including OFFSET, retain
all repeated scalar keys plus enough singleton keys in the applicable tie order,
conservatively admit NULL, and aggregate **all** rows of admitted groups. Write
the adapted proof before enabling elimination. Estimates choose profitability,
never candidate correctness. HAVING/errors/order/aggregate shapes without the
proof use ordinary aggregation before elimination.

The SDK caller requests composite grouped Top-K over adversarial splitting,
all-singleton input, boundary ties, secondary order, NULLs, filters, OFFSET and
cross-file/partition counts. Expected output is a SQL-permitted exact result;
no possible winner is lost. Focused admission-owner tests prove candidate
supersets and decline conditions; real-file and tier-1 local/follower journeys
prove the second pass consumes the same selection and complete contributions.
Cancellation/pressure settle retained first-pass state. Expected gap: missing
proven replacement activation or a demonstrated admission defect; ordinary
fallback for all eligible cases does not deliver the optimization.

### 6. A caller receives the right ordered rows and complete limited groups

REQ-003, REQ-004, REQ-007, REQ-008. Actual sort-prefix/minmax evidence and
selected row locators from the prepared source feed pruning/boundary search,
ZoneWalk/Top-K and late payload gathers; dictionary ordering uses journey 3's
actual owner. Prove remaining bounds exclude every better row, including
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
responsibilities retired and explicit experiment verdicts. REQ-009's global
intermediate check belongs after phase 4; phase 3 invents no extra numeric gate.
Close its experiment entry and provide the immutable candidate/task evidence
to the maintainer for their `$wyrd-task-review` with Codex at this plan's end.
This is separate from pre-Gate-3 diagnosis. No automatic implementation review,
commit, push or next-phase execution is authorized by planning.

## Shared execution protocol


This section applies to all tasks in the three phase plans. Each task's
ordered scenario list is also its live evidence record: add assertion locations,
actual focused commands, expected/observed RED, GREEN and limitations there.
Record actual new test selectors before RED; do not invent historical failures.
For new capabilities or static work use `NOT_APPLICABLE` where appropriate.
Existing correct behavior needs proof, not churn to manufacture RED.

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
   Verify all 43 queries and establish actual activation of the delivered path.
3. **Gate 2B:** `mise run benchmark:bifrost:clickbench -- --files 5 --runs 3 --verify`;
   separately capture the same candidate/workload with
   `mise run benchmark:bifrost:clickbench -- --files 5 --runs 3 --verify --profile cpu`.
   Verify all 43. Keep unprofiled timings separate from diagnostic timings.
   Read CPU captures with the documented `capacity profile` reader through
   `mise exec`, following [benchmark profiling](../../../../benchmarks/README.md#profiling).
4. **Read-only Codex diagnostician:** examine implementation against task,
   plan and approved spec, Gate 1/2 results and CPU profile. Establish real
   activation, ownership, allocation/resource behavior and remaining costs.
   Missing activation or incorrect behavior requires remediation and affected
   rechecks before Gate 3. This is not the end-of-plan task review.
5. **Gate 3:** on a quiet host,
   `mise run benchmark:bifrost:clickbench -- --runs 3 --verify` for the official
   100-file corpus, all 43 queries, three repetitions and full verification.
   Record correctness and actual cold/hot, storage/load and hypothesis outcome
   against the fixed control, including counterexamples and interactions.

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

