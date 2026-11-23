# TASK-003A behavior review

## Subject and outcome

Candidate `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`, cumulative base
`2fd4f9c77c7b704ad904b8676993a6a1bfc399e5`, approved spec revision 8,
original `tasks/TASK-003A-experiment-storage-queries-table-outputs.md`.
HEAD remained the candidate at completion. No reviewed source was modified.
This is the first review of the successor task, not closure review of historical
TASK-003 findings.

Recommendation: **FIX_REQUIRED**, subject to independent validation of BEH-01
and BEH-02 below. The ordinary recording/search/output journeys have substantial
credible proof. Acceptance is prevented by the remaining query-shape contract
and a completeness claim that can survive a later degraded read.

## Authority and method

Read root AGENTS.md, the review skill and review subject; applicable SQL/docs
rules; changes/spec-driven-development.md; TESTING.md; agent_docs index, Rust,
errors, agent-surfaces and maintainer-style; approved REQ-001–009 and public
tracking/schema appendices; the original task and its evidence; owning Experiment,
recording/eventual-consistency, Bifrost tracking-history and tenant-binding
architecture. Consulted the storage/public-interface design for the selected
SQL mechanics and deferred SDK boundaries. The narrower approved task excludes
full Python/TypeScript wrappers, sampler production and UI integration; those
are not missing TASK-003A behavior.

Inspected `git diff 2fd4f9c77...036d5cef7` and connected source, in particular
contracts, five table layouts, HistoryReader SQL/decoders, Tracking responses and
cursor binding, the shared Rust log_table implementation and existing Bifrost
resolved-table owner, HTTP/MCP/CLI projections, SDK/server/CLI/MCP assertions and
docs. No .codegraph directory exists. Navigation and specialist assignments are
in review-subject.md. Lifecycle/output delivery and tenant/persistent-data
conclusions additionally require the assigned specialist reports; this report
does not substitute for them.

Execution evidence is the committed per-scenario record, checked against actual
assertions and commit chronology. It includes exact commands, dated observed
failures and successful counts; it is stronger than the user's summary alone.
No Cargo/test suite was rerun in this review: the identified defects follow
from source and missing terminal-outcome assertions, not a claim that recorded
successful executions failed. Independently ran `git diff --check
2fd4f9c77...036d5cef7` successfully. No new benchmark or numerical performance
requirement is introduced.

## Reconciled coverage starting point

PASS below means the inspected implementation/assertions support that scoped
promise with recorded executable evidence; it is conditional on specialist and
validator reconciliation. FAIL names the proposed blocking finding. Requirement
references retain their original scope; task scenarios do not redefine them.

