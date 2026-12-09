---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-nextgen-olap
spec_revision: 4
requirements: [REQ-001, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011]
depends_on: [TASK-004]
parent_task:
remediates: []
---

# Phase 5 — Retire the old engine, qualify and preserve the experiment

This is the single implementation task/plan for phase 5. Contract:
[revision 4, pending approval](../spec.md). Approach:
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
and compilation prove directory/caller closure. Trace the persisted data paths
through Scribe, BulkIngest, Forge and Oracle to verify that the final candidate
uses Vortex at each owner. Resolve any remaining active Parquet path against
REQ-007 before claiming qualification. Existing real-file seams and
tier-1 SDK/Oracle local/warm/follower journeys prove behavior. Keep necessary
regression tests at the actual owner. Do not add deletion-count unit tests or
manufacture failing SQL solely to obtain RED. Record verification-only or
NOT_APPLICABLE for already-correct/static behavior; genuinely changed existing
behavior follows test-first discipline. Zero LOC is not performance proof.

**Required acceptance 5.1**

Before removal, record the exact accepted Phase 3–4 selectors to replay
as part of this journey. Include prepared scalar cold/warm rebind, remote
Oracle Partial→Final, dictionary and distinct riders, two-pass eligibility
and split-worker decline, ordered payloads, interrupted condition reuse,
mixed metadata/scan, and delete-file refusal. Reuse the accepted fixtures
and exact assertions. Assert selection of every mandatory case. Before
removal, also name the accepted owner tests and exact focused commands for
old-edition decoding, field-ID/Variant results, permission refusal, the
streaming terminal contract and generic fallback. Record the assertions
relied on for each, including the older file's expected rows, the expected
adapted field values, the denied caller's error and absence of rows, the
single terminal after a partial stream, and the general plan's exact
results. Re-execute those assertions on the pinned final Wyrd and fork
candidate and attach positive selected-case evidence inline. If an existing
test does not exercise the named boundary, pin the missing focused assertion
before removing its legacy owner. For persisted-plus-live rebinding, use
current and supported older
Vortex editions with one persisted marker each, plus one live marker under
the pinned source contract. Use marker IDs 101 and 202 for the persisted objects and 303 for the live
source. Require exactly [101, 202, 303] in ID order. Advance the live source
or cut with marker 404, repeat identical SQL, assert actual template reuse,
and require exactly [101, 202, 303, 404]. Assert
the physical sources and distinguish local, Scribe and actual remote Oracle
paths where the accepted cases require them. Use source and compile evidence
for legacy-graph closure.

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

**Required acceptance 5.2**

Open the durable handoff without relying on the active packet. Resolve the
official run ledger, exact candidate/control identity, supported reader
command, and artifacts for at least one retained and one rejected or failed
experiment where such an attempt exists. Validate every required durable link
under that same constraint. Plain document and link inspection is the proof.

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
`mise run verify:bifrost` and complete current L1 sweeps on the final Vortex candidate:

```sh
mise run benchmark:l1:bifrost-reads -- --list-cases
mise run benchmark:l1:bifrost-writes -- --list-cases
mise run benchmark:l1:bifrost-reads
mise run benchmark:l1:bifrost-writes
```

Discover current coverage; do not substitute historical labels or favorable
subsets. Run sequentially on a quiet host via owner tasks, with the candidate,
forks and dirty patch identities recorded. Confirm actual physical format with
the existing writer/reader and published-object evidence. Show the write
sweep creates Vortex objects and the read sweep consumes persisted Vortex
objects. Record that evidence alongside each relevant case or shared fixture.
REQ-011. Before either sweep, assign the exact routine cases or shared fixtures to
the physical-format proof and identify intentionally live-only cases.
Bind the record to the exact final Wyrd/fork candidate and build. For
each applicable case or shared fixture, link its saved L1 case record to
the owning physical-format evidence. For writes, link the published
Iceberg data-file record for the case's input to the Vortex writer or
format verification evidence for that same object identity. For reads,
link the query-correlated decoder evidence to the consumed persisted
Vortex object and the case's query execution. Name the actual supported
artifact and the assertion it establishes. If the evidence cannot bind
the case to the observed storage work, leave that case's format proof
open. An extension, a
warehouse containing Vortex, or a VALID result alone cannot establish it.
Keep the evidence scoped to Bifrost publication and serving paths. The
ClickBench input and its independent reference verifier can read Parquet.
Reuse the accepted phase 3–4 work assertions in the retirement replay and
keep new query work capture off for final qualifying timings.
Keep full saved summary tables and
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
