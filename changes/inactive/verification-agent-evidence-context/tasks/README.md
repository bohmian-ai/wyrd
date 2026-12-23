# Experiment review and context task packet

The maintainer approved [spec revision 23](../spec.md) and the
[minimal delivery design](../design/tasks-006-008-proposal.md), including TASK-005A ownership of the
`thorrester/wyrd-ui-react` merge and all agreed Experiment remediation, plus
removal of role/context from Run reads, filters and Card
helper options. Card helpers and the retained run_cards schema stay. The narrow
owning architecture clauses are aligned. TASK-005A and TASK-006–008 reference
revision 23 and are ready subject to their listed delivery dependencies.
[Revision 19](../spec-revisions/revision-19.md) and
[the revision-20 approval record](../spec-revisions/revision-20-proposal.md)
preserve historical context. No production code, merge or paid execution occurred
while recording approval and aligning this packet.

## Delivery order and inputs

| Task | Input and delivered outcome | Dependencies |
|---|---|---|
| [TASK-005A](TASK-005A-experiment-preparation.md) | Merge `thorrester/wyrd-ui-react` + complete all agreed Experiment remediation → verified React host, schemas, Bifrost client/projections and shared write/read/inspection paths | TASK-004, TASK-005; named source branch is merged inside this task |
| [TASK-006](TASK-006-experiment-ui.md) | TASK-005A merged/remediated React host and real data/readers → seven Experiment pages, comparison, bounded navigation and previews | TASK-004, TASK-005, TASK-005A |
| [TASK-007](TASK-007-agent-context-compaction.md) | Existing tool/media/inspection inputs → shared accounting, compaction and pinned recovery | TASK-002, TASK-005; external discovery TASK-009 for hosted proof |
| [TASK-008](TASK-008-experiment-review-smoke.md) | Prepared recording/inspection plus context continuation → queued native review, four-dialect format matrix and independent opt-in MLflow smoke | TASK-004, TASK-005, TASK-005A, TASK-007; external discovery TASK-009 |

Task frontmatter lists same-packet dependencies; external discovery is owned by
[its existing packet](../../tool-discovery/tasks/TASK-009-compact-mcp-discovery.md).
Do not implement discovery again. It supplies actual search/describe/invoke for
hosted TASK-007/008, not a prerequisite invented for ordinary browser queries.
TASK-005A performs the `thorrester/wyrd-ui-react` merge, resolves conflicts and
completes all agreed Experiment remediation, including affected existing React
UI/server/client/reader/test integration. The caller does not have to supply an
already-merged baseline. The task is not complete with shared remediation
left for TASK-006. TASK-006 builds new Experiment pages on that merged React host.

TASK-007 can start shared Skald work independently, as agreed; its hosted proof
and TASK-008 consume the same integrated recording/inspection candidate. Reuse
unchanged evidence and recheck affected seams after parallel integration.
TASK-008 depends on TASK-005A/007 but not TASK-006. No extra merge/preparation
task or second UI framework migration is introduced. Branch checkout/scheduling
remains execution-owned; the named merge itself belongs to TASK-005A.

## Shared boundaries

Approved revision 22 adopts SDK-side parameter checks: the shared Rust Run
remembers typed values, skips identical repeats, and rejects changed values
locally before enqueueing. Resume seeds that cache from existing reads; the
accepted visibility gap remains. PostgreSQL state and server parameter-conflict
enforcement stay deleted. No global guarantee or mutation override is added.
Artifacts retain record_ordinal and existing sequence/ordinal ordering.

Keep existing Scribe ACK semantics and accepted visibility gaps. Reuse upload,
write, query, authorization and preview owners. Duplicate avoidance uses client
Run paths/references and ordinary resume reads; it is not global uniqueness.
Drain existing recording before close without a read-visibility barrier.
No new Experiment-specific PostgreSQL logic, upload protocol, retained ledger,
locks, Oracle coverage checks, receipt queries, per-batch completion markers,
SQL-count target or general update/delete is authorized. Approved PostgreSQL
schema cleanup is limited to the retained schema decisions and existing callers.

