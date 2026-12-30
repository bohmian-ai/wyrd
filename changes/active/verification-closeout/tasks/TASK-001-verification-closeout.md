---
id: TASK-001
kind: implementation
status: review
spec: SPEC-verification-engine-closeout
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007]
depends_on: []
---

# Close out the rebuilt verification engine

Start with a Python caller reading a completed execution. Its status must
type-check and identify the result the server actually published. Correct
the admission guidance and the unreliable settlement journey in the same
PR. The [three corrections](../design/notes.md) leave production behavior
unchanged. Splitting them would repeat review and CI without unlocking a
dependent rollout. Changes 1–4 have landed. The combined evidence belongs
to final review on `main` and needs no separate implementation PR.

Include the approved packet. The maintainer requested the target-only
command in entry 5. The [optional filter](../../../../mise.toml#L103-L133)
and [usage guidance](../../../../TESTING.md#focused-rust-checks) already
exist locally. Carry those edits if absent from the base and review their
argument handling separately. Preserve unrelated work. Keep the existing
fixtures, runner setup and [read and wait limits](../../../initiatives/verification-engine/design.md#read-and-wait-budgets).
No runtime, wire, schema, migration or benchmark changes.

## Acceptance and evidence

Use this list for the [execution record](../../../implementation-execution.md#execution-record).
Record the revision or diff, actual command and selection, observations,
limitations and evidence link at the covering entry. Keep the original
[failure evidence](../design/notes.md#stalled-settlement-decision).
Entries 1–4 cover the candidate. Entries 5–7 are required for **change
acceptance after merge** and stay open at local handoff.

1. **REQ-001 · Python status.** Fix the [authored declaration](../../../../sdks/wyrd-sdk-python/python/wyrd/verify/__init__.pyi)
   shared by `status()` and `status_typed()`. Both `result_id` and
   `verifier_card_uid` are optional strings. Extend the existing
   [type-check fixture](../../../../sdks/wyrd-sdk-python/tests/typecheck/verify_contracts.py#L74-L114)
   to pin each key's value to `str` when present and `str | None` on
   `.get()`. Keep the valid status example that omits both keys so
   making either required fails type checking. Run `mise run py:typecheck`
   and the authored stub checks in `py:lints`. Exercise
   [`test_grouped_refund_changes_verdict`](../../../../sdks/wyrd-sdk-python/tests/integration/test_verify_in_real_time.py#L567-L639)
   with the real Python integration setup in entry 6. Its set of IDs alone
   could miss swapped winners. Match result IDs per execution to published
   rows and check the UID against the authorized Verifier for that execution.
   Use the existing [typed status consumer](../../../../sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py#L1236)
   and relevant omission and denial coverage. A hidden UID or pending
   result must remain omissible. Denied access must still fail. Extend
   existing assertions only where these observations are missing.

   **Evidence · 2026-12-30.** Entries 1–4 cover the working diff on
   `8a2f3264cdcd8fd0b34ae8045e32b7b4ad6f62aa`. `git diff -- crates docs
   sdks mise.toml TESTING.md examples` has SHA-256
   `fc1111489883ae773f8cefda685be7092050c8758d5c50ac9571c15d4da1424c`.

   - `mise run py:typecheck`, `py:lints` (Ruff and `check_stubs.py`) and
     `py:format:check` passed. Making either key required, one at a
     time, failed `py:typecheck` with `type-assertion-failure`. Both
     probes were reverted.
   - After `build:server`, `py:setup` and `db:migrate:inner`, pytest
     with `-m "integration and not identity and not local_dev"` under
     repository PostgreSQL passed 4 of 4:
     `test_grouped_refund_changes_verdict`,
     `test_custom_verdict_data_is_typed_on_return`,
     `test_published_evidence_resumes_the_waiting_execution` and
     `test_a_person_approves_the_pending_signoff`.
   - Assertions added: each execution's result ID, verdict and Verifier
     UID equal its own published row in order, which catches swapped
     winners. `status_typed()` keeps both keys. A waiting execution
     omits `result_id` and gains it on settling. The existing sign-off
     journey still refuses a reader without access before and after the
     job is removed.
   - Limitation: the server supplies `verifier_card_uid` to every reader
     it authorizes. No path that hides it was found, so its omission is
     proved by types only.
2. **REQ-002 · Caller guidance.** Correct the two pages, sequence and
   runtime header [named in the spec](../spec.md#what-changes). Inspect
   rendered text, playback and text alternative for staging → all frame
   acknowledgements → revision-zero commit → 202. Check the lost-reply
   key and retry window, direct verdict without a durability wait and
   the distinction between live coordination and retained history. Follow
   the [docs checks](../../../../docs/AGENTS.md#done-when), including
   `mise run docs:check`. A green build cannot detect reversed events.

   **Evidence.** `mise run docs:check` and `docs:typecheck` passed. The
   gate compares generated files with the Git index, so it ran against a
   temporary index holding the regenerated `docs/public/llms-full.txt`.
   The real index is unchanged and that file is part of the diff.

   - Chromium played both flows of the built page. `verify` revealed the
     call → `steps → requirements → decide` → `stage inputs + result ·
     no wait` → `VerificationResult`. `submit` revealed `observe.submit`
     → `stage inputs` → `every input frame acknowledged` → `commit ·
     queued at revision 0` → `202 · execution_id`, then the run, result
     and wait. The narration and text version follow the same orders.
   - Direct guidance says the server stages the record before it
     replies, does not wait for storage, and that the rows can land
     before or after the reply. This replaces wording that promised
     storage after the reply, in the diagram and in two places on the
     page.
   - The page states the same-key retry, its window (while active and
     five minutes after settling) and `409` for different content. The
     production guide states the same guarantee and links there. The
     runtime header separates live coordination in PostgreSQL from
     history in Bifrost.
   - The deletion test was applied by the author. The orchestrator ran
     the reader test on 2026-12-30 with a fresh read-only agent given
     only the text of the two built pages. It reported no blockers and
     answered all four caller questions correctly: the `submit` order
     before `202` and that restart survival begins at the queue commit,
     recovery of a lost `202`, `verify` recording without a storage
     wait, and when to move a check to `submit`.
   - That reader suggested cutting "every frame of" and "as revision 0".
     Both stay because REQ-002 requires all-frame acknowledgement and
     the revision-zero commit before `202`. Its remarks on the older
     `errored` tooltip and on `429`, `503` and expired-key guidance fall
     outside this diff.
3. **REQ-003, REQ-004 · Settlement.** Rename and repair the [stalled-write
   journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs#L122-L173).
   With both holds active, check running jobs, unchanged initial revision
   **and digest**, same-token renewal past initial expiry and a due third
   job pending at zero attempts. Keep PostgreSQL lease comparisons separate
   from the worker clock. Take the cutoff immediately before the first
   release. Use [selected history](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress.rs#L664-L688)
   to prove both held decisions predate it. For all three require completion
   on attempt one, one settled `answer-is-one`, a pass and a matching row
   result ID. Identify the execution and pointer on failure. Preserve the
   one-minute bounds. Never infer a verdict from write arrival or count.
   Run the renamed case and the hosted compute and lost-reply siblings
   from [REQ-004](../spec.md#what-changes) with a focused `dev:journey`
   selection. Check the Vala one-permit case via `dev:test` on
   `vala-verify`. These expose retained compute and duplicate settlement
   that the two claim slots cannot detect. Apply [focused Rust checks](../../../../TESTING.md#focused-rust-checks)
   and check runner selection if included. Omitting the filter must
   select `all()` within the named target. An explicit filter must still
   narrow it and the target must remain required.

   **Evidence.** `mise run dev:journey -- server_verification` with
   exact `test(=…)` filters passed
   `stalled_writes_keep_decisions_leases_and_claim_slots`,
   `a_completion_whose_reply_is_lost_settles_once` and
   `a_finished_execution_releases_compute_before_its_terminal_is_acknowledged`
   twice.

   - `mise run dev:test -- vala-verify
     'test(=engine::tests::worker::recovery::a_slow_decision_keeps_its_claim_without_compute)'`
     passed, 1 test run.
   - The repaired case fails on a changed initial pointer, a new lease
     token, a lease not renewed past its first end on the PostgreSQL
     clock, a claimed or not-yet-due third job, a held decision made
     after the cutoff, a second attempt or invocation, or a row result
     that differs from its selected history. It no longer assumes which
     revision holds the verdict.
   - Clippy with `-D warnings` over `wyrd-server-verification` and
     `wyrd-testing` (`--lib --test server_verification`), `cargo fmt
     --all --check` and `lint:workspace:governance` passed.
   - Runner arguments: the task's own `usage` block, run in a scratch
     task, gave `all()` when the filter was omitted and passed an
     explicit filter unchanged. A missing target exits 1. `cargo nextest
     list` matched 284 of 286 cases for `all()`, leaving the two
     ignored, and 1 for the renamed case. The full target was not run.
4. **REQ-005, REQ-006 · Trace live owners.** Record the actual paths from
   [direct execution](../../../../crates/wyrd/wyrd-server-verification/src/control/service/direct.rs)
   and [submission](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs)
   through Vala dispatch, selection and recovery to publication, producer
   delivery and [retained inspection](../../../../crates/wyrd/wyrd-server-verification/src/control/service/inspection.rs).
   Check public SQL as well. Compare with the [owner map](../../../initiatives/verification-engine/design.md#who-makes-each-decision).
   Flag a second engine, cumulative reader, legacy dual write, independent
   result retry or reliance on a removed job. Account for legitimate
   publication retries, live callbacks, migration history and refusal
   fixtures. A name search alone cannot establish reachability.
   Check the assertions behind entry 5 before handoff. In particular,
   [internal publication reads](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/publication.rs#L128-L146)
   cannot prove public SQL access after removal. Where evidence is missing,
   extend the relevant existing journey and exercise it locally. The
   [visibility fixture](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/visibility.rs#L128-L164)
   already supports caller-authorized SQL.

   **Evidence.** The live paths match the owner map. No second engine,
   cumulative reader, legacy dual write, independent result retry or
   reliance on a removed job was found.

   - Direct: `VerificationControl::execute` →
     `VerificationEngine::execute` → `Dispatcher::graph`. The host only
     resolves, authorizes and stages. The input, outcome and lifecycle
     go to the Scribe outbox and nothing is queued.
   - Queued: API submissions, schedules, groups and pull requests all
     enter `VerificationEngine::submit_history`. The last frame
     acknowledgement activates the job through one batched PostgreSQL
     writer, which answers after commit. A target refused at admission
     uses `submit_refused` and stores no input.
   - Claim to end: `run_worker` → `Claim::run` recovers only the history
     the job selects and honors a decision already in it, before any
     dispatch. It settles through the lease-fenced queue. Direct and
     queued work share `Dispatcher::graph`.
   - Publication and delivery: pending lifecycle versions are resent
     until acknowledged, and removal requires proof, five settled
     minutes, no lease and nothing pending. Operator dispatches freeze
     their context, owner and authority when the job settles, group
     baselines live on the group selection, and pull request members
     outlive their job. GitHub delivery presents the published result
     once the job is gone.
   - Reads: `VerificationControl::selected` reads published records and
     stored history through `PublishedReader` in one statement. An
     authorized published end answers by itself, even while the job
     remains. Only without one is the queue row asked, and the history
     it selects is taken from the same read. Public SQL derives
     `executions` and `execution_history` from the private tables and
     hides the selected revision and digest from callers.
   - Expected and kept: publication resends, delivery attempts,
     in-memory acknowledgement callbacks, applied migrations, and the
     refusal of earlier drift baseline formats.
   - Gap closed: no journey compared a caller's own SQL with status
     after the worker removed the job.
     `settled_jobs_drain_and_what_was_decided_stays` now does so for an
     approved, a grouped and a failed execution. It checks execution ID,
     result ID and verdict, exactly one row of each kind, and no rows
     and a 403 for a caller without `executions:read`. The public
     progress must name the selected terminal result and wait for no
     input. The approved execution has a stored losing revision that has
     no result and waits for `answer`, so showing it instead of the
     selected one fails. The journey passed with a focused filter, as
     did `inspection_follows_the_queue_and_sql_the_publication` before
     the progress check, which it does not use.
   - The first version of that check failed with
     `WYRD_VALA_400_QUERY_INVALID_SQL` because it selected a digest that
     public SQL hides by design. The test was corrected and no product
     code changed.
   - The other assertions behind entry 5 were read and found adequate.
     They were not run here.
5. **REQ-003–007 · Integrated server and database.** Pin the landed
   revision and confirm the reviewed changes and audit still apply. Run
   `mise run dev:journey -- server_verification` once. Check every
   non-ignored module, including entry 3's hosted cases. Only the two
   credentialed Operator smokes stay in release. Map the [existing
   journeys](../design/notes.md#integrated-acceptance) to every
   [REQ-006 boundary](../spec.md#what-establishes-closeout). Check direct
   refusal before effects and reply under blocked recording, queued
   custody and commit stalls. Check the [five-minute boundary](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L121-L137)
   against the retry evidence. Active and still-protected settled retries
   keep the same ID, conflicts return 409 without another job and expiry
   allows a fresh ID. Follow the same execution and selected result within
   each transition. Missing or wrong-digest history cannot authorize effects.
   Selected work cannot repeat. Winning cancellation must suppress both
   success and dispatch. Missing publication proof keeps the job. After
   removal compare execution ID, result ID and verdict in authorized status
   and public SQL. Confirm denied reads and invisible losing branches.
   The runner already invokes
   [migration idempotence](../../../../mise.toml#L2480-L2493). Reconcile
   fresh install, unchanged ledger and populated-store refusal with
   [merged proof](../../../completed/2026/verification-retirement.md#acceptance-evidence).
   Fill gaps with focused `wyrd-sql --test integration` cases in
   `pg_verification_progress` and `pg_migration` under managed PostgreSQL.
6. **REQ-001, REQ-006, REQ-007 · All three SDKs.** On that revision run
   the complete stories below in each SDK, including negative flows.
   Verify every module or file actually ran. A server pass misses SDK
   decoding, authorization and recovery failures. Keep the [runner
   prerequisites](../../../../TESTING.md#named-tests) and narrow the inner
   selections under repository PostgreSQL. The aggregate SDK tasks run
   unrelated stories.

   Use these eight [story names](../../../../sdks/wyrd-sdk-rust/tests/integration/main.rs)
   across all three suites — `verify_in_real_time`, `durable_verifier_work`,
   `deferred_evidence`, `verification_capacity`, `verifier_building_blocks`,
   `verifier_orchestration`, `hosted_agent_tools` and
   `scheduled_drift_alerts_operator`.

   [Rust](../../../../mise.toml#L1250-L1265) uses `wyrd-ai --test integration`
   with `-P journey --run-ignored=all`. [Python](../../../../mise.toml#L1713-L1724)
   uses `py:setup` and the matching `tests/integration/test_<story>.py`
   files with the integration markers. [TypeScript](../../../../mise.toml#L2365-L2387)
   needs both dev and testing addons and the hyphenated
   `tests/integration/<story>.test.ts` files in Vitest. Keep the normal
   server build and migrations for each.
7. **REQ-006, REQ-007 · Producers and readers.** On the same revision,
   verify no duplicate admission or delivery on restart and no lost,
   misattributed or unauthorized decision at these boundaries.
   - Select `pg_pull_request_reservations`, `pg_github_pull_requests`,
     `pg_github_pull_request_extraction`, `pg_github_delivery` and
     `pg_github_delivery_history` in [`server_registry`](../../../../crates/wyrd/wyrd-testing/tests/server_registry/main.rs)
     through `dev:journey`.
   - Cover [CLI deferred evidence, report upload and approval](../../../../crates/wyrd/wyrd-cli/tests/github_journey.rs#L641-L864)
     in `wyrd-cli --test cli` and the whole [MCP verification module](../../../../crates/wyrd/wyrd-mcp/tests/bifrost/mcp/verification.rs)
     in `wyrd-mcp --test mcp` with `-P journey --run-ignored=all` for MCP.
     Preserve each target's PostgreSQL setup and the CLI's serial execution.
   - Use `mise run test:board:ui` with `WYRD_UI_BOARD_FILTER='^(Execution|Verify|Reviews) '` selecting
     [Execution, Verify and Reviews](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs#L120-L188).
     Confirm scoped denial and Query export to CSV ran in Chromium.
     Check the two [previous fixture failures](../../../completed/2026/verification-retirement.md#L192-L194)
     in this selection. Verify that the restricted reader uses the
     [summary grant](../../../../crates/wyrd/wyrd-server/wyrd-ui/tests/board.integration.test.ts#L2881-L2901)
     and sees only the permitted subject. Confirm the
     [review publisher](../../../../crates/wyrd/wyrd-testing/tests/server_platform/board_reviews.rs#L228-L257)
     makes both reviews visible while the second stays queued. Record the
     actual case results. A fixture failure leaves the affected proof open.

For final review, link one integrated record to entries 5–7. Count
[equivalent evidence](../../../../TESTING.md#which-lane-do-i-run) once,
including selected CI on the pinned revision. Recheck missing or invalidated
proof. A skipped, empty or ambiguous selection cannot pass. Keep closeout
open for verification defects and report unrelated failures separately.
No repository-wide gate for closeout. Keep normal CI and release rules,
and mark missing build and performance evidence unverified.
