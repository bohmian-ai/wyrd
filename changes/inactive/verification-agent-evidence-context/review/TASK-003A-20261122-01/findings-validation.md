# TASK-003A independent findings validation

## Subject, method and recommendation

**FIX_REQUIRED.** Immutable base `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5` → candidate `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`; approved spec revision 8; original `TASK-003A-experiment-storage-queries-table-outputs.md`. This is first review of the successor task, not a remediation round for historical TASK-003.

Fresh validation independently traced all five proposals from the three selected discovery reports against production source, callers, wire validation, query construction, server acceptance, catalog identity/layout checks, and affected assertions. Read the review subject, task-review skill, approved requirements and relevant design/architecture sections. Cumulative diff remains available directly through Git; source and HEAD were not changed. No `.codegraph/` directory exists. No new blocker was introduced by validation.

Discovery coverage is appropriate: primary covers behavior, shipped consumers, query mechanics, rules and evidence; invariant specialist covers shared handle, delivery and close/recovery; domain specialist covers real SQL capabilities and tenant/catalog trust. Separate repo/maintainer/system reviewers would duplicate assigned boundaries. All selected reports exist. None of the discoveries is being validated by its author.

The committed task contains commands, dated outcomes and actual assertion references, not merely a completion label. Inspected assertions support the ordinary outcomes, but do not exercise the five paths retained below. Source establishes those defects; no claim is made that a newly executed runtime reproduction failed. No runtime suites, Cargo builds, lints or benchmarks were rerun in validation. The review does not add a numerical performance target or full SDK/UI scope.

## Proposal decisions

| Source-local proposal | Decision | Stable finding | Validation reason |
|---|---|---|---|
| BEH-01 | CONFIRMED | FIND-TASK-003A-1 | `series_cte` actually emits a window rank; REQ-009 explicitly requires narrowed ordered latest aggregation. Named/observation narrowing exists, but safe Run-ID/cohort narrowing is not passed to the metric relation. This is a structural contract defect, without a numerical performance claim. |
| BEH-02 | CONFIRMED | FIND-TASK-003A-2 | Scheduled caller accepts validated Degraded outcomes; later hydration sets reader degradation after recorded completeness was captured. All four response paths retain that earlier flag. Complete-only selection checks earlier reads, not later hydration. |
| INV-1 | CONFIRMED | FIND-TASK-003A-3 | Resume creates an empty output cache; omitted layout then submits a different initial definition. Catalog refuses it, while the uninterrupted handle skips that re-registration. Existing mismatch assertions substantiate the exact catalog outcome. |
| INV-2 | CONFIRMED | FIND-TASK-003A-4 | The automatic sender retains a failed accepted batch for retry, while output reports independently replace the only SQL replay key. SQL commits before staging; late original append and retry use different sequence-derived batch identities. Exactly one user handle suffices. |
| DOMAIN-1 | REVISED | FIND-TASK-003A-5 | Unvalidated UID/name mismatch and name-only completion are confirmed. Keep the claim to false resolved identity/completion, not a cross-tenant escape or a general new permission requirement. Admission and completion must preserve the existing resolved identity promise. |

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

## Retained findings

### FIND-TASK-003A-1 — INCORRECT: required latest-metric aggregation remains per-observation ranking

**Source proposal:** BEH-01. **Authority:** REQ-009 composable SQL and task agreed flow 3; owning Bifrost tracking-history section requires narrowed ordered latest aggregation. Referenced storage design SQL construction steps 3–4 clarify candidate/Run/cohort source selection and ordered `first_value`; this is not an optional optimization added by review.

**Location:** `crates/wyrd/wyrd-server/src/components/experiments/history.rs:1328` (`series_cte`), `:1412` (search caller), `:1436` (outer Run filters). `latest_sql` also consumes the shared relation.

**Scenario and expected behavior:** Search/rank Runs by a named metric after recording multiple/tied observations, with explicit Run IDs or immutable start cohort. Build only the needed latest relation, narrow the safe metric source selection and aggregate the latest sample by the approved step/time/sequence/ordinal order. Value comparisons follow that selection.

**Actual and evidence:** The emitted SQL uses `row_number() OVER (PARTITION BY run_id, name ORDER BY step DESC, observed_at DESC, run_sequence DESC, record_ordinal DESC)` then `series_position = 1`. It narrows Experiment/name/observation time, but requested Run IDs/start cohort remain on outer latest Runs rather than the metric source relation. The existing plan test at `history.rs:2705` checks needed names and omitted columns, not this required shape. Correct functional answers do not meet an explicit structural obligation. No measured latency regression is alleged.

