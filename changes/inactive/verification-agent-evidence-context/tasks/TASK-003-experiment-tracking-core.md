---
id: TASK-003
kind: implementation
status: complete
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-007, REQ-009]
depends_on: []
---

# Record and query Experiment Runs through the shared Rust client

A scientist can start two independent trials, see step metrics while they run,
finish or resume unfinished work, and query exact comparable results. This task
owns server behavior and the shared Rust client; TASK-004 supplies the complete
Python/TypeScript recording experience and publication/sampling helpers.

## Flow and owners

Use the [public interface](../spec.md#public-tracking-interface-appendix),
[schema appendix](../spec.md#schema-appendix-agreed-tracking-history),
[storage design](../design/experiment-storage.md) and
[simple lifecycle](../design/remaining-mechanics.md#1-approved-simple-run-lifecycle).
Extend the existing Cards and Run identity/registration owners, server request/
authorization handlers, Bifrost built-in catalog/recording/query owners and
wyrd-client. The existing observe Run construction does not register a tracking
trial: add the explicit tracking workflow without changing ordinary observe Run
semantics. ExperimentSpec currently authors membership/summaries; replace those
with derived tracking projections, not a second mutable registry.

Inputs are ordinary exact Experiment/Repository/Model/Data Cards, validated typed
tracking records and explicit Run lifecycle operations. Add the four approved
tenant-local built-ins through vala-bifrost-redux/src/tables/mod.rs and its catalog,
Scribe and Oracle owners. Preserve exact fields/types/nullability/managed columns,
Variant values and storage.objects authority. Registration stores only lifecycle
metadata. No admission ledger, multi-writer coordination or analytical SQL mirror.

The shared client provides consuming StartRun builder, typed Metric/Parameter,
bounded periodic delivery and explicit awaited end. Keep synchronous enqueue and
async IO distinct. The task includes Rust SDK exports and all shipped HTTP/MCP/CLI
tracking consumers, errors/schemas/docs and their journeys. Python/TS schema/Card
projections affected here update mechanically; their ergonomic recording wrappers
belong to TASK-004. Outputs are the real recording/read paths and exact Run queries
consumed by TASK-004/005; associations can link already registered Cards now.

## Acceptance scenarios, in implementation order

Append actual assertion locations, focused commands, RED/GREEN and limitations.

1. **Start, record, finish, read** (REQ-001–005, REQ-009). Through the public Rust
   client and real WyrdTestServer/Postgres/Bifrost, start a named Experiment trial,
   log a parameter and step metric, end, then read through the public query path.
   Observe exact Experiment/Run identity, values and honest pending/complete state;
   no read implicitly starts a writer. Current missing tracking resource should
   fail first. Add a second fresh trial, exact-ref start/missing-name declaration,
   explicit parent/child and independent histories; invalid/missing/closed parent
   cannot create a child or retarget an exact Experiment. Tier 1 journey; schema
   types/managed-column uniqueness also have canonical Tier 2/static proof.
   - **Assertions:** `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs` `trial_records_and_reads_back` (identity, values,
     pending then complete, reads start no writer) and
     `trials_are_independent_and_parents_are_explicit` (second trial, exact-ref
     start, missing-name declaration, parent/child, invalid/missing/closed parent).
     Schema: `crates/vala/vala-bifrost-redux/src/tables/experiments.rs`
     `tests::tracking_tables_match_the_approved_schema` (C6).
   - **RED:** C1 selector `trial_records_and_reads_back`, before server code: the
     start request failed because the server had no tracking resource (the exact
     failure text was not retained). **GREEN:** C1.
   - **Status:** PASS. TDD: test-first.
2. **Observe an active sparse writer** (REQ-003, REQ-005). Log one metric and make
   no further logging call. Bounded public reads eventually see that step before
   end, without flush; later steps and repeated samples retain history/context and
   latest ordering. Local acceptance is not advertised as durable/visible. A
   controlled saturation/delivery failure is explicit with no silent loss, including
   final drain failure. Tier 1 client/server readback plus Tier 2 bounded-writer
   scheduling/error tests; no arbitrary sleep or fabricated visibility hook.
   - **Assertions:** `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs` `running_trial_is_readable_before_it_ends` (one
     logged metric read before end with no flush, later steps, repeated samples,
     contexts, latest ordering). Tier 2 in `crates/shared/wyrd-client/src/experiments.rs`
     `tests::full_queue_refuses_the_call_and_keeps_what_it_held`,
     `refused_delivery_fails_the_next_call_and_the_end`,
     `final_drain_failure_is_reported_and_the_run_stays_open`,
     `deferred_batch_is_resent_under_the_same_identity` (C2).
   - **RED:** none recorded; the tests were written after the behavior.
     **GREEN:** C1, C2.
   - **Assertion strength (mutation, each reverted):** the queue bound disabled
     fails `full_queue_refuses_the_call_and_keeps_what_it_held`; `end` ignoring a
     stopped delivery fails `refused_delivery_fails_the_next_call_and_the_end`; an
     unbounded final drain fails `final_drain_failure_is_reported_and_the_run_stays_open`
     (one extra attempt does not: the test bounds the drain, not its exact
     count); a fresh identity on resend fails
     `deferred_batch_is_resent_under_the_same_identity`; latest ordered by lowest
     step fails `running_trial_is_readable_before_it_ends`.
   - **Diagnosis (unexpected failure in this journey).** Symptom: metric points read
     back with no Model/Data context. Evidence: the record trace showed contexts
     populated, and a read 194 ms later decoded `contexts=[]` beside rows carrying
     Card UIDs. Cause: `Tracking::read` loaded the registration row before the
     Bifrost history, so a read that straddled a record named newer rows with an
     older row. Fix site: `Tracking::current` in
     `crates/wyrd/wyrd-server/src/components/experiments/service.rs`, history first
     and registration second, shared by read, get, resume, start replay, search,
     metric history and artifacts. A read-only diagnostician given only the command,
     trace and diff reported the same cause and site.
   - **Status:** PASS. TDD: VIOLATED (tests after behavior).
3. **Close and sequentially resume correctly** (REQ-001–004). After accepted
   records, stop the first writer without claiming success and resume the same
   unfinished Run. Preserve metadata, parameters and outputs; lost local buffer is
   not promised recovered. Finish/fail/kill transitions, same-status end replay,
   conflicting terminal end and post-terminal write/resume yield their specified
   results. Rust Drop does not perform blocking completion. Tier 1 lifecycle and
   Tier 2 delivery tests; do not manufacture simultaneous writers or leases.
   - **Assertions:** `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs` `stopped_trial_resumes_and_ends_once` (resume keeps
     metadata, parameters and a recorded output, finish/fail/kill, same-status end replay, conflicting
     end, post-terminal write and resume). Tier 2:
     `experiments::tests::drop_neither_waits_nor_ends_the_run` (C2).
   - **RED:** none recorded. **GREEN:** C1, C2.
   - **Assertion strength (mutation, each reverted):** a conflicting terminal end
     accepted fails `stopped_trial_resumes_and_ends_once`; a Drop that waits and
     ends fails `drop_neither_waits_nor_ends_the_run`.
   - **Status:** PASS. TDD: VIOLATED (tests after behavior).
4. **Validate and retry without changing history** (REQ-003–005, REQ-009). Use
   valid typed records, including Int64 edges and exact Model/Data context, then
   malformed values/timestamps/steps/references and an immutable-parameter conflict
   after resume. Invalid inputs cannot enqueue. Replaying an accepted transport
   operation preserves row counts; changed content with that identity conflicts.
   Distinct repeated samples remain distinct. Tier 2 validation/retry faults and
   Tier 1 real recording readback. No eventual query is a conflict-control shortcut.
   - **Assertions:** `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs` `refused_records_leave_history_unchanged` (Int64
     edges, exact contexts, parameter conflict after resume, distinct repeated
     samples). Tier 2: `experiments::tests::invalid_record_is_never_queued` (C2) and
     `crates/wyrd-spec/src/experiment.rs`
     `tests::typed_records_validate_values_steps_and_contexts`,
     `a_decoded_batch_cannot_bypass_validation`,
     `sources_paths_ends_and_queries_are_bounded` (C7). Replay keeps one row and
     changed content conflicts on every consumer: HTTP
     `a_plain_http_caller_records_and_reads_a_trial` (C4), MCP
     `an_agent_records_and_reads_a_trial` (C3), CLI
     `experiment_commands_record_and_read_a_trial` (C5).
   - **RED:** none recorded for the Rust journey. **GREEN:** C1–C5, C7.
   - **Assertion strength (mutation, each reverted):** a changed fixed parameter
     accepted fails `refused_records_leave_history_unchanged`. Removing the
     metric check before queueing first survived `invalid_record_is_never_queued`,
     which covered only a label; the test now also refuses a decoded invalid
     metric, parameter and association, and removing any one check fails it.
   - **Status:** PASS. TDD: VIOLATED (tests after behavior).
5. **Search exact comparable results** (REQ-007, REQ-009). Record two Runs with
   different parameters, labels, metrics/contexts, associations and producing source.
   Public reads exercise the spec's AND filters, explicit latest-finished/complete
   versus best direction, null/missing metrics and bounded paging/cursor stability.
   Metadata changes do not redeclare Experiment. Producer commit remains distinct
   from review PR; absent provenance stays absent and URI is not fetched.
   Tier 1 Rust/HTTP/MCP/CLI consumers, plus query-projection Tier 2 tests. Foreign
   tenant and denied source access return no records/bytes (security authority).
   - **Assertions:** `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs` `runs_are_found_by_what_they_recorded` (default
     order, AND filters, metric predicates including `ne` on a missing metric,
     Card and role filters, source repository and commit, latest versus best in
     both directions, paging, cursor reuse refused, source read back with an
     unfetched URI, Experiment unchanged, foreign tenant empty and 404, a key with
     no roles refused). HTTP, MCP and CLI: the C4, C3 and C5 journeys search with
     `statuses`, `include_pending` and a metric predicate. Ordering and cursor:
     `components::experiments::service::tests::unfinished_runs_sort_after_finished_ones`,
     `best_follows_the_direction_and_missing_metrics_are_last`,
     `a_cursor_round_trips_and_a_forged_one_is_refused`,
     `a_value_that_is_not_a_number_has_one_position` (C8). Query projection
     (Tier 2, C9): `components::experiments::history::tests::latest_is_the_highest_step_then_newest_per_series`
     and `history_pages_in_recording_order_within_a_context` run the reader's
     own SQL on the query engine over rows the writer stages and decode them
     with the reader's decoder.
   - **RED:** C1 selector `runs_are_found_by_what_they_recorded` failed on the
     default order only (Runs came back newest started first); the filters already
     existed. MCP: `experiments.start` absent from the catalog. CLI:
     `unrecognized subcommand 'experiment'`. HTTP, C8 and C9: none, the behavior
     existed. **GREEN:** C1, C3, C4, C5, C8, C9.
   - **Limitations:** review PR distinct from producer commit is asserted only as
     the stored source carrying a commit and no PR field; no review PR is recorded
     in this task. C9 reads an in-memory table in the metrics table's
     staged schema, with the ingest time column added by the test; the Iceberg
     scan and the catalog's managed columns are exercised by the Tier 1 journeys.
   - **Status:** PASS. TDD: default order, MCP and CLI test-first; the rest after behavior.

## Verification owners and runners

Use wyrd-client/Rust SDK journey owners with real WyrdTestServer; Bifrost built-in
schema/projection tests belong to vala-bifrost-redux. Extend existing server/MCP/CLI
capability binaries instead of a disconnected fake tracking store. Existing runners:
`mise run test:rust-sdk:journey`, `mise run test:bifrost:journey:server`,
`mise run test:bifrost:journey:mcp`, `mise run test:cli:journey`,
`mise run test:bifrost:integration:redux`, and focused client/server unit tests.
Record new test names/selectors before RED. Required checks: Rust format/lints,
check:deps, check:tenant-isolation, codegen:check and any changed SDK projection
checks. No platform sampler, UI, or custom public sequence/end protocol here.

## Evidence

Commands, each run under `scripts/postgres/with-test-postgres.sh` with migrations
where it needs Postgres. All GREEN at the last commit.

- **C1** `cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(/^experiment_tracking::/)'`: 6 passed.
- **C2** `cargo nextest run --locked -p wyrd-client --lib -E 'test(/^experiments::tests::/)'`: 6 passed.
- **C3** `cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all`: 52 passed, including `experiments::pg_tests::an_agent_records_and_reads_a_trial`.
- **C4** `cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(=experiment_tracking::a_plain_http_caller_records_and_reads_a_trial)'`: 1 passed.
- **C5** `cargo test --locked -p wyrd-cli --test cli experiment_journey -- --test-threads=1`: 1 passed; `cargo nextest run --locked -p wyrd-cli --lib -E 'test(/^experiment::tests::/)'`: 1 passed.
- **C6** `mise run test:bifrost:integration:redux`: 1038 passed.
- **C7** `cargo nextest run --locked -p wyrd-spec --lib`: 797 passed, including `card::experiment::tests::run_membership_and_summaries_are_not_authored` (RED first: an authored `run_refs` decoded and was dropped).
- **C9** `cargo nextest run --locked -p wyrd-server --lib -E 'test(/^components::experiments::history::tests::/)'`: 2 passed.
- **C8** `cargo nextest run --locked -p wyrd-server --lib -E 'test(/^components::experiments::service::tests::/)'`: 4 passed.
- Checks: `mise run fmt`, `lints`, `check:deps`, `check:tenant-isolation`, `codegen:check`, `py:lints`, `py:typecheck`, `ts:napi:check`, `ts:typecheck`, `ts:lints`, `docs:check`, and `git diff --check` over `crates sdks docs`: all pass.

Reuse and deviations:

- Run registration is one Postgres row in the existing Run owner with a `state`
  JSONB (start hash, labels, source, parameter digests, metric contexts); history
  lives only in the four Bifrost tables. No admission ledger or SQL mirror.
- Search filters and sorts in memory over at most 1,000 candidate Runs
  (`SEARCH_SCAN`, marked in code) and reads histories with sequential queries;
  one `cards:read` check covers a search.
- The CLI writes take the typed request documents, so `wyrd_client::Experiments`
  gained one-shot `start`, `resume`, `record` and `end`; `start_run` and
  `resume_run` go through them. MCP and HTTP share `Tracking`.
- `ExperimentSpec` lost `run_refs`, `summary_metrics` and `best_run_ref` and now
  refuses unknown fields like the other Card specs; `MetricEntry` had no other
  user and was removed. Python and TypeScript authoring projections follow.
  The UI brand render notes under `wyrd-ui/brand` still describe the old fields.
- Hardware recording is carried on the wire but no producer records it here.
- The client validates record shape and leaves context existence to the server.
- The GitHub connection step three Rust journeys repeated is now one
  `Deployment::connect_github` in the journey support module.
- Docs: the MCP tools reference, the `wyrd experiment` command reference
  (`reference/experiment-commands.md`, its commands and refusals are the ones
  the CLI journey runs) and the generated error reference cover tracking; HTTP
  is the server's own OpenAPI document. No guide page: a guide needs a
  journey-tested example file, which belongs with the Python and TypeScript
  recording experience.
- The query-projection tests sit in the server module that owns the projection
  SQL, on the query engine as the drift projections are tested;
  `vala-bifrost-redux` cannot link the server to run that SQL.
