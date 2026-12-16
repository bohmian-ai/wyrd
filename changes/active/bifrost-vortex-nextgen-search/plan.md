# Bifrost search implementation plan

[Approved specification](spec.md) · `SPEC-bifrost-vortex-search-engine` revision 3 · [Finalized design](design/notes.md)

Start here to track delivery. [Revision 3](spec.md) defines the behavior.
[Design notes](design/notes.md) explain the approach. Each task owns its
scenarios, commands and evidence. Research provides background only.

## Next action

[TASK-003](tasks/TASK-003-a2.md) passed [Candidate Review 3](review/a2-candidate-03/verdict.md)
and the integrated Tasks 001–003 alignment review closed all findings (`F1–F7`,
fuzzy DP banding, `R1–R2`) with verdict `ALIGNED` at `8d3176eaa6`. Next
independent work is [TASK-004](tasks/TASK-004-l1.md) case 1 using its reviewed
test. Case 2 requires E1, the query map and its own acceptance review.
[Gate G](#phase-2--integration-prerequisite-g) remains open. Production
integration and benchmark execution are outside this step.

The maintainer confirmed that [TASK-001](tasks/TASK-001-e1.md) and
[TASK-002](tasks/TASK-002-a1.md) passed implementation review. Their task
records identify the code available here. The [acceptance review](review/phase-1-acceptance-03/verdict.md)
records the original test decisions separately.

## Component verification

At `8d3176eaa6`, `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|variant::history)::/)'`
passed all 87 selected tests (E1 text, A1 history, A2 span candidates, and
alignment regressions F1–F7 / R1–R2 / banded fuzzy DP). Earlier at `14178306f`,
nextest run `e27470ff-9fc8-4fdb-8d42-954f7becbcd2` passed 54 tests (26 text, 28
history). These checks cover in-memory components only and do not authorize
production integration or replace historical review evidence.

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|variant::history)::/)'
```

## Resume in a new session

1. Read this register, [REQ-016](spec.md#req-016--independent-components-and-integration)
   and the [ownership boundaries](design/notes.md#early-ownership-and-exclusions).
   Confirm the approved revision and inspect the current branch, dirty files
   and existing task and review records before selecting work.
2. Check that the actual predecessor outputs exist on the working base.
   The maintainer's confirmation closes E1 and A1. Their listed commits
   identify available source, not the exact historical review subjects.
   Missing copies of those reports do not reopen either task. For new
   work, link the tested revision and verdict before marking it complete.
3. For each unfinished row whose inputs are available, plan only the missing
   scope. Continue existing tasks at their recorded review or implementation
   step. Never regenerate completed work. A phase heading does not impose
   an additional dependency.
4. **When OLAP lands**, check G below. Once E1 and G are complete,
   plan E2 and E3 together against the merged base. A1, A2 and L1 do
   not block them. If G is open,
   record the missing evidence and finish any eligible independent work.
   Do not infer integration readiness from a merge or a ClickBench time.
5. Update this file whenever a task is proposed, reviewed, blocked or
   completed. Replace the opening next action and the affected status.
   Link the task, acceptance decision, candidate review and tested revision
   in the evidence column as they become available. Keep detailed results
   in their original records. Record the exact missing input for a blocker.

## Workstream register

The numbers in the REQ column reference [specification obligations](spec.md).
A dash in the evidence column means no task or review has been recorded.
Planning eligibility never grants implementation approval.

### Phase 1 — Independent components

| ID | Status | Inputs and work to plan | Completion evidence | REQ | Task and evidence |
|---|---|---|---|---|---|
| E1 | Complete · `8d3176eaa6` | Build the shared [analyzer](design/tokenization.md), exact matcher, in-memory postings and BM25 over supplied statistics in Bifrost `vortex/text`. | Real log and custom batches agree on positions, source offsets, matches and scores. Detect corrupt positions, bounded work and release on refusal. | 002, 003, 005, 012, 016 | [TASK-001](tasks/TASK-001-e1.md) · [acceptance](review/phase-1-acceptance-03/verdict.md) |
| A1 | Complete · `75262d687c` | Consume canonical span batches from trace projection and bulk input. Extract typed parts, encode local prefixes and reconstruct original evidence beside Variant. | Verify shared AB references, branch and retry provenance, byte-exact strings, typed values, grant boundaries and canonical fallback. | 016, 018 | [TASK-002](tasks/TASK-002-a1.md) · [acceptance](review/phase-1-acceptance-03/verdict.md) |
| A2 | Complete · `75262d687c` | Feed actual occurrences into E1. Use supplied authorized field statistics and reduce to local span candidates. | Compare split and unsplit reduction, changed rarity, role and tool exclusions, provenance and zero filter scoring. Leave global statistics and limits to Oracle. | 005, 016, 017, 018 | [TASK-003](tasks/TASK-003-a2.md) · [acceptance](review/a2-acceptance-02/verdict.md) · [candidate PASS](review/a2-candidate-03/verdict.md) |
| L1 | Case 1 ACCEPTANCE_READY, case 2 held | Map all 92 pinned SearchBench queries once. Label independent expected answers, including Q13, Q24 and time endpoints. | Reconcile every operand, projection, ordering, limit and comparison rule. Check E1 selections and structured-only exceptions. Preserve full SQL verification for L2. | 003, 016, 020 | [TASK-004](tasks/TASK-004-l1.md) · [acceptance](review/phase-1-acceptance-03/verdict.md) |

Coordinate shared declarations
and dependency edits through a single integrator. No phase 1 task changes
Oracle sessions, query execution, persistent layouts, shared writers, public
surfaces or Forge. Carry component proofs forward to real callers.

### Phase 2 — Integration prerequisite G

**Status: open.** Record links and exact revisions beside each item as it
clears. Obtain explicit benchmark authorization before any merged-base
rerun. Use existing valid evidence when it covers that exact base.

- [ ] Confirm [OLAP phase 5 exit](../bifrost-vortex-nextgen-olap/tasks/TASK-005-phase-5.md).
  Preserve the reviewed completion evidence if the active OLAP packet moves.
- [ ] Identify the common OLAP, verdict and citation base and resolved Vortex
  revision. Repeat all 43 verified results and all five final [OLAP REQ-009
  bounds](../bifrost-vortex-nextgen-olap/spec.md) there.
- [ ] On that base verify the one-invocation verdict transformation, original
  PDF page citation across restart and restricted mount exclusions in REQ-016.
- [ ] Reconcile the [approval boundary](spec.md#approval-boundary) and
  [design constraints](design/notes.md#standards-and-handoff) with current
  authority. Confirm edition availability, policy, reader rollout, physical
  recovery, public and peer contracts and wait boundaries. Return a taken
  edition ID or changed material boundary for approval before proceeding.

### Phase 3 — Shared production engine

| ID | Status | Inputs and work to plan | Completion evidence | REQ | Task and evidence |
|---|---|---|---|---|---|
| E2 | Deferred | G + E1. Bind exact predicates and scoring through authorized Oracle planning and worker execution over live, hot and published data. | Real parameterized log and custom SQL, mixed data, denied sources, global statistics, cancellation and warm wait audit. | 001–006, 012, 015, 016 | — |
| E3 | Deferred | G + E1. Integrate policy, edition, shared Scribe/bulk/Forge writer, reader, pushdown and historical reindex. Coordinate common registration with E2. | Close with E2 parity, covered counts without body reads, mixed fallback, corruption, reindex replay, fencing and recovery. | 008–013, 015, 016 | — |
| E4 | Deferred | E2 + E3. Deliver distributed ranking, winner retrieval and typed discovery on logs and custom fields. | All public journeys, authorized score parity, ties, fair grouping, bounded excerpts, revocation and terminal failure. | 001, 004–007, 012, 013, 015 | — |

E2 and E3 may start together. E3 needs E2 for integrated closure. E4
delivers the shared path that Artifact search can consume independently.
Artifact implementation and citation ownership remain outside this packet.

### Phase 4 — Log and agent integration

| ID | Status | Inputs and work to plan | Completion evidence | REQ | Task and evidence |
|---|---|---|---|---|---|
| T1 | Deferred | G + E3. Use the file lifecycle for exact binary trace and reverse-link lookup. May overlap E4. | Exercise waterfall, detail, hosted verification and linked SDK timeline with exact fallback, coverage and payload probes. | 004, 012, 013, 015, 019 | — |
| L2 | Deferred | E4 + L1. Connect mapped log queries to ordinary Oracle counts, ranking, grouping, recent rows and joins. | Compare complete client results with independent answers. Trace the selected workers and prohibit query-specific production shortcuts. | 003–006, 013, 020 | — |
| A3 | Deferred | E4 + A2. Integrate physical history sharing, content postings, distributed distinct statistics and span discovery through writer, Oracle and Forge. | End-to-end OTLP and bulk round trips, authorized scoring and occurrence parity, index activation, fallback, reconstruction and compaction. | 004–007, 009, 012, 013, 015, 017, 018 | — |

L2 and A3 may proceed concurrently. Serialize changes to common engine
owners. T1 is needed for linked retrieval qualification, not content matching.

### Phase 5 — Qualification gate Q

**Status: deferred.** Each comparison opens independently. Obtain explicit
benchmark authorization before running it. Freeze controls before candidates.
Record the run, tested revisions, matched controls and verdict here.

- [ ] **Engine after E4** — REQ-014. Compare search disabled against the
  merged baseline, indexed versus unindexed publication, indexed versus
  forced exact evaluation and competing traffic. Keep 1M diagnostic work
  distinct from 100M evidence and the full OLAP check.
- [ ] **Logs after L2** — REQ-020. Verify all 92 terminal results on 1B
  logs and report hot and cold rankings separately. Record a missed
  leadership target even if the run itself is valid.
- [ ] **Agent telemetry after A3 + T1** — REQ-021. Verify all nine Exgentic
  shards, separate bulk and OTLP, compare storage controls and evaluate
  the approved throughput, latency and storage limits.

Do not treat provisional calibration figures as approved limits. Revalidate
affected evidence after later edits. Only after all required work and
qualification are accounted for should the maintainer initiate integrated
`$wyrd-change-review`.

## Task handoff

Use [the repository workflow](../../spec-driven-development.md#task-contract)
and [execution rules](../../implementation-execution.md). Under `tasks/`,
record each task's approved revision, mapped obligations, real inputs,
ordered scenarios and observable results. Apply [executable acceptance](../../spec-driven-development.md#executable-acceptance)
per case. Review scenarios for new capabilities and include baseline regression
tests for changes to existing behavior. Only independent `ACCEPTANCE_READY`
releases the covered runtime work to `$wyrd-implement`. Record actual test
selectors and results when the tests exist. Obtain candidate review.
Mark work complete only with a passing review on the tested revision and
links to its evidence. Route findings to the owning task. A material contract
change requires renewed specification approval.
