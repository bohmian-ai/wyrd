---
id: TASK-003-R1
kind: remediation
status: ready
spec: SPEC-verification-agent-evidence-context
spec_revision: 7
original_task: TASK-003
remediation_revision: 2
findings: [FIND-TASK-003-1, FIND-TASK-003-2, FIND-TASK-003-3, FIND-TASK-003-4, FIND-TASK-003-5, FIND-TASK-003-6, FIND-TASK-003-7, FIND-TASK-003-8, FIND-TASK-003-9]
---

# Restore Bifrost ownership of tracking reads and close TASK-003 findings

A scientist records trials, then finds and compares their recorded results through
one Bifrost read path. PostgreSQL coordinates writes; it never chooses search
candidates or supplies recorded-result metadata/completeness. A successful end
drains recording, while Bifrost independently proves when that recording is visible.

## Authority and preserved review history

Implement [approved spec revision 7](../../spec.md), especially REQ-001–005,
REQ-007, REQ-009 and the public/read/schema appendices. The maintainer explicitly
approved retaining `wyrd.experiment_runs` for write coordination, assigning all
recorded-result reads/search/completeness to Bifrost, adding terminal expected
counts and testing the connected flow on 2026-11-21. These are approved scope
revisions, not newly discovered review findings.

Original task: [TASK-003](../../tasks/TASK-003-experiment-tracking-core.md).
Reviewed base: `9ab076082308055da7bba61f51460350adfdb175`; candidate:
`c1119d57e2fa4e722e08f0fe4c9d801157722bba`; actual original review is their
three-dot diff. The original review audited spec revision 6 at that commit.

Retain its [nine validated findings](../TASK-003-20261121-01/findings-validation.md),
[verdict and acceptance matrix](../TASK-003-20261121-01/verdict.md),
[execution evidence](../TASK-003-20261121-01/verification.md), and
[first R1 packet](../TASK-003-20261121-01/TASK-003-R1-tracking-integrity.md).
This document supersedes that R1 packet's correction scope and closure scenarios;
it is revision 2 of the same remediation task, not a second implementation round.
Unchanged valid evidence carries forward, but cannot prove the new ownership/schema
boundary. No finding is closed by this document. TDD remains VIOLATED for the
original scenarios 2–4 and parts of 5; do not manufacture historical RED.

## Diagnosed gaps and correction owners

The original ledger defines each finding once. Apply these correction boundaries:

| Finding | Gap and obligation | Existing owner and affected consumers |
|---|---|---|
| FIND-TASK-003-1 | SQL's 1,000 newest starts exclude older matches/winners; REQ-007 requires discoverable eligible history. | Remove SQL Run candidate selection and application-side evidence filtering/ranking. The server's Bifrost recorded-read owner executes the full comparison query. |
| FIND-TASK-003-2 | Named continuation re-resolves Experiment instead of retaining its identity; REQ-007. | Existing cursor/resolution owner binds exact Experiment/query and actual ordering position across pages. |
| FIND-TASK-003-3 | Only the first same-name metric context is compared; REQ-007's any-context predicate. | Existing Bifrost query projection tests all qualifying latest series, preserving AND across predicates. |
| FIND-TASK-003-4 | Invalid contexts/descriptions enter the queue and poison valid records; REQ-003/004/005. | Shared Rust writer/common validation, seeded from authoritative start/resume write state. |
| FIND-TASK-003-5 | Supplied contradictory UID is ignored; REQ-003/007 exact identity. | Existing registry resolution and recorded association/context owner enforce optional-UID consistency. |
| FIND-TASK-003-6 | A split multirow write can acknowledge before later refusal; REQ-002/005/009. | Existing Scribe outbox acknowledgement accounting; preserve stable identities and all fence users. |
| FIND-TASK-003-7 | Approved Rust accessors/metadata/borrowed batches absent; public appendix. | Existing WyrdClient/Experiments/ExperimentRun and Rust SDK exports. |
| FIND-TASK-003-8 | OpenAPI and terminal-error descriptions disagree with runtime; task-owned public contract/proof. | Existing routes/OpenAPI suite, MCP/client descriptions, CLI reference and generated docs. |
| FIND-TASK-003-9 | New redundant path attribute violates TESTING. | Delete only the newly added attribute in the existing CLI test target. |