**Consequence and correction:** Required query construction is incomplete, retaining ranking over observations the settled design replaces. Correct the existing HistoryReader latest relation and its safe source-selection inputs; preserve exact tie values, missing metrics, bound intervals, current-state semantics and cursor keys. Use ordinary ordered aggregate support and existing query owners; no new engine or summary table.

**Closure:** Focused HistoryReader production-builder/optimized-plan assertion for narrowed ordered aggregation with Run/cohort selection, paired with repeated/tied result assertions and the existing bounds/latest SQL journey. A structural test proves shape; a real SQL/SDK result test preserves semantics. No benchmark target is added.

### FIND-TASK-003A-2 — INCORRECT: a later degraded read can retain a complete response

**Source proposal:** BEH-02. **Authority:** REQ-005 honest visibility, REQ-007/009 degraded evidence cannot establish complete recording, S8 and owning Bifrost completion rule.

**Location:** `history.rs:995–1003` records degradation; `:1057` clears completeness only before recorded returns. `service.rs:1104–1125` get, `:1358–1377` search, `:1436–1458` metric history and `:1487–1532` artifacts subsequently read more evidence and use the earlier complete flag. `crates/wyrd/wyrd-server/src/query/scheduled.rs:337` rejects Failed but accepts a validated Degraded terminal.

**Scenario and expected behavior:** A terminal Run's revision and counts are visible during `recorded()`. A later metric/card/hardware hydration or history query in that same request returns a valid Degraded terminal because a live source is unavailable. The final response must not certify the resulting partial evidence complete; complete-only reads must preserve their eligibility promise or surface visibility unavailability. Failed/truncated execution must continue to error.

**Actual and evidence:** `HistoryReader::read` sets an atomic degraded flag and returns available batches. `run.complete` was computed before that later read, and the response paths do not reconcile it with final reader state. Search can similarly finish hydration after its earlier complete-only checks. Existing held-row/table tests and mutation checks do not inject a later Degraded terminal.

**Consequence and correction:** Agents/scientists can receive partial metrics, curves or inventories labelled complete. Propagate existing final reader visibility through the Tracking response owner after all required reads, consistently across these consumers; preserve complete-only behavior without failing unrelated services or adding durable state.

**Closure:** Focused staged query-terminal/fault test: successful initial completeness followed by partial Degraded hydration/history yields no successful Complete claim; include complete-only search and preserve Failed/truncated error assertions. Exercise the real response path, not only atomic-flag logic.

### FIND-TASK-003A-3 — INCORRECT: custom-layout output cannot be appended normally after resume

**Source proposal:** INV-1. **Authority:** REQ-001 resume preserves outputs; REQ-009 bindings survive resume; shared `log_table` documents layout as the first-registration definition.

**Location:** `crates/shared/wyrd-client/src/experiments.rs:209`, `:544`, `:730–742`, `:823–842`; existing catalog validation `crates/vala/vala-bifrost-redux/src/catalog/bifrost_catalog.rs:1590–1623`.

**Scenario and expected behavior:** A Run binds an output with an eligible custom Bloom such as `label`. Stop its handle while unfinished, resume sequentially, append the same schema to that output with omitted layout. Resume should reuse the existing binding/definition just as an uninterrupted handle does. Explicit incompatible definitions must still fail.

**Actual and evidence:** Resume projects RunSummary into an empty `Outputs`; the first resumed append takes registration rather than bound reuse. None becomes ordinary defaults plus identity-only Blooms, dropping the original custom choice. Catalog detects physical-layout mismatch. The existing SDK refusal journey at `experiment_tracking.rs:3359–3471` already demonstrates custom layout followed by a new unbound None registration produces the exact layout mismatch; resume creates the same unbound condition. No runtime resume reproduction was run here.

**Consequence and correction:** A normal interrupted trial cannot continue its bound output without reconstructing its original initial layout. Restore/reuse bound output registration context through the existing shared Run/catalog owners; do not create a parallel registry or relax explicit mismatch refusal.

**Closure:** Focused real Rust SDK→server→Bifrost journey: custom output, stop/resume, append with omitted layout, end; same UID/name, both batches once, custom/identity Blooms retained, exact terminal total and Complete. Preserve explicit incompatible definition refusal.

### FIND-TASK-003A-4 — REGRESSION: output reports can overtake a deferred recording retry

**Source proposal:** INV-2. **Authority:** REQ-004 ordinary transport retries cannot duplicate accepted observations/associations; REQ-005 explicit delivery; supported single-handle lifecycle.

**Location:** `experiments.rs:870–886` direct output report versus `:1086–1117` automatic writer; `service.rs:839–875` last-key replay acceptance and `:517–585` stage-after-commit; `crates/wyrd/wyrd-sql/src/queries/experiment_runs.rs:65–81` replaces replay key and increments totals/sequence.