| Approved requirement / task scenario | Implementation and assertion evidence | Assessment |
|---|---|---|
| REQ-001–002, scenario 1 plus lifecycle regressions | Tracking start/resume/record/end; `ExperimentRun::end`; SDK `trials_are_independent_and_parents_are_explicit`, `stopped_trial_resumes_and_ends_once`, `refused_records_leave_history_unchanged`. Resume now projects RunSummary without obsolete contexts. Recorded final SDK tracking run: 15 passed. | PASS for preserved single-writer/sequential-resume and terminal lifecycle; specialist checks output-close seam. |
| REQ-003–005, REQ-008–009, scenario 1 | Spec Metric denies unknown fields and removes Model/Data selectors; typed Parameter slots and Operation hardware/association/revision encoding; five table owner schemas/layouts. `revised_tracking_facts_read_back_through_bifrost` (SDK line 1813) asserts full i64::MAX, JSON null, native scalar slots, exact readable descriptors, metrics/hardware separation, association identity and expected totals. Recorded owner schema/layout tests: 57 passed; spec experiment tests: 4 passed; SDK regression 15 passed. | PASS for record shape and physical definitions. |
| REQ-007/009, scenario 2 | Tracking search filters and HistoryReader semijoins; SDK `relational_questions_agree_between_search_and_sql` (2181), CURRENT_RUNS/LATEST_AUC definitions (2152–2167), six bound SQL queries. Assertions compare discovery, parameters, latest predicates, selected comparisons and top-N across exact Experiment/Run joins, including missing metrics. Recorded focused run: 1 passed. | PASS for answers and no row multiplication. SQL-shape obligation remains BEH-01. |
| REQ-005/007/009, scenario 3 | Interval predicates, SortKey::Micros, HistoryOrder tuple keys; service SearchPosition and HistoryPosition query digests; SDK `bounded_searches_page_exact_latest_values` (2484) checks independent half-open start/end/observation bounds, interval versus lifetime latest, tied accepted order, missing sort values, reversal refusals and limit-1 paging. `a_named_search_continues_the_version_it_began_with` pins Experiment version. Unit history page/cursor assertions cover exact keys. Recorded focused and regression runs passed. | PASS for functional bounds/order/cursors. |
| REQ-007/009 and tenant authority, scenario 4 | QueryParam Binds through BifrostQueryRequest; conditional metric names/child semijoins; SDK `quoted_values_stay_data_and_tenants_stay_apart` (2892) exercises SQL-looking text and foreign Run reads. Plan test `a_search_scans_only_the_tables_and_series_it_reads` (history.rs:2705) checks omitted metrics/wide metadata and requested series names. | FAIL for mandated ordered aggregation (BEH-01); tenant conclusion also belongs to domain specialist. |
| REQ-006/007/009, scenario 5 | Shared `ExperimentRun::log_table`, `register_output`, `report`, `stamped` reuse TableConfig/catalog/Arrow write transport. SDK `table_outputs_append_to_one_destination_per_experiment_output` (3105) asserts Oracle rows, exact stamps, reusable destination across Runs/versions, both default/user identity Blooms, typed zero-row binding, totals and no Data/Artifact destinations. Recorded focused run and 14-test regression passed. | PASS for observable table publication; lifecycle/trust details reserved to specialists. |
| REQ-004/006/009, scenario 6 | Existing Bifrost registration/layout validation plus explicit restated-layout registration and refusal handling; SDK `incompatible_table_outputs_are_refused_without_forks` (3359) asserts exact error codes, identical/concurrent reuse, unsupported/reserved input refusal, layout/schema mismatch, continued valid recording and absence of forks. Recorded focused run and catalog owner tests (13) passed. | PASS for observable definition admission/refusal. |
| REQ-002/004–006/009, scenario 7 | log_table slices Arrow batches, halves encoder-refused frames, preserves per-batch writes and reports accepted rows. Server `partial_table_output_delivery_keeps_accepted_batches` uses FaultingTransport over real BifrostGrpcTransport: first committed acknowledgement lost, third batch refused. It asserts deduplication, surviving partial rows, explicit later failure, repeat appends and clustered large-row re-split. Recorded SDK 15/server 2/client 7 regression passes and later final server 3 passed. | PASS for observed fault outcomes, subject to invariant specialist. TDD violated for re-splitting. |
| REQ-002/005–007/009, scenario 8 | HistoryReader recorded_sql four child counts; output_checks/output_sql/settle_outputs; complete-only refill; server `completion_is_established_from_bifrost_alone` (599) checks totals, zero output, missing output, page refill, stable end and post-end refusal, then deletes coordination row and reads through Bifrost. Owner `table_outputs_are_complete_only_when_every_output_row_is_visible` checks missing/delivered/withheld/restored sources. Recorded focused runs pass; final server 3 and SDK 15 passed. | FAIL for later degraded hydration still certifying complete (BEH-02). Ordinary count/missing-row/coordination-independence assertions pass. |
| REQ-003/006–009, scenario 9 | CLI new history flags map to MetricHistoryQuery; MCP schema derives revised contract. CLI `experiment_commands_record_and_read_a_trial` checks half-open window/order/refusal and read equality with Rust; MCP `an_agent_records_and_reads_a_trial` checks bounds, hardware, removed-model refusal and shared Rust read equality. Updated reference docs remove contexts/ResumedRun, describe hardware/table outputs/history options; regenerated llms-full. SQL/Python examples and TASK-004/005/006 express revised contract. Recorded CLI 1/MCP 1, codegen/docs, Python 700 and TS 111/export/type checks pass. | PASS for current shipped consumers and documented handoffs. Full wrappers/UI remain correctly deferred. |

No separate gap is proposed for returning RunTableOutput from log_table: it
contains the resolved dataset identity and name needed to query the output and
is the same typed metadata discovery shape. The approved wording does not
unambiguously mandate exposing the existing writer's ResolvedTable fingerprint
and table version to this caller. No additional API requirement is inferred.

## Proposed findings

### BEH-01 — INCORRECT: latest metrics still use per-observation ranking

- **Authority:** revision 8 REQ-009 (`spec.md:302–307`) requires narrowed ordered
  latest-value aggregation. TASK-003A agreed flow item 3 repeats narrowed ordered
  latest-metric aggregation. Owning `architecture/bifrost-design.md`, Experiment
  tracking history, says the same. The task's referenced finalized storage design,
  SQL construction steps 3–4 (`design/experiment-storage.md:415–420`), makes the
  settled distinction explicit: candidate/named metrics, ordered first_value
  aggregation per exact Experiment/Run/name. This is the approved approach, not
  an optional alternative suggested by review.
- **Location:** `crates/wyrd/wyrd-server/src/components/experiments/history.rs:1328–1350`
  (`series_cte`), called by `select_sql:1412` and `latest_sql:1360`.
- **Starting state / trigger:** retained observations include many samples per
  Run of a metric; a user searches/ranks Runs by that metric, optionally selecting
  Run IDs or a Run-start cohort, and then loads its latest summaries.
- **Expected:** the composable latest relation uses narrowed ordered aggregation
  with the same step/time/sequence/ordinal tie order, after safe source selection.
- **Actual:** SQL emits `row_number() OVER (PARTITION BY run_id, name ORDER BY ...)`
  for every qualifying observation and then filters `series_position = 1`.
  Naming/observation filtering was added, but the required aggregation replacement
  was not implemented. Run-ID/start filters are only added to outer latest
  filters at 1436–1439, not supplied to this metric relation; no child
  `run_started_at` cohort predicate exists here.