All Rust, HTTP, MCP and CLI recorded-result consumers use the same server read
owner. Python/TypeScript recording wrappers remain TASK-004; mechanical projections
change here only if a shared public contract actually changes.

## Approved ownership and schema correction

1. **PostgreSQL coordinates writes.** Retain the approved Run table for start/resume/
   record/end decisions, immutable-parameter/context validation, retry identity,
   lifecycle and expected accepted counts. Retain only state serving that workflow
   or constructing its revisions. Card definitions/listing and exact Card resolution
   remain registry operations. Do not add a new SQL table, analytical history copy,
   ledger or search index.

   **Evidence (behavior PASS; TDD PASS).** Assertions: `vala-bifrost-redux/src/tables/experiments.rs::tracking_tables_match_the_approved_schema`; `wyrd-server/src/components/experiments/history.rs` tests `a_running_revision_carries_no_totals_and_is_pending`, `a_terminal_run_that_recorded_nothing_is_complete_with_zero_totals`, `a_recording_is_complete_only_when_every_expected_row_is_visible` (each record type omitted then made visible; later-than-closed and other-Run rows do not count), `missing_or_invalid_completion_evidence_stays_pending`, `a_parameter_filter_matches_type_and_value_across_mixed_types`. RED before production code: run 752c3557 (expected totals absent), closed-sequence RED a531d332; GREEN 14fa251f, 769544d0, parameter GREEN 6f7a6525 (run-ID prefixes; the session logs of these five runs were not retained). Final GREEN: C1 run 42e8f96c-ed70-4aa2-ac10-a0143ceac487, C2 run efaf0769-eded-4bc9-a7bb-a913dd5a653a (39 passed). Same-status end replay keeps the terminal totals: journeys in scenario 6.
2. **Bifrost owns recorded reads.** Reuse `HistoryReader`, `ScheduledQueryCaller`
   and the existing query admission/tenant-authority path. Search, `get_run`,
   `get_metric_history` and `list_artifacts` derive their recorded data and
   completeness from the four history tables. Remove tracking-row reads/fallbacks,
   SQL candidate selection and overlays of SQL status/labels/source. Registry
   lookups for exact Card identity remain allowed. Do not introduce another query
   engine or treat Bifrost and its DataFusion execution as separate owners.

   **Evidence (behavior PASS; TDD PASS for the any-context predicate, VIOLATED for the FIND-TASK-003-3 read rewrite, whose production code preceded its test).** Assertions: `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs` `runs_are_found_by_what_they_recorded`, `trials_are_compared_by_every_context_and_exact_identity`, `running_trial_is_readable_before_it_ends`, `trial_records_and_reads_back`. RED 8df14bd5-a19b-4691-bbbd-537bbf426711 (`left: ["wide"] right: []` at the missing-metric/`ne` assertion); GREEN 018dfb27-31d5-4a70-972d-1c22581d4362. Final GREEN: C3 run 0d671960-3bfd-4a8b-9a82-16eb71a888f9 (9 journeys passed).
3. **Terminal history is self-describing.** Add to the existing
   `bifrost.experiments.runs` schema only the revision-7 nullable Int64 fields:
   `expected_parameter_count`, `expected_metric_rows`, `expected_association_rows`.
   They are null for running revisions; terminal revisions carry all three
   nonnegative values, including zero. Capture them with `closed_sequence` from
   the accepted terminal coordination snapshot. They mean distinct fixed parameter
   names, all metric observation rows (not summaries), and all accepted association
   rows (not just current outputs). Preserve them on same-status end replay.

   **Evidence (behavior PASS; TDD VIOLATED: the Bifrost search preceded this journey, so it has no RED).** Assertion: `experiment_tracking::an_old_trial_is_found_among_a_thousand_newer_ones` (1,001 identities through the public recording path; the oldest trial is the only parameter match, the best result and the last to finish; one-item-bounded pages enumerate 1,001 distinct IDs; pending Runs are excluded before the page is cut). GREEN dfa9413f-a167-4bca-8635-20350d46ee7c and C3.
