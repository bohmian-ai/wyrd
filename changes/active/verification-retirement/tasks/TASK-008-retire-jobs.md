---
id: TASK-008
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013]
depends_on: [TASK-007]
---

# Drain eligible jobs and prove the rebuild on a fresh installation

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
007 supplies the ordinary layout and independent consumers. Extend
[worker supervision](../../../../crates/wyrd/wyrd-server-verification/src/runner/publication.rs)
with bounded cleanup using the existing [publication owner](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/publication.rs)
and published reader. Leave [receipts](../../../../crates/vala/bifrost-ingest/src/scribe/receipt_cleaner.rs)
and WAL with Scribe. This is the only task enabling general deletion.
Keep benchmarks, throughput optimization, deployment and release separate.

## Architecture

The background worker deletes jobs using only terminal state, age,
lease and verified publication. No producer callbacks, manual-key rules
or historical lookups specific to a trigger belong in cleanup. Retain
jobs with missing proof. Preserve the five-minute minimum for every
origin, current tenant and parent checks, and independent Scribe receipt
and WAL retention. Keep the direct path and existing delivery deadlines
unchanged.

## Acceptance

1. **REQ-001, REQ-010.** **Inspection and unit.** Trace the worker's
   decision through the same published reader as 006. Check no
   producer branches, per-job reads or locks across Bifrost IO. Reuse
   reader validation. Cover changed comparison logic with matching
   tenant, execution, admission, parent, terminal version, disposition,
   selected pair and result, varying only distinctions the owner does not
   already prove. A legitimate inputless end still needs parent proof.
   Missing, conflicting or unreadable history cannot authorize removal.

   **Evidence** at `a1e92488f`: 6 selected, 6 passed.

   ```bash
   mise exec -- cargo nextest run --locked -p wyrd-server-verification --lib -E 'test(/^published::/)'
   ```

   - Inspection: `runner/retirement.rs` reads one page, returns its connection, asks
     `PublishedReader::proven` once for the page, then deletes in a second
     transaction. It holds no connection or row lock across the Bifrost read, does
     no per-job read and never looks at `origin`.
   - `published/proof.rs` reuses 006's published reader and its validation.
   - `a_completed_job_is_proven_by_its_end_and_whole_history` varies the end, its
     history and its result one at a time; each mismatch or gap refuses proof.
   - `a_job_without_an_input_still_needs_its_parent_and_error` covers an inputless end.
   - `one_unprovable_job_leaves_the_rest_of_its_page` keeps one bad job from
     blocking or authorizing the others.
   - An unreadable page keeps every job as `unavailable`. That branch was checked by
     inspection only. No test makes the production read fail; the journey asserts
     only that its gauge is zero.

2. **REQ-003, REQ-009, REQ-010, REQ-012.** **PostgreSQL integration.** Exercise
   the conditional deletion at the five-minute boundary by database time.
   Hold a lease, delay the current acknowledgement, race a stale version
   and change state between page selection and deletion. The final tenant
   transaction must retain every changed or ineligible ID. Lose the delete
   reply and repeat safely. Check quiet-tenant discovery at one statement
   and indexed page access. Keep this state matrix out of SDK tests.

   **Evidence** at `a1e92488f`: 110 selected, 110 passed, including the migration and
   publication tests the new index touches.

   ```bash
   scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner &&
     mise exec -- cargo nextest run --locked --no-fail-fast -p wyrd-sql --lib --test integration \
     -E 'test(verifier_executions) | test(pg_migration) | test(verification_progress)'"
   ```

   - `only_an_old_published_unleased_end_is_removed`: with every job claimed proven,
     only the one 300 seconds old by database time, acknowledged and unleased goes.
     One at 290 seconds, one unacknowledged, one leased, one unclaimed and one named
     at a stale version stay. Repeating the removal, as after a lost reply, removes
     nothing.
   - `a_job_changed_since_its_page_is_kept`: a job another writer holds is skipped
     without waiting and returned as deferred. Its old version and a late
     acknowledgement of it free nothing.
   - `retirement_costs_one_statement_a_step_at_any_size`: discovery, page and removal
     cost one statement each for 1 and 50. Discovery finds all 50 quiet tenants, and
     no tenant removes another's job.
     A page stops at the execution its tenant was listed with.
   - `retirement_reads_only_its_page`: one tenant has 50,000 ended jobs. The other has
     50,000 active jobs ahead of its 60 ended ones. Discovery and pages use the new
     `verification_queue_settled` index and removal uses unique indexes. No statement
     sorts, scans fully or reads past its page. It fails if that index loses its
     `settled_at` predicate.
   - Migration authority: `20261222100000_verification_queue_settled.sql` adds only that
     partial index, on `(data_tenant_id, execution_id)` where `settled_at` is set. The
     applied `20261221100000` is unchanged. REQ-009 asks for suitable queue indexes to be
     reused and does not name a new one. None of them skips active jobs, so the
     maintainer's Round 1 repair request authorized this one. The spec text still omits it.