- **Evidence / consequence:** direct generated SQL establishes this structural
  violation. Scenario 4's plan assertions check named series and omitted scans,
  not ordered aggregation or metric-source cohort selection. The implementation
  retains the per-observation ranking machinery the approved query change
  replaces. Correct answers from the six SQL journeys cannot establish this
  required query shape. No numerical latency regression is asserted.
- **Smallest correction:** fix the existing HistoryReader latest-metric owner to
  produce the approved narrowed ordered aggregate, preserving values, exact tie
  semantics, observation bounds, missing metrics, cursor keys and conditional
  joins. Verify the production query builder's optimized plan/structure and
  result assertions for cohort/Run-ID and repeated/tied observations. Reuse the
  existing fixture and focused plan/latest tests; no engine, maintained table,
  benchmark target or broad suite is needed.

### BEH-02 — INCORRECT: degradation after completeness read is not reflected in response

- **Authority:** REQ-005 honest complete-history claims; REQ-007 and REQ-009
  missing/inconsistent/degraded evidence cannot establish complete recording;
  TASK-003A scenario 8 explicitly requires degraded/truncated reads never certify
  complete. Bifrost architecture's tracking-history completeness rule agrees.
- **Location:** `crates/wyrd/wyrd-server/src/components/experiments/service.rs:1104–1112`
  and 1125 (`get`); 1358–1377 (`search`); 1436–1458 (`metric_history`);
  1487–1532 (`artifacts`). Shared detection is
  `components/experiments/history.rs:995–1003`; the complete flag is last adjusted
  in `recorded` at 1057.
- **Starting state / trigger:** a terminal Run and its accepted children are
  fully visible when `recorded()` counts them, so run.complete becomes true.
  During a later query in the same API request, one Scribe/live source is
  unavailable and Oracle returns a validated Degraded terminal with partial rows.
  For example, get's later metric summary query or a requested metric-history
  page loses a source after the earlier completeness count succeeded.
- **Expected:** the response must not label the resulting partial read complete;
  default reads can expose pending, while complete-only reads must preserve their
  eligibility guarantee or surface visibility unavailability. Existing failed or
  truncated stream behavior remains errors.
- **Actual:** HistoryReader::read marks its AtomicBool degraded and returns
  batches, but the service subsequently builds its response from the previously
  captured run.complete without consulting the changed reader flag. get can
  return incomplete metrics/cards/measurement names with recording complete;
  metric_history/artifacts can return partial pages with recording complete;
  search can do the same after histories(), including include_pending=false.
- **Evidence:** the exact path is source-provable. ScheduledQueryCaller
  `query/scheduled.rs:337–347` rejects Failed terminals but accepts a validated
  Degraded terminal into ScheduledQueryOutcome. HistoryReader at 998 sets the
  flag and at 1003 returns its batches. Only recorded() subsequently clears
  completeness, and all affected service paths perform their later hydration
  after that call. They do not call recorded() or check degraded again. This is
  distinct from failed/truncated execution, which does correctly propagate an
  error. Existing tracking tests exercise withheld rows/tables and complete-only
  refill; they do not stage a Degraded terminal after a successful completeness
  query, so their passing results do not contradict the defect.
- **Consequence:** a scientist or agent may treat a partial curve, latest score
  or output inventory as complete evidence, precisely the false assurance this
  task's completion boundary forbids.
- **Smallest correction:** propagate the existing reader's final visibility
  state through the existing Tracking response owner after all required reads,
  consistently across get/search/history/artifacts; preserve complete-only
  semantics. Add a focused test using the existing query terminal/fault seam:
  first completeness query succeeds, a subsequent hydration/history query returns
  Degraded and partial rows, and no successful complete response results. Include
  a complete-only variant and preserve the existing failed/truncated error
  assertions. No broader service outage or new durable state is required.

## Evidence and TDD conclusions

**Behavioral verification:** ordinary successful/negative paths have credible
committed execution evidence, but overall acceptance is FAIL pending independent
validation of BEH-01/BEH-02. No claim is made that the recorded green commands
failed. SQL examples and downstream handoffs were inspected for content, not run
as independent programs; the equivalent real SDK SQL journeys provide runtime
proof of their supported relational questions.

**TDD compliance: VIOLATED.** Preserve scenario 7's clustered oversized-batch
re-splitting and scenario 8's complete-only refill and coordination-row-removal
ordering violations. Later mutation failures establish assertion strength only.
Other reported new RED cases are expected missing behavior (old columns, ignored
bounds, missing implementation, invalid layout accepted, missing CLI flag), or
explicit regression verification when behavior already existed. No historical
RED reconstruction or production churn is requested.

**Limits:** no fresh runtime suite, full SDK wrapper/sampler/UI review or numerical
performance qualification. Independent invariant/domain review and fresh coverage/
finding validation are still required. This report writes no production changes
and launches no remediation.