4. **Completeness is queried in Bifrost.** For the exact Experiment/Run, select
   its latest recorded revision, restrict history to its terminal closed sequence,
   and compare visible accepted counts with that revision's expected totals.
   Missing/inconsistent completion evidence stays pending. Do not infer complete
   history from status, maximum sequence, latest summaries or the presence of one
   terminal row. Apply complete-only selection before final result ordering/limit.
   Failed/truncated query execution cannot return a successful tracking result;
   degraded visibility cannot certify completeness.

   **Evidence (behavior PASS; TDD PASS).** Assertion: `experiment_tracking::a_named_search_continues_the_version_it_began_with` plus the cursor refusals in `runs_are_found_by_what_they_recorded`. RED 908dc1a0-9429-4f7d-b8d4-6943f671b00b (a continued page answered version 0.1.1 instead of 0.1.0); GREEN 85f23420-4662-424a-880e-9930b854bc96 and C3. A search reference carrying another Card's UID selects nothing (commit 4135b5de2).
5. **The complete query determines the page.** Evaluate latest revisions, typed
   parameter equality, exact associations, labels/source/parent, per-series latest
   metric predicates and required ordering inside the existing Bifrost query path.
   Preserve the entire supported RunQuery and missing-metric semantics. Bound
   output and execution using existing admission/resources/deadlines; never use a
   total-history cutoff, client materialization of all Runs, or resource exhaustion
   disguised as an empty/exhausted page. Cursors bind the selected exact Experiment,
   unchanged query and ordering key with the stable Run-ID tie-breaker. Keep the
   approved live/eventual behavior; no frozen cross-request snapshot is added.

   **Evidence (behavior PASS; TDD VIOLATED: the read owner preceded the test).** Assertion: `crates/wyrd/wyrd-server/tests/integration/pg_experiment_tracking.rs::recorded_reads_survive_a_missing_coordination_row`: the public client records and ends a Run, the test deletes only that Run's `wyrd.experiment_runs` row through the tenant connection, and search, `get_run`, metric history and artifacts answer the same values and `complete`. Inspection: `components/experiments/history.rs` and `Tracking::read`/`search` issue no query against `wyrd.experiment_runs`; only start/resume/record/end do. GREEN C4 run 40464625-d6ea-47af-a18c-699eb661e795. Mechanical deviation: the target is the existing `wyrd-server` `integration` binary (it owns the query fault controls), added to the `test:bifrost:integration:server:inner` selector.
6. **Acknowledgement and visibility remain distinct.** Write-operation responses
   may acknowledge coordination state before Bifrost visibility. Until the first
   Run revision is visible, search omits it and `get_run` uses the existing Run-not-
   found response; no SQL fallback manufactures a recorded result. Document this
   bounded visibility expectation and use public reads to observe it. Do not add
   public flush or writer-coordination protocols.

Schema ownership is `vala-bifrost-redux/src/tables/experiments.rs`; terminal row
construction/decoding is the existing server experiment history owner. Apply the
same field/type/nullability definitions in staged rows and readers. Built-ins are
creation-only: rebuild affected disposable test warehouses; no nullable-upgrade
compatibility path, schema migration, backfill or alias is permitted. This packet
does not authorize deleting a deployed warehouse or its evidence.

Keep the original admission/outbox/public-contract corrections: validate before
mutating the bounded writer; queued/delivered/resumed associations remain usable;
reject contradictory optional UIDs; acknowledge a split write only after every
part succeeds; expose permanent failure and retain transient retry identities;
preserve nonblocking audit. Complete the approved Rust API at existing owners,
correct factual refusals without changing runtime error semantics, and remove
only the new redundant CLI path attribute. No new recording or delivery subsystem.

