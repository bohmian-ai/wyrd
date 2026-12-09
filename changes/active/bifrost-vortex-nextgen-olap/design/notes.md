# Bifrost Vortex: phases 3–5 design

Status: finalized

Finalized at the maintainer's request on 2026-12-08. The resulting
[specification](../spec.md) revision 4 records Vortex-only storage and the
agreed query work diagnostics. The revised specification text is draft.

## Problem

The maintainer reports repeated implementation shortcuts during phases 1–2
remediation. The structural plan is the selected roadmap and supersedes its
older alternatives, but its remaining phases combine hypotheses, private API
sketches and acceptance promises without the versioned Wyrd spec/task handoff.
This design investigates the missing contracts; it does not establish the
cause of agent behavior or re-review remediation.

## Desired outcome

After phases 1–2 land with their required proof, implementers can follow one
plan per remaining phase, preserve Wyrd behavior through the real query path,
and evaluate progress toward the structural plan's ClickBench targets.
Hypotheses, results, failures and lessons remain reproducible evidence for a
future paper. Local performance targets do not establish a public rank.

## Constraints and non-goals

- Preserve the structural roadmap: DataFusion and Vortex stay; prepared tile
  execution, selection caches and metadata answers precede legacy retirement.
- Preserve Wyrd ownership, resource, tenant, source-authority, durability,
  old-edition, distributed and terminal-stream contracts.
- Assume remediation succeeds for sequencing; do not claim it has succeeded.
- Research and design documents only. No production edits, benchmark runs,
  fork mutations, commits, automatic reviews or AWS activity.
- Existing working-tree changes and experiment history belong to their current
  owners and are not rewritten by this design.

## Implementation flow

Keep one shared behavioral contract and one plan for each remaining phase:

- [Specification](../spec.md): observable behavior, expensive
  boundaries, local acceptance and research custody.
- [Phase 3 plan proposal](phase-3-plan-proposal.md): prepared scalar execution,
  dictionary work, exact distinct/riders, proven candidate admission, and
  sorted/late-materialized selection, each through its actual consumers.
- [Phase 4 plan proposal](phase-4-plan-proposal.md): dictionary-expression
  reuse, exact row selections, and typed metadata/scan composition.
- [Phase 5 plan proposal](phase-5-plan-proposal.md): close remaining callers,
  delete the old engine, qualify the local system, preserve paper evidence.

The phase documents remain design supplements, not ready execution plans or
tasks. Create the individual phase plans only after spec approval. The
structural plan remains the selected roadmap; the approved spec will own the
remaining-phase behavior and agreed corrections to companion wording. Existing
phase 1–2 remediation is not retroactively rewritten or accepted by this design.

The connected flow is SDK query → current authority/cut/live-source selection
→ DataFusion typed planning → eligible fused persisted scan → phase 1–2
charged Vortex representations → prepared tiles or proven metadata/selection
→ exact aggregate/Top-K state → existing distributed/final/terminal path.
General DataFusion remains available for unsupported semantics. Cache, reset,
follower and resource consumers change with each delivered capability.

Within each phase, record one principal variable per successive measured
candidate. Separate scientific verdicts from delivery acceptance: a falsified
prediction is useful research but not an implementation PASS. Do not add
production toggles just to obtain ablations; compare identified trees with
the existing runner.

Every phase and each bounded plan part updates the existing `experiment-log.md`
before implementation/testing with its current hypothesis, expected outcome
and planned test, then after execution with commands/evidence, actual results,
verdict, failures, learning and next step. Record revised hypotheses and retain
failed attempts. Mark unrun/deferred/not-applicable evidence honestly. Parts
without performance measurement record their purpose and validation instead
of inventing metrics. Official measured runs also append `results/ledger.jsonl`.
This upkeep belongs to each part's completion, not only phase-5 closeout.

## Evidence and rationale

[Research and source references](research-phases-3-5.md) distinguish inspected
facts, inferences and proposed corrections. Key findings: integer AVG uses
floating state in the inspected DataFusion source; dictionary Top-K needs
occurrence/selection semantics; candidate pruning needs a global tie proof;
the retirement inventory omits current files; warm plan restoration recognizes
concrete old-engine types; local and official leaderboard scoring differ.

[Competitor-grounded conflict recommendations](competitor-grounded-conflicts.md)
add direct, pinned reference columnar engine/ClickHouse source evidence. They refine the earlier
blanket AVG fallback into an exactness-gated sum/count path and establish
the reference columnar engine's full condition cache and restricted two-pass rules as concrete reuse
baselines. The maintainer accepted these recommendations in this conversation;
they are design decisions recorded in the approved spec, not implementation
authorization or approval of a spec revision.

The remediation findings support incomplete producer/consumer contracts as a
contributor to shortcuts, not a proven sole cause. The proposed plans address
that by requiring the real predecessor output to reach its real consumer.
No benchmarks, runtime tests or new performance results were produced.