The existing visual reference, context defaults and smoke/provider/format outcomes
remain; withdrawn ingestion machinery and mandatory query-scale projects do not.
TASK-005A merges the named React branch and remediates shared schemas/consumers once; TASK-006 consumes rather than
repairs them. No per-surface copies of the ingestion workflow are added.

## Existing delivered inputs and historical evidence

TASK-001/002 deliver external MCP registration and typed source/tool execution.
TASK-003/003A/003B deliver the existing tracking and authorization integration
baseline; TASK-004/004A supply SDK recording, and TASK-005 supplies real artifact
inspection. Their completed task and review records retain historical revisions
and are not rewritten or invalidated by this planning edit. Existing Arrow cast
work remains input, not another port to undertake. TASK-005A changes only the
shared behavior affected by the newly agreed schemas/client rules.

REQ-010 now matches the narrower security authority and completed TASK-005
ruling: accepted run authority stays fixed through its deadline; grant revocation
takes effect at the next accepted run. Current external source revocation remains
independent. The previously recorded contract blocker is resolved.

Design: [notes](../design/notes.md) and the
[finalized hosted discovery design](../design/hosted-tool-discovery.md).
TASK-001/002/003/003A are complete; TASK-003's outcome was accepted through 003A.
Planning changes no production code or historical review verdict.

TASK-003B and its recovery-proof remediation passed
[task review](../review/task-003b-r1-cebcf8689-20261123/verdict.md) at
`cebcf868973965e9d22880b7dfc973dd32711fcb`. This is the verified parent baseline
as a historical verified input. The thorrester/wyrd-ui-react merge and current
Experiment remediation are implemented and verified through TASK-005A. Accepted identity/permission ceilings retain revision 16's
accepted-run rule; there is no unresolved grant-freshness choice. Per-Experiment authorization remains a
separate follow-up. Historical completed-task and review evidence is unchanged.

Maintainer direction (2026-11-23): benchmarks are not required for this change
packet or its remediation tasks. This supersedes earlier benchmark/overhead
measurement requirements in packet and review instructions. Existing measurements
remain historical diagnostic evidence; no benchmark run, comparison or additional
performance instrumentation is required for task acceptance. Functional, security
and resource-bound checks remain required.


## Evidence and handoff

Each task's ordered acceptance list is its implementation evidence record.
Append actual assertion locations, integrated refs, exact focused commands/results
and limitations there. Reuse unchanged passing proof and rerun affected seams;
do not create a second ledger, manufacture RED history or mandate broad baseline
suites. New tests use existing owner harnesses; record exact selectors once the
tests exist. A runner listed in a task is not evidence that it ran.

A bounded read-only independent comprehension pass covered the prior approved
spec, amendment and all four proposed tasks; the maintainer then resolved the
identified role/context seam. A focused independent recheck of consolidated
revision 20, all four tasks and the narrow architecture clauses found no material
contradiction in executable text. External discovery remains explicit
above and in TASK-007/008; scheduling must include that cross-packet edge even
though same-packet frontmatter omits it. Neither pass grants approval or runs
runtime verification. Private helpers/test fixtures remain implementation-owned.

A focused independent comprehension check of revision 22 REQ-004, TASK-005A's
parameter flow/proof and both narrow architecture clauses found no material
contradiction or scope expansion. It confirmed client-only checks, accepted
resume/direct-write limitations and deletion of server state/enforcement. This
was document comprehension only; no implementation or runtime tests were run.

The maintainer explicitly corrected merge ownership in revision 23: TASK-005A
must merge thorrester/wyrd-ui-react and finish all agreed Experiment remediation.
Earlier caller-supplied-baseline wording is superseded. This planning update
changed documents only; it did not run the merge, implementation or runtime tests.

A focused independent comprehension pass over revision 23 and all four current
tasks confirmed TASK-005A owns the named merge and complete agreed remediation,
TASK-006 uses the merged React host, and TASK-007/008 converge on that candidate
without a UI-page completion prerequisite. No material scope/dependency
contradiction remained. Local link/revision and whitespace checks passed; these
are document checks, not merge or runtime evidence.