Non-goals: multi-writer coordination, leases, takeovers, new SQL history, sampling,
publication helpers, UI implementation, new guides, new dependencies, unrelated
cleanup, or retroactive TDD repair. Internal completion totals do not require a new
public Run shape or error code merely because they exist in the stored schema.

## Observable closure scenarios, in implementation order

Use real producer outputs and the owning consumer path. Record each actual new
test's exact selector and expected missing behavior before RED. Preserve the
original working assertions; update those that assert the superseded SQL read or
late-validation behavior. These scenarios extend existing requirements and the
approved revision; they do not define a second product contract.

1. **Terminal evidence proves completion** — approved revision 7, REQ-002/005/009,
   and FIND-TASK-003-6. Extend canonical schema proof and server projection tests
   using rows constructed by the production writer and decoded by the production
   reader. Cover running null totals, terminal zero totals, expected parameter/
   metric/association counts, repeated metric samples, historical associations,
   and same-status end replay. Expose a terminal revision while separately omitting
   each expected record type: it stays pending and complete-only search excludes
   it. Make the missing row visible: it becomes complete. Later-than-closed rows
   cannot satisfy a missing earlier row. Missing/invalid completion evidence cannot
   certify completeness. Tier 2 production projection/query seam with all four
   canonical staged schemas; a lone terminal status/max-sequence unit test is
   insufficient.
2. **Scientist records and compares results** — approved revision 7, original
   scenarios 1/2/5, REQ-001/003/005/007/009 and FIND-TASK-003-1/3/5/7. Extend the
   existing Rust `experiment_tracking` story: real SDK → WyrdTestServer + repository
   Postgres/Bifrost → SDK. Register realistic shared Card fixtures; record distinct
   trials, typed parameters, repeated step metrics with multiple exact Model/Data
   contexts, associations, labels/metadata revisions and producing source. Finish
   trials, then search/read their exact identities and values through public APIs.
   Assert latest recorded metadata defeats old revisions, all supported AND filters,
   parameter Int64/JSON preservation, role/context, parent/source, every finite metric
   comparison, qualified/unqualified contexts, missing metric including `ne`, latest
   versus best in both directions, and finished-complete versus pending. A sparse
   active metric is discoverable before end. Compare live-tail and published results
   using the existing sanctioned `flush_bifrost` test control; no public flush API.
   Keep the small journey readable; split focused outcomes in the same story rather
   than hiding assertions in a generic framework.
3. **History exceeds the old search boundary** — FIND-TASK-003-1, REQ-007. In a
   focused real Rust SDK journey create 1,001 trial identities under one Experiment
   through the public recording path; reuse the Card setup, avoid unrelated records.
   An older-started trial is the only parameter match, a winning best result and a
   later-finishing result. It remains discoverable/ranked correctly, and bounded
   pages enumerate every eligible result with no duplicate/skipped stable IDs or
   false exhaustion. Assert completion exclusion before page selection. A cheap
   production-query fixture may additionally pin the scale case but cannot replace
   this connected search/recording journey with fabricated SQL registration rows.
4. **Exact cursor and deterministic pages** — FIND-TASK-003-2, REQ-007. Search
   Active V1 by name with multiple stable results and one-item pages; publish V2
   between pages. Continue V1 to exhaustion, then show a fresh search selects V2.
   Tied ordering values use stable Run IDs; no result is repeated or skipped for
   unchanged data. Changed query/cursor use is refused. Preserve exact Card UID
   checks and tenant authority; do not claim snapshot isolation for changing Runs.
   Tier 1 Rust journey plus pure cursor/query-position tests where useful.
5. **Recorded reads survive missing coordination rows** — approved revision 7,
   REQ-007/009 and the owner correction for FIND-TASK-003-1. In the server integration
   tier, use the public recording client to produce accepted complete Bifrost data,
   establish its readable result, then remove only that completed Run's coordination
   row through a scoped internal fixture. Search, `get_run`, metric history and
   artifact associations still return the same recorded result/completeness. Keep
   registry, authorization, Oracle catalog and Bifrost operational; do not take down
   PostgreSQL globally. The fixture is new bounded test work, not an existing SDK
   control. Raw SQL stays out of SDK journeys. Also inspect that the recorded-read
   owner has no tracking registration-query dependency or fallback. This proves
   executable independence rather than merely documenting it.
