---
id: TASK-009-R1
kind: remediation
status: ready
spec: SPEC-tool-discovery
spec_revision: 2
requirements: [REQ-033, REQ-034, REQ-035]
original_task: ../../tasks/TASK-009-compact-mcp-discovery.md
findings: [FIND-TASK-009-1, FIND-TASK-009-2, FIND-TASK-009-3, FIND-TASK-009-4]
---

# Preserve discovery schemas and hosted resource limits

## Subject and outcome

Original task: [TASK-009](../../tasks/TASK-009-compact-mcp-discovery.md).
Approved contract: [SPEC-tool-discovery revision 2](../../spec.md).
Reviewed base: `e4267375016073e74462c74babf1c6be0b6b669a`.
Reviewed candidate: `c5f915fbcdbda461e997e9751a9779fdcdb12e3e`.
Validated diagnoses: [findings-validation.md](findings-validation.md).

An Agent must inspect the exact available selected-tool contract while discovery
and invocation obey the same resource boundaries. Keep the approved fixed
controls and existing execution, recording, authorization and settlement owners.
This task corrects four validated gaps; it does not redesign discovery.

## Correction boundaries

1. **FIND-TASK-009-1 — discovery result bounds (REQ-035).**
   `vala-verify/src/blocks/tools.rs` answers search/describe as `Answer::Found`
   without the existing result-byte cap applied to invoked tools. The existing
   provider-growth fixture configures 1,024 bytes but successfully receives a
   20-entry page with a source-derived lower bound of 2,151 bytes. Enforce the
   session's existing result ceiling at the shared hosted control/result owner,
   reusing its bounded serialization/refusal behavior. Oversized metadata must
   fail clearly, not truncate an exact schema. Preserve one request charge,
   no underlying execution/record for discovery, and exact in-bound answers.
   Adjust only the growth fixture's page size or configured result budget as
   needed to retain its structural growth proof within the enforced limit.

2. **FIND-TASK-009-2 — external output schema (REQ-033).**
   `wyrd-server/src/verification/hosted/tools.rs` drops a discovered MCP tool's
   available `output_schema` when building `Remote`; `Remote::output_schema`
   consequently returns `{}` to the new describe path. Preserve the upstream
   optional schema in the existing attempt-pinned binding and expose it through
   existing descriptor mechanics. Preserve the established absent-schema
   convention. Do not invent result schemas or introduce result validation,
   another catalog, or another MCP connection owner.

3. **FIND-TASK-009-3 — admitted permit survives spawning (REQ-035).**
   `Invocation::spawn` creates a Tokio task without carrying the existing
   `Dispatch` task-local admitted permit. `Invocation::blocking` then cannot
   retain it for noncancellable work. Dropping the async call releases capacity
   while blocking work continues, so later calls in the same attempt can exceed
   the authored cap. Preserve admitted permit context across that boundary using
   the existing permit owner. Retain the fresh task stack, tracked-task and
   AbortOnDrop lifecycle, final workspace settlement, existing cancellation,
   one charge and underlying record/media/call-ID behavior. Do not add a second
   semaphore, scheduling system or execution registry.

4. **FIND-TASK-009-4 — mandatory documentation.**
   Add rustdoc to only the new shared catalog test helpers `entry`, `catalog`
   and `ids` in `skald-tool/src/discovery.rs`. Document `catalog`'s named
   unique-ID panic invariant. This closes root AGENTS and agent_docs/rust.md's
   explicit test-helper documentation requirement; no behavior change or
   unrelated documentation cleanup is needed.

## Observable closure and focused verification

