---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-nextgen-olap
spec_revision: 2
requirements: [REQ-001, REQ-007, REQ-008, REQ-009, REQ-010]
depends_on: [TASK-004]
parent_task:
remediates: []
---

# Phase 5 — Retire the old engine, qualify and preserve the experiment

This is the single implementation task/plan for phase 5. Contract:
[approved revision 2](../spec.md). Approach:
[phase-5 design](../design/phase-5-plan-proposal.md) §§5.1–5.3.

## Entry, outcome and ownership

TASK-004 supplies accepted shared selections, exact metadata contributions and
the passing intermediate stop/go on TASK-003's fused query families. Enter after
its phase-end review/remediation is accepted. Earlier journeys already retire
each replaced responsibility; this task closes the remaining actual consumer
graph, qualifies the integrated candidate and preserves the accumulated record
for a future paper. No new algorithm or layout is introduced in closeout.

Refresh the current caller graph rather than treat historical file/LOC tables
as exhaustive. Existing Oracle planning, cache restoration, execution, follower,
codec, statistics and lifecycle owners keep their responsibilities. Reuse or
relocate correct support and behavioral coverage; removal does not justify
rewriting mature code. Preserve the active packet through normal immutable
change review. Local closeout does not authorize AWS, submission, publishing,
commit/push or automatic completion.

## Ordered journeys and live evidence

Add actual source/assertion locations, commands, RED/GREEN observations and
limitations directly under these entries. Use TASK-003's
[shared protocol](TASK-003-phase-3.md#shared-execution-protocol).

### 1. A caller retains complete query behavior after legacy retirement

REQ-001, REQ-007, REQ-008. Starting with the accepted phase-3/4 candidate and
real current/old-edition files, the tenant SDK caller executes and repeats
representative scalar, grouped, dictionary, distinct-rider and Top-K queries,
including applicable follower Partial→Final plans. Cold planning, warm cached
source rebinding, exec recognition and follower decoding/fusion all reach the
surviving owner. General joins/windows and unsupported forms remain DataFusion.
Nested/Variant, field-ID evolution and persisted-plus-live reads preserve
existing behavior; permissions/non-blocking audit and cancellation/failure
terminal/resource ownership remain intact.

Finish migration of any remaining consumers, then remove
`crates/vala/vala-bifrost-redux/src/oracle/vortex_engine/` entirely. No consumer,
codec or restored plan depends on deleted types. Old-edition readability stays
with Vortex/general DataFusion, not a legacy-engine adapter. Source inspection
and compilation prove directory/caller closure; existing real-file seams and
tier-1 SDK/Oracle local/warm/follower journeys prove behavior. Keep necessary
regression tests at the actual owner. Do not add deletion-count unit tests or
manufacture failing SQL solely to obtain RED. Record verification-only or
NOT_APPLICABLE for already-correct/static behavior; genuinely changed existing
behavior follows test-first discipline. Zero LOC is not performance proof.

### 2. A researcher can trace and reproduce retained and rejected outcomes

REQ-010. Starting from the actual evolving experiment log, official-run ledger,
compact records and Wyrd/fork/workload identities accumulated throughout all
phases, another engineer opens `research/bifrost-vortex-nextgen-olap/`, follows
the method to supported record readers, and identifies what changed, what was
held fixed, what was observed and why an optimization was kept or rejected.
Preserve the curated narrative, ledger and compact reproducibility evidence
there before normal active-packet removal, repairing links. Do not replace
failed attempts with a success-only retrospective or create a new experiment
service. Keep canonical L1 records with `benchmark-records`; identify immutable
records rather than copying them onto the code branch. Large raw captures stay
outside Git under benchmark policy; disclose missing captures and limitations.

The journey's proof is document/source/link inspection: follow at least the
record types actually used, verify identities/commands/verdicts resolve, and
check links remain valid without the active packet. Preserve lasting rationale
needed to interpret results rather than linking only to soon-deleted design
or task files. Keep existing active artifacts present for final review; their
later removal belongs to the normal completion workflow. This is static
curation, so no synthetic runtime test or fake RED is required. Record purpose,
validation, learning and any unavailable evidence in its experiment entry.

## Qualification and experiments

REQ-009 verification follows journey 1; these runs are verification, not extra
user scenarios. Before retirement/qualification/curation parts, update
[experiment-log.md](../experiment-log.md) with the current hypothesis or
non-measurement purpose, planned validation and candidate/control identities.
After tests, mini runs, profile diagnosis, full runs and remediation, update
actual results, failures, verdict, learning and next step; retain all attempts.
Append official full-run records to [results/ledger.jsonl](../results/ledger.jsonl).
Close the phase entry by reconciling its parts, not reconstructing their history.

Run Gate 1, Gate 2A (one file), Gate 2B (five files plus separate CPU profile),
read-only Codex diagnostician against implementation/task/spec and profile,
then Gate 3 (quiet-host dist100M, three repetitions, all43 verification), using
TASK-003's existing-task commands and rules. Final local closeout also owes
`mise run verify:bifrost` and complete current Parquet L1 sweeps:

```sh
mise run benchmark:l1:bifrost-reads -- --list-cases
mise run benchmark:l1:bifrost-writes -- --list-cases
mise run benchmark:l1:bifrost-reads
mise run benchmark:l1:bifrost-writes
```

Discover current coverage; do not substitute historical labels or favorable
subsets. Run sequentially on a quiet host via owner tasks, with the candidate,
forks and dirty patch identities recorded. Keep full saved summary tables and
read through the canonical readers. Follow [benchmark policy](../../../../benchmarks/AGENTS.md):
L1 Comparison is not available because its quantitative comparison reader is
undefined. VALID is protocol/correctness evidence, not proof of speedup or
zero regression. Preserve actual observations/spread and diagnose regressions
without inventing a tolerance or comparison parser. Required language/HTTP/MCP
journey coverage comes through `verify:bifrost`; kernel variants are proved
once at their owner rather than duplicated in every SDK.

The final **fresh-load** Gate-3 record must meet all REQ-009 targets: hot sum
≤1.39 s, raw hot geomean ≤8.7 ms, metadata-inclusive storage root ≤7.0 GiB,
dead data-object bytes 0 B, fresh durable sorted load/publication ≤75 s.
Use 9950X/16 effective CPUs/32 GiB, default tuned=no and the official
100-file/99,997,497-row input; verify all43 in every repetition. Raw hot uses
the smaller successful second/third repetitions; retain both. Reused-state
queries cannot qualify new load time. Distinguish live data from total root
and applicable submission costs. A miss remains unmet acceptance.

Use the phase-3 corrected leaderboard reader for any official-score comparison;
disclose cohort/category/hardware/tuned and same-host ClickHouse baseline. If
the needed baseline is absent, label that comparison unproven. Local targets
remain raw metrics, cross-host scaling remains a projection and no local pass
establishes public #1. Exact unchanged-candidate evidence may be reused across
closeout parts; changes invalidate affected proof and qualification, not all
unrelated history by default. Do not repeat expensive runs for headings.

## Exit

The old tree/callers are gone, required query behavior and full surface checks
pass, final numeric targets and current L1 coverage are established, and the
research record survives eventual packet cleanup. Provide the immutable
candidate and inline scenario/gate evidence for the maintainer's
`$wyrd-task-review` with Codex at this plan's end. That review is separate from
the pre-Gate-3 diagnostician. Do not launch final change review/completion
automatically. Agent execution ends at local closeout; AWS E5/public ranking
proof remains manual maintainer work.