6. **One owner on every shipped surface** — approved revision 7, REQ-007/009,
   FIND-TASK-003-1/2/3/5/8. Extend existing HTTP, MCP and CLI tracking journeys with
   filtered/ranked search, complete-only exclusion and cursor continuation using
   recorded results. Keep exact identity/read-only behavior and stable error
   assertions. Preserve foreign-tenant empty/not-found and denied-operation behavior
   through the shared owner. Do not duplicate the entire predicate matrix on every
   adapter or add new binaries. Schema/catalog assertions prove dispatch uses the
   same typed request and result contracts.

   **Evidence (behavior PASS; TDD NOT_APPLICABLE: adapters dispatch to the already-corrected owner, so the extensions passed on first run).** Assertions: `crates/wyrd/wyrd-testing/tests/bifrost/server/experiment_tracking.rs::a_plain_http_caller_records_and_reads_a_trial` (C5 run 8698c917-dc42-40b5-ac91-2db87d556615), `crates/wyrd/wyrd-mcp/tests/bifrost/mcp/experiments.rs::an_agent_records_and_reads_a_trial` (C6 run cb44d796-69ab-4381-8ce7-03dfe9c991ea), `crates/wyrd/wyrd-cli/tests/experiment_journey.rs::experiment_commands_record_and_read_a_trial` (C7, `test result: ok. 1 passed`). Each ranks three trials by latest `auc`, pages the two complete ones one Run a page to exhaustion while a stronger running trial stays out, shows that trial first with pending included, has a cursor refused by another search (`WYRD_EXPERIMENT_422_INVALID_INPUT`, field `cursor`), and re-ends with the same status (same `ended_at`) and another (`WYRD_EXPERIMENT_409_STATUS_CONFLICT`). Existing viewer-denied and unauthenticated assertions are unchanged; foreign-tenant empty/not-found stays in the Rust journey `runs_are_found_by_what_they_recorded`. Typed contracts: the MCP tools are declared as `tool::<RunQuery, Page<RunSummary>>` etc. in `wyrd-server/src/mcp/experiments.rs` and the CLI decodes the same `wyrd-spec` types; no separate schema assertion was added.
7. **Query failures remain honest** — approved revision 7, REQ-005/007/009. At
   the existing server/Oracle test tier, force failure after schema or a result batch:
   tracking does not return a successful truncated page or complete Run. Exercise
   degraded source visibility: it cannot certify recording-complete. Reuse existing
   server query fault controls at their owning tier; no SQL/history fallback or
   silent retry with another engine. A selective missing-row fixture belongs at the
   projection/server seam; `hold_publications` controls verification Artifact
   publication and must not be presented as tracking/Scribe visibility control.

   **Evidence (behavior PASS; TDD PASS for the degraded absent-Run case, NOT_APPLICABLE for the fault cases, which were already honest).** Assertion: `pg_experiment_tracking::a_failed_or_degraded_query_answers_nothing_complete`: `fail_next_query_after_schema` fails search; `fail_next_query_after_batch` fails `GET /runs/{id}` with 502; with tail discovery unavailable an unpublished Run answers `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE`, a published Run reads `pending`, and complete-only search answers the same 503. RED 84160218-2b74-4d12-bdca-eb9f62bebbd3 (`left: "WYRD_EXPERIMENT_404_RUN_NOT_FOUND"`): a degraded query claimed the Run did not exist. Fix at the shared owner `Tracking::read`. GREEN d2091cb3-5287-43f5-950d-e4a4699ae23d and C4. Diagnosis of an unexpected failure while writing the test — Symptom: `get_run` succeeded after the after-batch fault. Evidence: the server trace showed 502 for the first `GET`, then a second `GET` answering 200. Cause: the client transport repeats an idempotent read and the fault fails one query. Fix site: the test's observation only (one direct authenticated request); the server was correct and no retry or timeout was changed.