## Decisions and alternatives

The maintainer selected the structural plan as the roadmap, requested one plan
per phase after spec approval, accepted the competitor-grounded recommendations
and fusion/phase boundaries, and requires a continuing experiment record.

Confirmed in this conversation: keep the structural plan's local thresholds
for phases 3–5; prove #1 later through the maintainer's manual AWS run. Thus
final local acceptance remains ≤1.39 s hot sum, ≤8.7 ms raw hot geomean,
≤7.0 GiB total under the runner's storage-root accounting, ≤75 s durable
sorted load, all 43 queries verified, preserved Wyrd behavior and legacy-tree
removal. Intermediate ≤2.00 s/≤14.0 ms is a stop/go decision, not completion.

Confirmed subsequently: leaderboard comparisons must follow official ClickBench
scoring and hot-run selection. Record the reader correction in the eventual
phase 3–5 tasks, before their first official-score comparison; do not fix the
reader now. The present scope remains research, design and proposed planning.

The maintainer additionally directs reuse of reference columnar engine/ClickHouse logic unless a
different implementation is demonstrably better. Carry their eligibility,
visibility, error and memory conditions along with their fast algorithms.
Adapt to Wyrd's existing constraints without claiming the adaptation is faster.

Accepted recommendations: exactness-gated metadata AVG, the reference columnar engine's complete
condition-mask model with separate visibility, its restricted scalar two-pass
rule, proven-order/minmax Top-K and late materialization, dictionary-domain
compute with error-preserving fallback, and centralized semantic eligibility.
Global performance targets remain binding. Per-query allocations are hypotheses,
including Q03's unproven submillisecond allocation; contradictory rounded
speedup claims do not create a second acceptance threshold. Adopt explicit
time allocations for experiment predictions and record misses honestly.

### Fusion, JIT and phase ownership

Fusion remains central to phase 3. A supported pipeline reads prepared encoded
data, decodes a bounded tile or consumes dictionary codes, filters selected
rows and updates aggregate/Top-K state with reusable scratch. It avoids
full-column intermediates and repeated encoding dispatch. These benefits do
not require runtime code generation. A future partial JIT could compile only
supported types/expressions and fall back for others; complete DataFusion SQL
coverage is not a prerequisite, but semantics, type coverage, lifecycle and
maintenance costs still justify deferring it in the selected design.

The existing `vortex_engine` already performs plan fusion. Replacing its name
or reducing LOC does not establish a speedup. The proposed difference is the
real prepared representation, bounded decode, dictionary-code execution,
reduced materialization and repeated-work elimination, proven against the
remediated predecessor rather than inferred from deletion.

| Owner | Responsibility in this design |
|---|---|
| Phase 2 / Vortex writer | Persisted dictionary/code layout, compression wrapper, segment/granule geometry and exact statistics; sorted publication remains at the Bifrost writer owner. This is prerequisite work already implemented but still undergoing phases 1–2 remediation, not a newly accepted baseline. |
| Phase 3 / Vortex | Reuse existing V2 scan pipelines, encoding/expression kernels and IO; extend the prepared/tile capability only where the resolved fork lacks it. No second scan scheduler or encoding framework. |
| Phase 3 / Bifrost–DataFusion integration | Typed fusion eligibility and aggregate/Top-K consumers under existing query authority, resources, reset and distributed contracts. This is a bounded adapter, not another SQL engine. |
| Phase 4 / Bifrost with Vortex integration | Reuse dictionary evaluations and row selections, then consume existing exact statistics through the same fused path. No further persisted-layout rewrite or format edition is planned. |

Phase-4 Vortex changes, where necessary, expose reusable selection/kernel
hooks in the current reader. A missing phase-2 persisted witness is a
predecessor defect to close at its existing owner, not permission to invent
another format, synthetic statistic or phase-4 layout framework. Existing
Vortex scan facilities are inspected before adding any worker/planner machinery.