| Finding | Required observation | Narrowest credible proof | Evidence (candidate `ac2156607`) |
|---|---|---|---|
| 1 | Oversized search pages and selected descriptions/schemas are refused before reaching provider history; each request spends once, executes/records no target, and a following in-bound answer remains exact. | Existing Vala control/session tests plus actual provider-delivery seam where needed. Retain `blocks_agent::a_grown_catalog_leaves_the_prepared_request_unchanged`. | PASS. `df572f27a`: `ControlTool` answers go through `found(max_result_bytes, …)`, which encodes through the existing `Capped` writer and refuses a value past the limit whole with the shared `over_result_limit` refusal that invocations also use; nothing is truncated. `vala-verify` `blocks::tools::tests::discovery_answers_past_the_result_limit_are_refused_whole` (`src/blocks/tools.rs`): with a 1024-byte limit, a 20-entry page and a description over 2 KiB are each refused with `the result exceeds the 1024-byte tool result limit`; each request spends once (spent 2), an in-bound search and describe then answer exactly (spent 4), and no call is recorded. Growth fixture: once the limit was enforced, `a_grown_catalog_leaves_the_prepared_request_unchanged` failed (`blocks_agent.rs:858`, the page was refused); its page size is now 5 within the limit, and it still asserts identical first requests and a cursor. C-R1, C-R2. |
| 2 | A registered controlled MCP advertises a nontrivial output schema; hosted describe returns that exact attempt-bound schema and executes no upstream tool. Changing the source definition does not mutate the accepted attempt's inspected contract. Absent schema remains supported. | Extend existing hosted external-MCP journey/fixture at the binding boundary, with repository Postgres and controlled protocol server. Reuse current pinning and refusal proof. | PASS. `ac2156607`: `Remote` keeps the upstream `outputSchema` from the attempt's single `tools/list` (`null` when absent, which describe already omits). The controlled mock declares `MLFLOW_RUNS_SCHEMA` for `search_runs` only. Python `test_a_reviewer_consumes_an_external_run_through_its_registered_server` now starts by describing `mlflow.search_runs`, `mlflow.list_artifacts`, `mlflow.search_runs` in one attempt: the exact input and result schemas, `search_runs` identical both times, `list_artifacts` without `output_schema`, one `tools/list`, no `tools/call`, no tool-call record. Limitation: the fixture server does not change its definition mid-attempt; pinning is shown by one listing per attempt plus a repeated identical describe from it. Pre-fix RED not run; the old `{}` value fails the `output_schema` assertion by inspection. C-R4. |
| 3 | Start held noncancellable work through actual hosted builtin → Invocation::spawn → Invocation::blocking; abandon its async caller while keeping the session alive. Subsequent non-code work cannot exceed the shared cap until held work ends; settlement and completion still work. | Server owner-local integration through the actual spawned boundary, reusing the existing hosted test setup. Keep existing Vala retained-permit and server extraction/workspace-settlement tests. Do not substitute a double that bypasses spawn. | PASS. `857f4a279`: `vala_verify::blocks::carry_permit` scopes the existing task-local `ACTIVE` permit into the future, and `Invocation::spawn` wraps its tracked task with it, so `blocking` takes the permit as it would inline; there is no new semaphore. `pg_hosted_artifacts::held_blocking_work_keeps_its_admission_after_its_call_drops` uses real hosted builtins, the sandbox, `spawn` and `blocking`, with FIFO inputs holding each `fs.read` in the blocking pool. With cap 2, a `code.run` program drops its unfinished `a.txt` read and completes; the next turn reads `c.txt` and runs `fs.list`; while both reads are held, the listing is recorded but unfinished after 300 ms; releasing `a.txt` admits the listing, which finishes before `c.txt` is released; the step completes and settles, and the dropped call is recorded as cancelled. RED: with `carry_permit` removed from `spawn`, the test fails at `pg_hosted_artifacts.rs:3140` (the listing had already finished, `returned_bytes: 371`). Existing tests `extraction_settles_before_workspace_release`, `a_dropped_call_stops_its_task`, `code_calls_share_non_code_concurrency`, `code_shutdown_settles_pending_host_work`, `code_host_waits_obey_deadlines_and_cancellation` and the Vala retained-permit test pass. C-R2, C-R3. |
| 4 | All three changed helpers have meaningful rustdoc and the applicable panic invariant. | Focused content review and formatting; no new runtime test. | PASS. `c5d48e291`: `entry`, `catalog` (with `# Panics` for the fixed unique-ID invariant) and `ids` in `skald-tool/src/discovery.rs` have rustdoc; checked by content review, `cargo fmt --check`, and `discovery::tests` 3/3. |

Find owning tasks in mise.toml first. Run the exact selectors for new tests and
existing affected control/growth, retained-permit and extraction-settlement tests
through mise; use existing repository-managed Postgres lifecycle for the server
and external MCP journeys. Record exact commands and candidate-bound results.
Use focused format/lints for touched owners and contract/dependency checks only
where affected. No full family journey suite, aggregate gate, benchmark, live
provider or new test harness is required by this remediation.

Commands (candidate `ac2156607`):

- C-R1 `mise exec -- cargo nextest run --locked -p wyrd-skald-tool --lib -E 'test(/discovery::tests/)'`: 3/3.
- C-R2 `mise exec -- cargo nextest run --locked -p vala-verify`: 134/134. This includes the new control test, the growth test and the retained-permit test.
- C-R3 `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && mise exec -- cargo nextest run --locked -p wyrd-server --lib --test integration -E "test(=pg_hosted_artifacts::held_blocking_work_keeps_its_admission_after_its_call_drops) | test(=pg_hosted_artifacts::code_calls_share_non_code_concurrency) | test(=pg_hosted_artifacts::code_shutdown_settles_pending_host_work) | test(=pg_hosted_artifacts::code_host_waits_obey_deadlines_and_cancellation) | test(=verification::hosted::tools::pg_tests::extraction_settles_before_workspace_release) | test(=verification::hosted::tools::pg_tests::a_dropped_call_stops_its_task)"'`: 6/6.
- C-R4 `mise run build:server && mise run py:setup`, then `scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m "integration and not identity and not local_dev" tests/integration/test_verifier_building_blocks.py -k "registered_mcp_server or external_run or mlflow"'`: 2/2. Diagnosis of the first run:
  - Symptom: a separate new describe test made the external-run journey fail with `cards_identity_unique`.
  - Cause: both tests registered the `external-desk` Service via `Probe` on the shared session server.
  - Fix site: the describe proof moved into the existing journey; no product code changed.
- Checks: `cargo fmt --check` and `clippy -D warnings` for `vala-verify` (all targets) and `wyrd-server` (lib and integration); `py:format`, `py:lints` and `py:typecheck`; `git diff --check`. The TypeScript journeys reference only control names and are unaffected.

## Preserved scope and handoff

Keep the ten/eleven public catalog, three hosted controls, unchanged authoring,
selected-schema validation, exact tool authority/source revocation, underlying
records and media/reference delivery, publication replay anchors and existing
continuation behavior. Do not restore deleted SDK capacity-driver tests or add
new CLI/SDK conveniences. Source UI TASK-008, its live GitHub proof and branch
merging do not gate this work. Integration before Experiment TASK-006 remains a
separate delivery milestone. Implement and return evidence to the caller;
review, commit, merge and push are not initiated by this remediation task.