8. **Admission and exact reference integrity** — FIND-TASK-003-4/5, REQ-003/004/005.
   Queue valid work, then refuse unassociated contexts, empty/oversized descriptions
   and contradictory UIDs immediately with exact catalog errors and unchanged queue.
   Valid work still delivers and ends. Valid associations queued earlier, already
   delivered and preserved through resume remain usable. Direct HTTP/MCP/CLI input
   retains server validation. Update the current journey that expects bad-context
   enqueue success. Tier 2/in-process writer tests plus real recording/readback.

   **Evidence (behavior PASS; TDD PASS for client admission, VIOLATED for the server's direct-request UID check, which had no clean RED).** Assertions: `crates/shared/wyrd-client/src/experiments.rs` tests `unassociated_context_is_refused_and_queued_work_still_ends`, `a_context_is_usable_once_queued_delivered_or_resumed`, `invalid_description_is_refused_before_it_is_queued`; journey `experiment_tracking::refused_records_leave_history_unchanged` (refused when logged, valid work ends, resumed handle keeps its association, a direct `experiments.record` with a mistaken UID answers 422, history and description unchanged). RED 4d6bc867-1b38-4624-875c-6611bf31f474 (3 failed: description, unassociated context, never-associated Card accepted when logged); GREEN 095a8d12-223e-4c03-81a6-78befd22cb09, journey 87eefd57-999c-4b72-b1be-462926655ff9; final C8 run 6b0738d9-9ed3-41f3-a8b4-dbb1fd8f0691 and C3. Client and server share `wyrd_spec::experiment::associated_context`. Contract addition: resume answers `ResumedRun` (the Run plus `contexts`) on HTTP, MCP, CLI and client. Limit: a handle that queued an association without a UID cannot detect locally a sample naming another Card's UID for that reference; the server refuses it at delivery.
9. **Split writes do not succeed early** — FIND-TASK-003-6, REQ-002/005/009. At the
   existing outbox seam force one multirow FencedRows write into multiple streams:
   first success followed by terminal refusal must fail the waiter/drain; later
   transient refusal retains retry and cannot acknowledge early. After recovery,
   all accepted rows appear once under stable identity. One focused real recording
   seam/journey proves permanent partial rejection cannot return successful end.
   Keep nonblocking audit/fence users intact and terminal expected counts unchanged
   on idempotent replay. No synthetic host load or broad fault campaign.

   **Evidence (behavior PASS; TDD PASS at the outbox seam; the real-seam test was written after the fix and checked by mutation).** Assertions: `wyrd-server/src/scribe_outbox.rs` tests `a_split_recording_is_not_acknowledged_after_a_later_stream_is_rejected`, `a_split_recording_is_acknowledged_only_once_every_stream_is`; `pg_experiment_tracking::a_partially_rejected_recording_does_not_end_the_run` (64 KiB Scribe frame limit, one oversized parameter: `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE`, Run still running). RED 7fe949f1-4f69-4421-8ce0-d6449a0daa0f (both acknowledged early); GREEN 15e57a0d-f191-433e-a657-ab78ab0744b5; regression 215af59f-0a05-47ff-968a-91c2604dfcd5 (70 passed); mutation with the pre-fix outbox: run cc7fd71c-a313-4bc3-b233-cd0e9c6161f0 fails with the Run ended `Finished`; final C2 and C4. Moved wait: a fenced-rows waiter is now notified after every stream of its submit is acknowledged instead of after its first; this is the existing Scribe acknowledgement boundary. No wait was added and audit and other frames are unchanged. Benchmark: see C10.
10. **Approved Rust calls and public contract** — FIND-TASK-003-7/8/9. Exercise
    `client.experiments()`, specified read-only handle metadata and borrowed typed
    parameter/metric batches through the Rust journey. Fetch served OpenAPI and
    connect actual 400 closed-shape refusal to its declared operation status/code.
    Verify same-status end success and different-status conflict agree with MCP,
    client and CLI descriptions; document eventual first-read visibility. Regenerate
    machine-readable docs. Remove only the new redundant CLI path attribute and
    rerun the exact existing CLI journey. No historical RED or new guide required.

    **Evidence (behavior PASS; TDD PASS for the OpenAPI declaration, NOT_APPLICABLE for signatures and documentation).** `WyrdClient::experiments()`, `ExperimentRun::run_name()`/`status()`, and `log_metrics(&[Metric])`/`log_parameters(&[Parameter])` are used by every Rust journey (C3; `stopped_trial_resumes_and_ends_once` asserts the metadata on the started and the resumed handle). OpenAPI: `crates/wyrd/wyrd-server/tests/integration/pg_openapi_contract.rs::tracking_operations_document_their_closed_shape_refusal` sends a closed-shape violation to the six operations that decode a body or query and checks the served document lists `WYRD_SPEC_400_VALIDATION` under their 400; RED c6f67ea2-ec66-44b3-a223-1b4f669f2313 (`post /v1/experiments/runs documents a 400 response`), GREEN 4e7b165c-a03e-4e56-8646-6e4ca53fbd64 and C4. `GET /runs/{id}` and resume decode only a free-string Run id and declare no 400. End-status and first-read wording corrected in the MCP tool descriptions, client rustdoc, `docs/src/content/docs/reference/experiment-commands.md` and `mcp-tools.md`; `docs/public/llms-full.txt` regenerated; behavior agrees with scenario 6. The `#[path]` attribute is deleted from `crates/wyrd/wyrd-cli/tests/cli.rs` and C7 passes.

## Test owners, runners and evidence

Use the existing task owners in `mise.toml` and `TESTING.md`, scoped to the affected
behavior. No new integration target is needed:

| Boundary | Existing owner / runner |
|---|---|
| Canonical schema | `vala-bifrost-redux` inline table test; `test:bifrost:integration:redux` owner |
| Recorded query/projection and outbox | `wyrd-server` owning inline modules; `test:wyrd` owner with exact focused `--lib` nextest selection. `test:bifrost:integration:server` applies only if a selected existing integration target actually owns a new seam, not to inline tests. |
| Scientist and >1,000 history journeys | `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs`; `test:rust-sdk:journey` owner, package `wyrd-ai` |
| Missing coordination row / HTTP / query fault seam | Existing `wyrd-testing` server/Oracle targets and scoped server fixtures; `test:bifrost:journey:server` / `test:bifrost:journey:oracle` owners |
| MCP | Existing `wyrd-mcp` `mcp` target; `test:bifrost:journey:mcp` owner |
| CLI | Existing `wyrd-cli` `cli` target; `test:cli:journey` owner |
| OpenAPI | Existing served-document suite; `test:principals:integration` owner |
| Client admission | `wyrd-client` owning inline tests; exact focused selector with no external credentials |

Reuse the exact current selectors and managed Postgres/migration wrapper recorded
in the [original execution report](../TASK-003-20261121-01/verification.md).
Confirm and record new selectors before RED; do not invent test names here.
Repository-managed Postgres has distinct platform/tenant roles; server-tier SQL
fixture work uses its proper capability. Cargo commands run sequentially.

Run Rust format/lints, dependency and tenant-isolation checks, schema/projection
checks, generated contract checks and affected documentation/SDK checks. Preserve
valid unchanged evidence; the original GREEN results do not prove revision-7
behavior. Keep full integrated journey suites and broad `gate` for change review.

Record representative query plans, bounded result/memory behavior and latency for
the corrected search with increasing history; inspect that relational filters and
limits execute in Bifrost without a whole-history client collection. Do not invent
a throughput target. If Oracle/Scribe hot-path code changes, list every moved/added
PostgreSQL/Scribe/storage/Vault wait against its sanctioned boundary and provide
the required full clean `mise run bench:l1:bifrost` VALID comparison against the
newest compatible experiment/host history; smoke/subset/dirty runs are not that
evidence. No new wait or tracking-specific benchmark subsystem is authorized.

Append actual RED/GREEN/assertion locations and limits to these scenarios during
implementation. Return implementation evidence to the maintainer; do not launch
another review, commit, push, merge or deploy from this task.

### Commands run (candidate c39d531cd; the maintainer asked for commits)

- C1: `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/tracking_tables_match_the_approved_schema/)'`
- C2: `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/^components::experiments::/) | (test(/^scribe_outbox::/) - test(/pg_/))'`
- C3: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(/^experiment_tracking::/)'"`
- C4: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --features test-support --test integration --test-threads=1 -E 'test(/^pg_openapi_contract::tracking/) | test(/^pg_experiment_tracking::/)'"` (4 passed; the whole `pg_openapi_contract` suite also passed, run f05522bd-8492-4f94-b836-c1c5e934ca49, 29 tests with C4's)
- C5: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(/a_plain_http_caller_records_and_reads_a_trial/)'"`
- C6: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/an_agent_records_and_reads_a_trial/)'"`
- C7: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo test --locked -p wyrd-cli --test cli -- --nocapture --test-threads=1 experiment_journey::experiment_commands_record_and_read_a_trial"`
- C8: `mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(/^experiments::/)'` (9 passed)
- C9: `mise run fmt`, `mise run lints`, `mise run check:deps`, `mise run check:tenant-isolation`, `mise run codegen:check`, `mise run docs:check`, `git diff --check`: all exit 0.
- C10: `mise run bench:l1:bifrost` at clean c39d531cd, exit 2. `writes-parquet` is VALID; `hot`, `parquet` and `ui-sql` are INVALID for `host.busy` (other processes on the host used 20–43% of its CPUs; `parquet` and `ui-sql` were refused before admitting any workload), so the required whole-suite VALID comparison is **not met**. Records are under the untracked `benchmarks/history/bifrost/*/2026112117*-c39d531cd.json`. The VALID write record against the newest history record (1cbe26031, 2026-11-20, same host), median of three repetitions, this run (history):

  | Step | client p50 ms | client p99 ms | CPU µs per row |
  |---|---|---|---|
  | otlp-spans-c1 | 12.12 (11.43) | 25.91 (17.11) | 20.85 (16.23) |
  | otlp-spans-c64 | 86.23 (119.75) | 207.80 (247.51) | 22.07 (19.69) |
  | otlp-spans-1k-c1 | 25.44 (22.34) | 42.33 (35.29) | 45.63 (38.82) |
  | otlp-spans-1k-c64 | 194.30 (242.41) | 359.02 (367.17) | 53.16 (43.55) |
  | otlp-logs-c1 | 12.47 (10.89) | 23.95 (17.54) | 20.06 (19.01) |
  | otlp-logs-c64 | 99.89 (170.67) | 215.77 (478.45) | 28.83 (29.50) |
  | native-write-c1 | 13.92 (14.51) | 109.83 (241.42) | 1.60 (1.55) |
  | native-write-c64 | 415.52 (420.74) | 1144.16 (1728.88) | 2.04 (3.00) |

### Search plan, bounded result and latency

Measured with a temporary, uncommitted test in the `history.rs` fixture: production
`HistoryReader::select_sql` (complete-only, limit 10) over one Experiment whose Runs each
hold a start revision, one metric row and a terminal revision, one batch per table,
debug build. The query returned 10 rows at every size.

| Runs in the Experiment | Returned | Elapsed |
|---|---|---|
| 100 | 10 | 131 ms |
| 1,000 | 10 | 148 ms |
| 10,000 | 10 | 688 ms |
| 100,000 | 10 | 5,497 ms |

`EXPLAIN ANALYZE` at 1,000 Runs: a filter on `experiment_card_uid` at each scan, a
`BoundedWindowAggExec` selecting each Run's latest revision, hash aggregates counting
visible rows per Run, hash joins on `run_id` (no nested-loop or cross join), then
`SortExec` with `fetch=10` under `SortPreservingMergeExec fetch=10`. Filters, ordering
and the limit run in the engine and the server decodes only the page. Limit: every
search reads the selected Experiment's whole history, so cost grows linearly with it;
there is no measurement against a published Iceberg table.