3. **REQ-002–004, REQ-010–013.** **Production cleanup journey.** Share
   the two cohorts in entry 5. Only the real worker may remove jobs here.
   Compare the same active jobs, pending
   deliveries and producer decisions before restart, after restart before
   cleanup and after the first production pass. Hold [tally](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3593)
   with input `1` at publication. Observe live retention and release.
   Race authorized cancellation with actual worker deletion. Verify audited
   run permission, settled status and no new work. Restart, read and cancel
   again. Compare the result ID, judgments, `{"words": 1}`, evidence and
   provenance. Count one execution. Resume 003's delayed writer after
   removal. Check no new admission, claim or delivery. Use 003's
   cross-replica race after restart at expiry, this time with concurrent
   cleanup. Require a single replacement, its ID on each matching reply
   and conflict in the new window, survival of the new mapping after
   deletion and independent readback of both results.

   **Evidence** at `a1e92488f`: `server_verification` 8 selected, 8 passed.
   Entries 4, 5 and 6 credit this same run.

   ```bash
   mise run dev:journey -- server_verification \
     'test(settled_jobs_drain_and_what_was_decided_stays) |
     test(a_busy_tenant_never_holds_up_a_sweep) |
     test(a_retired_page_costs_three_statements_at_any_size) |
     test(a_lost_reply_keeps_what_was_decided_for_every_request_under_a_key) |
     test(a_key_names_one_execution_per_window_across_servers) |
     test(claim_committed_after_cancellation_is_released_unexecuted) |
     test(a_removed_job_still_bounds_its_dispatch_authority) |
     test(a_page_costs_two_statements_at_any_size)'
   ```

   - `settled_jobs_drain_and_what_was_decided_stays`: only the real worker removes jobs.
     The active job, pending delivery and producer decisions are equal before the
     restart, after it and after the first pass.
   - The tally's end is held at publication and its job stays readable. On release,
     three cancellations race its deletion, with one before and one after a restart. Each
     answers that it completed, each is audited as an allowed `verifier:run`, and none
     queues work.
   - After another restart the tally reads back with one `result_id`, its judgments,
     `{"words": 1}`, evidence and provenance unchanged. It ended once.
   - `a_lost_reply_keeps_what_was_decided_for_every_request_under_a_key`: 003's delayed
     writer resumes after the worker removed the job. All three requests under the key are
     answered 503, because none can be confirmed, and nothing is queued.
   - `a_key_names_one_execution_per_window_across_servers`: two servers race at expiry
     after a restart, with cleanup running. One replacement is made, each matching reply
     names it, and a different request conflicts. The mapping outlives the job, and both
     results read back.
   - Limits: the journey ages jobs by moving `settled_at` back rather than waiting five
     minutes; entry 2 proves the boundary. The key race flushes Bifrost before readback
     because the second fixture server does not serve peers its unflushed rows.
   - `claim_committed_after_cancellation_is_released_unexecuted` changed. Its last
     assertion required the release to be published already, but the publisher can
     legitimately read the claim first and still owe it, which failed about 2 runs in 8. It
     now requires the exact version the released row holds to be published as `pending`, or
     still owed. The `pending` version published before the cancellation does not count.
     It fails when the release's pending flag is cleared without publishing it.

4. **REQ-005–008, REQ-010–012.** **Same journey, surviving consumers.**
   Sample schedule, group and PR decisions in those cohorts. Check
   original execution and delivery IDs, latest binding, approval receipt
   and retained status after restart. Hold Operator delivery past expiry
   and cleanup. Verify exhaustion and attribution with no late send.
   Reuse 001's pre-deadline proof and 002–007's detailed variants.
   This checks actual deletion side effects that fixture removal cannot.

   **Evidence**: `settled_jobs_drain_and_what_was_decided_stays`, in entry 3's run.

   - A scheduled failure, a group verdict, a pull request reviewed twice (two members
     cancelled, two completed) and an approval all lose their jobs. The failure, group
     and approval then inspect exactly as before, with the approval's receipt.
   - Replays queue nothing: the group pass answers `AlreadyEnqueued` with the original
     execution, and the webhook redelivery and repeated review key answer as before.
   - The held Operator delivery passes its deadline after its job is gone. It keeps its
     dispatch ID, fails as `deadline_exceeded` after 0 attempts, stays attributed to its
     execution and `Service/retired-owner@1.0.0`, and nothing is sent.
   - The deadline is reached by moving the dispatch's `created_at` back six minutes.
     `a_removed_job_still_bounds_its_dispatch_authority`, in the same run, covers the
     authority of a delivery whose job is gone.