**Scenario and expected behavior:** One handle's periodic metric batch A is SQL-accepted, but its later stage acknowledgement times out and returns the documented retryable 503. Before the periodic retry, the same handle's awaited `log_table` report B succeeds. Retrying unchanged A must not insert/count A again. No second user writer or concurrent user logging call is required: periodic delivery is automatic.

**Actual and evidence:** Writer retains A unchanged in `deferred`, but `report` bypasses that owner and sends B independently. Outputs mutex does not serialize the periodic owner. Server knows only `last_request_key`; B replaces A. Retried A takes new-operation acceptance, increments totals and stages under a different sequence-derived batch UUID. Original staging may still commit after its acknowledgement missed the deadline, so both copies survive. SQL commit precedes stage; stage rustdoc explicitly instructs retry under this failure. Existing deferred-batch unit and Arrow retry journey do not exercise this interleaving.

**Consequence and correction:** A supported transient failure can duplicate metrics/associations and change trial history/ranking while counts still match. Route/serialize output reports through the existing recording/retry owner, including deferred settlement, so one operation cannot invalidate another's retry key. Preserve periodic advancement, bounded enqueue, Arrow retry identities and partial-delivery failure. No durable replay ledger or multiwriter protocol is required by this correction.

**Closure:** Focused deterministic records/ack fault journey: A accepted then retryable response, output flow B while A deferred, settle and close. Assert exactly one A, exact expected counts, output rows once and Complete; retain changed-content replay refusal. Use a real server/recording owner fault seam, not disconnected independent mocks.

### FIND-TASK-003A-5 — INCORRECT: unresolved output UID/name pairs can be certified complete

**Source proposal:** DOMAIN-1, revised to the exact resolved-identity promise. **Authority:** REQ-006 resolved Bifrost reference and REQ-009 resolved output identity/complete recording; server owns trust-boundary validation for supported HTTP callers.

**Location:** `crates/wyrd-spec/src/experiment.rs:780–790`, server `service.rs:1007–1023`, `history.rs:482–492`, `:1032–1053`; existing `verification/authority.rs:69–166` resolves/grants by name.

**Scenario and expected behavior:** A tenant has native dataset T with tracking columns. A plain HTTP caller reports T's valid name but another/nonexistent UID as a new Run output, with zero accepted rows, then ends. Invalid UID/name pairing must not become an accepted resolved output or establish completeness. Valid typed empty outputs remain supported.

**Actual and evidence:** Contract validation only checks bounded strings/name/nonnegative count. First binding copies the pair without tenant catalog resolution; later checks compare to this unverified first pair. Output completion ignores retained UID, resolves the name to the actual tenant table grant and counts that table. Zero visible rows match zero expected rows. Run can therefore advertise an unresolved/different UID yet read Complete. The positive native-output and forged-count journey use valid identity pairs and do not cover this mismatch.

**Consequence and correction:** Consumers following the completed Run's exact table reference can select a different or nonexistent destination from the one used to certify it. No cross-tenant read escape is claimed: existing tenant context and SYSTEM grant scoping remain intact. Validate binding UID/name together through existing tenant catalog authority at admission, and preserve that identity in output-count authorization/validation so mismatched retained metadata cannot certify completion. Reuse existing owners; no new publication registry or general permission model.

**Closure:** Focused real HTTP/server negative variant: mismatched pair refused before binding, valid empty binding still closes Complete, and mismatched retained identity cannot certify Complete. Preserve tenant isolation and exact Experiment/Run/closed-sequence counts.

## Remediation runner guidance and limits

Use the existing environment-owning setup and focused test targets. Confirm actual added names before recording commands; do not invent selectors now. Rust output resume belongs in `wyrd-ai --test integration`; records/ack faults and direct HTTP identity variants belong in `wyrd-testing --test server`; production SQL/degradation response seams belong in the server's owning module/integration tier. Existing task S1/S7/S8 wrappers supply repository Postgres/migrations; invoke via mise and run Cargo sequentially. Focused existing regressions for SQL bounds/latest, native outputs, partial delivery and completion suffice at task remediation; broad journey aggregates remain change-review work. Run affected mandatory format/lint/dependency/isolation/codegen/document checks if their inputs change. No production churn is needed merely to manufacture RED history.

**Behavioral verification: FAIL (FIX_REQUIRED). TDD compliance: VIOLATED**, separately, for scenario 7 oversized clustered-batch re-splitting and scenario 8 refill/coordination-row-removal production changes before tests. Later mutants establish assertion strength only. No spec ambiguity or missing selected reviewer prevents this verdict; the defects are within settled scope.

Skipped: fresh runtime reproductions, full suites, external credentials and numerical benchmarks. Risk: these source-proven variants remain unexercised by the committed green journeys and must receive focused executable closure evidence during remediation.
