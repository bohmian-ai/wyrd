# TASK-003A verdict: FIX_REQUIRED

Behavioral acceptance: **FIX_REQUIRED**. Five independently validated implementation defects remain within settled revision 8 behavior. No spec clarification is needed. TDD compliance: **VIOLATED**, separately.

## Immutable subject and authority

Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verification-agent-evidence-context-task-003`.
Base: `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5` (approved TASK-003A before implementation).
Candidate: `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`.
Actual cumulative diff: `git diff 2fd4f9c77...036d5cef7`. The caller's checkpoint `5aeeb4563` is intermediate implementation, not the task base.

Original task: `../../tasks/TASK-003A-experiment-storage-queries-table-outputs.md`; contract: `../../spec.md`, approved revision 8, REQ-001–009 within TASK-003A's explicit scope. First review of this successor task; historical TASK-003 verdicts are preserved, and no prior remediation closure is claimed. No convergence assessment applies yet.

Governing references read: root and applicable SQL/docs AGENTS.md; changes/spec-driven-development.md and implementation-execution.md; TESTING.md; agent_docs index/Rust/errors/maintainer-style/agent-surfaces; architecture/wyrd-design.md Experiment and Recording and eventual consistency; architecture/bifrost-design.md Experiment tracking history and connected append/catalog/query boundaries; architecture/wyrd-security-posture.md Tenant and data isolation/Postgres tenant binding. Finalized task-linked design explains approved mechanics without creating additional requirements.

Initial tracked working tree was clean. Candidate HEAD and tracked source remained unchanged. Only new review artifacts were written. No .codegraph directory exists. Navigation is in [review-subject.md](review-subject.md).

## Independent boundary assignments

| Fresh reviewer | Assignment | Report |
|---|---|---|
| behavior-rev | Assigned requirements/scenarios, public consumers, SQL mechanics, assertions/evidence, rules/maintainability and unassigned boundaries | [behavior](task-review-behavior.md) |
| invariant-rev | Shared Run/output lifecycle, batching/delivery/retries, acknowledgements/counts/close, completion/refill and recovery | [invariants](task-review-invariant.md) |
| domain-rev | Tenant/trust/persistent-data boundaries, actual SQL capabilities/migration, catalog identity and SYSTEM grants | [domain](task-review-domain.md) |
| ponytail-rev | Independent coverage/proof/specialist applicability and source validation of every proposed finding | [validation](findings-validation.md) |

Separate repo/maintainer reviewers were omitted because the primary owns those rules without an uncovered distinct boundary. Separate system review was omitted because invariant review explicitly covers failure/recovery and domain review covers persistent trust. The validator accepted these assignments; all selected reports exist. Discovery reviewers did not consult each other's reports. No reviewer validated its own proposals. The orchestrator assembled artifacts from these reports. The validator discovered no new blocker requiring another focused check.

## Reconciled acceptance matrix


PASS rows apply to their stated scope; FAIL rows include the untested variant established by source. Findings do not redefine the requirements or invalidate successful recorded tests.

| Requirement / existing scenario | Implementation, assertions and recorded execution evidence | Result |
|---|---|---|
| REQ-001–002; S1 and lifecycle regression | Tracking start/resume/end and shared handle; `stopped_trial_resumes_and_ends_once`, independent/parent and terminal-refusal assertions; final SDK tracking 15 passed. Native-output resume has the separate failure in S5 below. | PASS for preserved non-output lifecycle |
| REQ-003–005/008–009; S1 | Five table owner schemas/layouts; typed contract and operation encoding; `revised_tracking_facts_read_back_through_bifrost` asserts Int64 maximum, JSON null, readable exact descriptors, hardware separation and terminal totals; recorded SDK/server/schema/spec owner runs passed. | PASS |
| REQ-007/009; S2 | HistoryReader selection and semijoins; `relational_questions_agree_between_search_and_sql` compares six real bound SQL questions with tracking search, missing metrics and nonmultiplying joins; focused 1 passed. | PASS for answers; SQL construction tracked in S4 |
| REQ-005/007/009; S3 | Interval and exact cursor owners; `bounded_searches_page_exact_latest_values`, named-version continuation and cursor/history assertions cover independent half-open bounds, ties, order, missing values and page equality; focused and regression runs passed. | PASS |
| REQ-007/009, tenant authority; S4 | Typed binds, conditional children and named-series selection; quoted-value/two-tenant journey passed. `a_search_scans_only_the_tables_and_series_it_reads` checks named scans/projections, but not the required aggregate/cohort source shape. | FAIL: FIND-TASK-003A-1 |
| REQ-001/006/009; S5 | Native Arrow registration, stamping, identity Blooms and table metadata; append/reuse journey proves repeated calls, versions/Runs, typed empty output and resolved references; focused and regression runs passed. Sequential resume of a custom-layout output and direct HTTP mismatched identity remain defective. | FAIL: FIND-TASK-003A-3, FIND-TASK-003A-5 |
| REQ-004/006/009; S6 | Existing catalog validates schema/layout and reserved fields; `incompatible_table_outputs_are_refused_without_forks` asserts exact errors, reuse, no forks and continued recording; recorded focused/catalog runs passed. | PASS for initial/restated definition refusal |
| REQ-002/004–006/009; S7 | Real gRPC fault journey proves lost Arrow acknowledgement deduplication, surviving partial batches, explicit failed completion and oversized-frame split; server final 3 passed and SDK 15 passed. It does not interleave accepted deferred metric records with independent output reports. | FAIL: FIND-TASK-003A-4 |
| REQ-002/005–007/009; S8 | Four child counts, output count queries, close boundary and refill; `completion_is_established_from_bifrost_alone` proves 3/0 outputs, pending missing rows, same-status snapshot and readback after coordination deletion. Later Degraded hydration and mismatched retained output identity remain defective. | FAIL: FIND-TASK-003A-2, FIND-TASK-003A-5 |
| REQ-003/006–009; S9 | CLI/MCP journeys exercise hardware, interval/order/search bounds, removed field refusal and Rust readback equality; focused CLI 1/MCP 1 passed. Updated references and generated llms-full; recorded docs/codegen/TS/Python checks passed. Full Python/TS recording wrappers, sampler and UI remain TASK-004/006. | PASS |
| SQL/tenancy and affected mandatory checks | Actual SQL functions take TenantConn; authenticated tenant scopes SYSTEM catalog grants; forward migration adds hardware count and drops explicitly approved unused index. Existing isolation journey plus recorded SQL, format/lint, dependency/isolation and projection/document checks passed. No additional capability escape found. | PASS within inspected boundaries |


## Validated blocking findings

Canonical definitions, source locations, scenarios, evidence, consequences and corrections are recorded once in [findings-validation.md](findings-validation.md).

| Finding | Classification | Defect |
|---|---|---|
| FIND-TASK-003A-1 | INCORRECT | Latest SQL retains ranking instead of approved narrowed ordered aggregation. |
| FIND-TASK-003A-2 | INCORRECT | Later degraded reads retain an earlier Complete claim. |
| FIND-TASK-003A-3 | INCORRECT | Resume loses custom-layout output registration context. |
| FIND-TASK-003A-4 | REGRESSION | Output reports can overtake deferred metric retries and duplicate observations. |
| FIND-TASK-003A-5 | INCORRECT | Unresolved output UID/name pairs can be certified complete by name alone. |

Validation confirmed the first four proposals and revised the fifth to its exact identity/completeness consequence; no cross-tenant escape is alleged. No optional advice became remediation work.

## Verification, limits and process

The committed task records SDK tracking 15 passed, server tracking 3 passed, focused CLI/MCP journeys and owner tests passed, plus required format/lints/SQL/dependency/tenant/codegen/docs and Python/TypeScript checks. Review inspected actual assertions, dependency boundaries and recorded chronology. These green runs do not exercise the retained failure variants. Defects are source-proven; no fresh runtime reproduction or broad suite was run during review. Cumulative diff whitespace checks passed, and HEAD/tracked-source immutability was checked.

SQL examples/handoffs have content-inspection evidence; equivalent relational questions have real SDK/Bifrost execution evidence. Full Python/TypeScript recording wrappers, sampling and UI remain later tasks. No numerical benchmark target is introduced. No source, test, authority, service or Git-history mutation was performed.

TDD remains **VIOLATED** for scenario 7 oversized clustered-batch re-splitting and scenario 8 complete-only refill/coordination-row removal preceding their tests. Later mutations establish assertion strength, not historical RED. No historical repair or production churn is requested.

## Proposed remediation

[TASK-003A-R1-recording-integrity.md](TASK-003A-R1-recording-integrity.md) is the single bounded remediation task for FIND-TASK-003A-1 through -5, with existing owner boundaries, preserved behavior, focused closure scenarios and runner guidance. Implementation, another review, commit, merge and push were not launched.


## Maintainer-approved remediation verification expansion (2026-11-22)

After this verdict, the maintainer explicitly approved requiring optimization verification for every distinct TASK-003A query shape. The remediation task now requires query-family coverage of the six relational journeys, search/ranking, readback/hydration, metric/hardware paging, completeness and native-output reads, with correctness/plan regression assertions and real Oracle scan/pruning tests. Equivalent shapes may share proof; meaningful variants must remain covered.

This is an explicit maintainer scope addition, not a newly discovered finding. FIND-TASK-003A-1 through -5, their original validation and the immutable reviewed subject are unchanged. The addition introduces no fixed latency/capacity/speedup target and does not alter approved query semantics or claims about unbounded history. The added evidence is required for remediation acceptance and remains outstanding. Historical review reports describe the scope at the time of review.

A bounded independent comprehension pass on the revised packet found no material ambiguity or contradiction. It checked the approved scope, correction boundaries, proof, limits and remaining decisions; it did not inspect implementation or rerun verification.


Scenario 6 clarification: the maintainer confirmed that the requested proof consists of tests showing the approved queries work as intended. The remediation now requires correctness/plan and real-Oracle scan/pruning tests across the six query families. The earlier controlled-comparison/benchmark-owner instructions are removed. No benchmark, comparison against the reviewed commit, latency/memory/spill measurement or additional planning decision is required. Existing implementation evidence remains intact; outstanding scenario 6 tests still require execution evidence.