Evidence: the local Vortex fork's
`vortex-scan/src/execution/pipeline/mod.rs` already owns push pipelines,
selection propagation, shared segment decoding and caller-driven IO;
`plan/builtins/{eval,filter}/execute.rs` own expression/mask stages. Wyrd's
`oracle/vortex_scan.rs` sets `scan_v2 = true`. Current
[Vortex execution docs](https://docs.vortex.dev/developer-guide/internals/execution#block-fusion)
also describe block fusion, but newer upstream documentation is not evidence
that every documented kernel exists in our resolved fork. Phase 3 must reuse
what is actually present and identify the precise missing capability.

Ordinary private choices: helper/type signatures, submodule sizes,
scratch layout, thresholds based on measured costs, reuse/relocation of correct
Wyrd machinery and exact test names. They remain implementation-owned within
the approved constraints. No ~9–11k LOC forecast overrides required behavior.

## Standards conflicts

The structural plan supersedes older plans, not owning architecture or the
repository workflow. [Research](research-phases-3-5.md#conflicts-to-resolve-at-their-owners)
identifies experiment-authorization, stale-object, debug-vs-dist, commit,
profile-reader, runtime-eligibility and evidence-retention conflicts. Preserve
current Wyrd invariants. The owning Bifrost architecture defines Vortex as the sole persisted data-file
format. Retain supported older Vortex editions, existing stale-object behavior
and the existing hot-path boundaries. Migration of existing Parquet warehouses
requires a separate decision.

The maintainer's validation sequence below replaces conflicting gate names
and ordering in the older experimental material for this remaining-phase
program. Existing mise build ownership, `capacity profile`, no unrequested
commits, and repository test discipline continue to apply. Do not introduce
a debug runner or another review workflow to reconcile historical wording.

## Testing and validation

For each experimental implementation milestone:

1. **Gate 1:** format, lints and affected tests, including the correct-tier
   parity/resource/tenant/lifecycle proof.
2. **Gate 2A:** all 43 queries on a one-file mini benchmark with verification.
3. **Gate 2B:** all 43 queries on five files with verification and CPU profile
   evidence; diagnostic profiles are separate from qualifying timings.
4. **Codex diagnostician:** read-only examination of implementation against its
   task/plan and approved spec, using test, mini-benchmark and profile evidence
   to establish correctness and real path activation before the full run.
5. **Gate 3:** quiet-host dist 100M benchmark with three repetitions and result
   verification, recording all measured axes and the experiment verdict.

The existing ClickBench task builds dist binaries for mini runs too. The
sequence controls dataset scale and evidence; it does not change that build
contract. The maintainer runs `$wyrd-task-review` with Codex at the end of
each individual phase plan, separately from the pre-Gate-3 diagnostician.
Neither reviews nor benchmarks are launched by this design/spec authoring.

Final phase-5 closeout retains the structural plan's `verify:bifrost` and full
current L1 read/write sweeps on the final Vortex candidate. Report actual case
coverage, physical format evidence and validity through existing readers. No new numerical L1 regression margin is invented;
VALID alone is not a measured performance improvement.

## Query work diagnostics

The [query work diagnostics proposal](query-work-diagnostics.md) extends the
existing Oracle and capacity owners to prove actual path activation and
compare work on matched diagnostic runs. It specifies capture, disabled
behavior, per-phase assertions and evidence boundaries. The maintainer accepted this addition and its diagnostic/qualification
boundary. Revision 4 and the three phase tasks carry that agreement forward.

## Remaining boundaries

The base phases 3–5 decisions remain settled. The diagnostics proposal is awaiting agreement. The upstream
phase 1–2 coherence design and required acceptance remain prerequisites, not
decisions this design silently settles. AWS cohort/rank evidence is later
manual work and does not change local acceptance.

Preserve the paper's curated log, ledger and compact reproducible artifacts
at `research/bifrost-vortex-nextgen-olap/` before active-packet completion;
canonical L1 records remain with `benchmark-records`. This is evidence custody,
not a new experiment service. Do not relocate existing records during this
specification step.

## Handoff

The finalized base design is recorded in the draft
[SPEC-bifrost-vortex-nextgen-olap revision 4](../spec.md), including the
maintainer’s Vortex-only and query work diagnostics decisions. The maintainer requested exactly one task
per remaining phase:
[phase 3](../tasks/TASK-003-phase-3.md), [phase 4](../tasks/TASK-004-phase-4.md)
and [phase 5](../tasks/TASK-005-phase-5.md). These are the individual phase
plans; their ordered parts are scenarios/experiments within each task.
Requirements stay defined in the spec and evidence is added inline to each
task's scenarios. Implementation starts after accepted phase 1–2 prerequisites
and applicable task authorization; freeze the remediated control before phase 3
and preserve the agreed per-phase/per-part experiment history.

The required independent, read-only spec comprehension pass is complete.
It prompted clarification of minimum optimized families, the restricted
two-pass domain, prerequisite representations and explicit companion-contract
corrections. Rechecking those explanations found no remaining comprehension
gap. This was not an implementation/readiness review or approval.

The independent comprehension pass over approved revision 2 and all three
proposed phase tasks is complete. It clarified external phase 1–2 acceptance
versus intra-packet dependencies and removed a conflicting clean-tree claim
from the phase-5 design supplement. Rechecking those explanations found no
remaining material gap. This is comprehension evidence, not task readiness or
implementation approval.

The separate [distributed persisted-only proof design](distributed-persisted-only-proof.md)
is an existing concurrent supplement for the phase 1–2 coherence decision.
Its proposal remains exploring; this remaining-phase design neither replaces
it nor grants approval to its new coordination boundary.

This planning handoff records the revised spec and updates the three proposed
phase tasks. It does not implement production or reader fixes, change forks, run
experiments, commit, push or initiate implementation review.
