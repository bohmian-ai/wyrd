# TASK-003 invariant review

Subject: `9ab076082308055da7bba61f51460350adfdb175...c1119d57e2fa4e722e08f0fe4c9d801157722bba`, approved SPEC-verification-agent-evidence-context revision 6; original `tasks/TASK-003-experiment-tracking-core.md`. HEAD remained the candidate during this inspection. This is discovery, pending independent validation.

Scope: shared-client bounded writer, sparse delivery, retries, lifecycle/drain/Drop, server recording transitions and completeness, and their actual assertions. Read the cumulative diff directly. Governing references: root AGENTS, task-review skill, spec REQ-001–005/009 and recording terms, architecture/wyrd-design.md Experiment, architecture/bifrost-design.md Experiment tracking history, maintainer style, and TESTING. Python/TypeScript managed cleanup and hardware/publication are TASK-004 scope. No CodeGraph index exists.

## Findings

### INV-1 — INCORRECT: unassociated metric contexts are accepted into the local queue

- Authority: REQ-003 requires matching-kind exact Model/Data references associated with the Run, including an association queued earlier on the same handle, and says invalid references fail before enqueueing. REQ-004 requires recording validation before enqueueing. TASK-003 scenario 4 explicitly says invalid inputs cannot enqueue.
- Locations: `crates/shared/wyrd-client/src/experiments.rs:509–522` validates `Metric` shape then queues it; `ExperimentRun::open:457–479` retains no associated-context state; `Metric::validate` in `crates/wyrd-spec/src/experiment.rs:405–419` checks only kind/value/step/name. `Tracking::recorded` at server `service.rs:992–1002` performs membership validation only during delivery.
- Starting state/trigger: scientist has an open Run and calls `log_metric` with a structurally valid exact Model reference that this Run has never linked. This is already a concrete supported negative path in `sdks/wyrd-sdk-rust/tests/integration/experiment_tracking.rs:762–773`.
- Expected: the logging call refuses the metric immediately, queues none of that call, and leaves prior valid queued records deliverable; a previously queued valid association is usable immediately. Resume must preserve validity of already associated contexts.
- Actual: `log_metric` returns success; the cited journey explicitly asserts `expect("the queue accepts locally")`. Periodic delivery/end later encounters server 422 and stops the writer. If the invalid record shares a batch with previously valid records, the whole batch fails and those valid records do not reach history.
- Evidence: direct control-flow inspection and the journey's explicit assertion of the contrary behavior. The existing invalid-record unit test tests malformed shape, reserved labels and escaping paths, not association membership. No review execution was performed.
- Smallest correction: put association-aware admission in the existing shared Rust writer/handle, retaining accepted and locally queued exact contexts and seeding resumed handles from authoritative Run associations. Preserve server validation and association-before-metric delivery; no new lease, ledger or public flush. Change the journey to require immediate refusal while subsequent valid recording and end still succeed; add focused writer checks for queued association success and whole-call refusal. This is a behavior fix, not merely missing proof.

### INV-2 — INCORRECT: description updates bypass validation before enqueueing

- Authority: REQ-004 requires recording input validation before enqueueing; REQ-007 allows description changes while running. The shipped common request validator defines the accepted description contract.
- Locations: `crates/shared/wyrd-client/src/experiments.rs:582–584` queues `description.into()` with no check. The delivery path at `Writer::deliver:773–777` sends directly through HTTP and does not call `RecordRunRequest::validate`. The server calls it at `service.rs:809`; `crates/wyrd-spec/src/experiment.rs:710–711,1212–1219` rejects empty or over-4096-character descriptions.
- Starting state/trigger: on a running Run, queue a valid metric and call `set_description(Some(String::new()))` or an over-limit description.
- Expected: immediate invalid-input error and no queued metadata change; the existing valid metric can deliver and the Run can finish.
- Actual: setter returns success and queues an invalid change. Server rejects the containing batch, delivery stores a permanent error and end fails, potentially taking unrelated valid buffered data with it.
- Evidence: deterministic source trace; existing `invalid_record_is_never_queued` covers labels, metrics, parameters and associations but has no description case. No review execution was performed.
- Smallest correction: reuse the authoritative description validation at the shared-client setter before queue mutation, avoiding a duplicate independent length policy. Add empty/over-limit refusal to the existing focused writer test and assert valid buffered records still deliver and the Run ends. No transport or lifecycle redesign is needed.

## Verified structure and existing proof

- `ExperimentRun` owns one explicit Run identity; consumes itself at `end`; `Drop:445–450` only aborts its task. Existing unit `drop_neither_waits_nor_ends_the_run` waits for actual in-flight IO then checks no end request, and the lifecycle journey checks resume/finish/fail/kill/conflicts.
- `Writer::enqueue:717–739` accounts waiting plus in-flight records; collection calls validate every record before extending the queue. `full_queue_refuses_the_call_and_keeps_what_it_held` asserts whole-call refusal and later delivery of only previously accepted samples.
- Periodic `tokio::time::interval` wakes without another logging call. Queue extraction prioritizes associations and will not send metrics until all queued associations have entered batches. The Tier-1 sparse-writer journey observes one metric before end and distinct repeated samples/contexts/latest ordering.
- Deferred 429/502–504 batches retain the same request object/idempotency key. Permanent errors are saved and returned by subsequent calls/end. `deferred_batch_is_resent_under_the_same_identity` checks exactly two equal request bodies; `refused_delivery_fails_the_next_call_and_the_end` checks exact catalog error and no end request.
- `end` sets closing, wakes delivery, awaits it, checks saved failure, and only then calls the terminal endpoint. The server's terminal operation sets a closed sequence; read completeness checks visible terminal revision and metric/parameter/association counts. Existing code does not claim analytical visibility at successful end.
- SQL registration commits before Scribe staging; operation batch identities derive from Run/sequence and frame destination; ack fires only on acknowledged Scribe frames. A timeout/refusal is exposed and retry uses the same operation. No multi-writer guarantee or abandoned local-buffer recovery was inferred.
- Exact final-drain attempt count is an internal constant, not a requirement in REQ-002/005 or the architecture. The existing test asserts failure, unchanged retry bodies and no end request. Its lower-bound count and test timeout can detect an unbounded drain, as the task mutation record confirms. Not pinning exactly five attempts is not a blocking finding by itself.

## Evidence and limits

The task records C1/C2/C3/C4/C5/C6/C7/C8/C9 and gates as passing, bound by the handoff to this candidate. This specialist inspected actual assertions and source but ran no Cargo commands (the orchestrator owns sequential execution). The orchestrator independently reran all six writer tests under exact fully qualified selectors in one OR expression: all 6 PASS, nextest run `821a4bdd-9330-43e0-9182-7aaca3f35b9f`. Those passing assertions do not cover the two concrete admission defects above. Useful exact focused execution: `mise exec -- cargo nextest run --locked -p wyrd-client --lib -E 'test(=experiments::tests::invalid_record_is_never_queued)'`, and analogous exact selectors for `full_queue_refuses_the_call_and_keeps_what_it_held`, `refused_delivery_fails_the_next_call_and_the_end`, `final_drain_failure_is_reported_and_the_run_stays_open`, `deferred_batch_is_resent_under_the_same_identity`, and `drop_neither_waits_nor_ends_the_run`.

TDD: VIOLATED for scenarios 2–4 and non-test-first parts of scenario 5 as recorded. Later mutation checks strengthen assertions but do not repair history; no retrospective RED or production churn is requested.

Skipped: no live fault injection, benchmark, or full gate rerun; no source changed. The concrete admission defects above remain pending independent validation.