5. **REQ-010, REQ-012, REQ-013.** **Integrated drain.** Use real workers.
   Hold publication and [WAL handoff](../../../../architecture/bifrost-design.md#receipt-handoff-and-cleanup)
   beyond ordinary eligibility. Compare reported counts and oldest ages
   per reason with independent fixture expectations. Check exact survivors
   and removal of eligible IDs both in a quiet tenant and past a full
   blocked page. Capture the whole proof and delete page at
   two PostgreSQL statements, one Bifrost statement and three waves maximum.
   Release both holds, stop arrivals and require every released ID to
   disappear after repeated sweeps. Derive receipt eligibility and
   reclaimable segments from receipt times and WAL positions independently
   of cleaner counters. Require zero eligible jobs, eligible receipts and
   reclaimable WAL segments. Receipt removal cannot reactivate work.
   Account for protected data, producer storage and unused history bytes.

   **Evidence**: `settled_jobs_drain_and_what_was_decided_stays` and
   `a_retired_page_costs_three_statements_at_any_size`, in entry 3's run.

   - 64 jobs whose published ends were lost fill the first page. The worker still removes
     all nine eligible jobs past it, one of them in a quiet tenant.
   - The survivors are exactly the expected IDs. Reported counts and oldest ages match
     the fixture: `recent` 1, `unpublished` 1, `unproven` 64, `unavailable` 0.
   - A proven job whose row another transaction holds stays, and is reported as `deferred`
     with count 1 and its age. Once the row is released the job goes and the gauge reads 0.
     The journey fails if deferrals are not counted.
   - `a_busy_tenant_never_holds_up_a_sweep`: 64 tenants fill the first discovery page and
     one of them keeps receiving 1,024 jobs at a time. The quiet tenant on the second page
     still loses its eligible job, and the sweep still ends and reports. A sweep gives each
     tenant one page a round, lists more tenants between rounds and stops at the last job
     settled when the tenant was listed. The test fails when that stop is
     removed, and the quiet job stays when each tenant is also exhausted before more are
     listed, as in the version reviewed in Round 1.
   - A page of 1 and of 50 costs two PostgreSQL statements and one Bifrost statement.
     Three waves follows from the code, which awaits each before the next. This was
     measured with warm Bifrost caches, so cold catalog lookups are not counted. Tenant
     discovery is one further statement for every 64 tenants.
   - With both holds released and arrivals stopped, the queue drains to 0 and every
     gauge reads 0.
   - Receipts and WAL segments are derived from receipt times and WAL positions. Both
     eligible and guarding receipts exist first, then all reach 0 with no reclaimable
     segment. The last guarding ones go after an explicit flush.
   - What remains: producer decisions, dispatches and approvals stay by design, as do
     active jobs and any job without proof.
   - History bytes are counted separately for the cohort whose jobs are gone. Protected
     bytes are the frames each published end selects, and are the same before and after
     removal. Unused bytes are every other frame: exactly the 30 bytes of the one
     unselected revision the fixture stored. Nothing here reclaims them.
   - Producer storage is counted separately for each store, across tenants. Bytes are the
     sum of `pg_column_size` over its rows, so they exclude index entries, page overhead
     and free space. The change-review repair added this measurement and a key on the tally.

     | Store | Before cleanup | After the first pass | After every job drained |
     |---|---:|---:|---:|
     | `verification_submission_keys` | 1 row, 133 bytes | unchanged | 0 rows, 0 bytes |
     | `verification_bindings` | 6 rows, 2,032 bytes | unchanged | unchanged |
     | `verification_group_selections` | 1 row, 142 bytes | unchanged | unchanged |
     | `verification_pr_members` | 4 rows, 3,420 bytes | unchanged | unchanged |
     | `operator_dispatches` | 1 row, 1,719 bytes | unchanged | 1 row, 1,807 bytes |

     The journey asserts each row count, that every store starts with bytes, and that rows
     and bytes match the previous measurement except where the table shows a change. The
     key goes when the tally's job does. The dispatch grows once, when it records that its
     deadline passed. The byte figures were printed by a run of the same fixture and are not
     pinned in the test. It fails if a key outlives its job, if removal deletes or grows a
     producer's rows, or if draining the rest changes any store.
   - Each server sweeps every tenant. Concurrent sweeps are safe but repeat reads.

6. **REQ-002, REQ-011–013.** **Rebuild closeout only.** On the [integrated
   installation](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
   connect direct execution and queued restart after selection to settlement,
   deletion and authorized readback. Credit 007's identical migration rerun,
   applicable CI, shipped CLI, HTTP, MCP, Rust, Python, TypeScript and UI
   journeys including denial, and unchanged Verify, Home and Drift budgets.
   Run `mise run gate` once at closeout as required by REQ-013. Count each
   covered lane once. Keep missing integrated proof explicit at handoff.

   **Evidence**, partial: the local slice is proven and the **full gate remains open**.

   - Direct execution and its readback across restarts, and a queued release that resumes
     two processes after its selection, settles, is deleted and reads back, are in entry
     3's run. Only the remaining step ran again after the restart.
   - Credited to [007](TASK-007-switch-writers.md): the migration rerun and the CLI, HTTP,
     MCP and SDK journeys recorded there. This task adds one index migration, which entry
     2 runs, and changes no dependency, route, wire schema or SDK source. Those journeys,
     the UI journeys and the Verify, Home and Drift budgets were not run again here.

   - `architecture/operations/deployment-and-release.md` names all three forward
     migrations, including the settled-queue index. The change-review repair added it.

   Handoff checks at `a1e92488f`, all passed:

   ```bash
   mise run fmt:check
   git diff --check e2aa4083c HEAD
   mise run check:tenant-isolation
   mise run check:deps
   mise run codegen:check
   mise exec -- cargo clippy --locked -p wyrd-server-verification --lib --tests -- -D warnings
   mise exec -- cargo clippy --locked -p wyrd-sql --lib --test integration -- -D warnings
   mise exec -- cargo clippy --locked -p wyrd-testing --test server_verification -- -D warnings
   ```

   Clippy for `vala-verify-history`, `wyrd-server-foundation`, the `wyrd-testing` library and
   `server_registry` passed at `cee184b57`. Their sources have not changed since.

   **Open: `mise run -c gate`.** It did not complete and is not credited. CI or the
   rebuild closeout on `main` must run all eight shards.

   - The local run at `cee184b57` was stopped by hand with 6 GiB of disk free, while
     `test:wyrd` was still compiling. Free space then fell to 3 GiB. A second attempt,
     lane by lane, ended with its session, also while compiling. No family, journey,
     storage, Python or TypeScript test lane ran, so neither attempt says anything about them.
   - `lint:workspace:governance` fails: `examples/quickstarts/rust/Cargo.toml` lacks
     `[lints] workspace = true`. This task does not touch that file. The failure ended the
     `check` lane, so `check:workspace-hack` and the all-feature workspace Clippy did not run.
   - `check:ci-selection` fails on this Mac. Its only shell is bash 3.2, which rejects
     the empty `select_args` array in `.github/scripts/detect-changes.sh:114`. This task
     does not touch that script.

   **Open: failures in the full `server_verification` lane.** Run before the correction in
   entry 3 was committed, it selected 283; 278 passed and 5 failed.

   ```bash
   mise run dev:journey -- server_verification 'test(/./)'
   ```

   | Case | State |
   |---|---|
   | `claim_committed_after_cancellation_is_released_unexecuted` | Corrected; see entry 3 |
   | `a_page_costs_two_statements_at_any_size` | Failed once under the full lane ("130 versions are never offered"). Passed alone, in 8 of 8 repeats and in entry 3's run. Cause not established |
   | `an_interrupted_selection_admits_its_generation_once` | Passed when run alone |
   | `a_selection_costs_one_statement_at_any_size` | Still fails here |
   | `a_snapshot_holds_what_was_ingested_before_it_was_due` | Still fails here |

   The last two compare Bifrost ingestion time with the live database clock. This
   machine's container VM clock drifts and is reset by about 200 ms every 10 seconds, which
   breaks that comparison. All five passed in CI on `main` at `e2aa4083c`; CI
   has not run this candidate.
