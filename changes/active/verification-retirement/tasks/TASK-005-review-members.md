---
id: TASK-005
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-007, REQ-009, REQ-012]
depends_on: [TASK-002]
---

# Resume a GitHub review after its jobs have gone

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
Use 002's job operations for the [webhook and explicit review](../../../../crates/wyrd/wyrd-server-verification/src/github_pull_requests.rs).
Today [membership and comparison](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs)
come from queue rows. Keep the approved membership metadata with GitHub.
Reuse existing Bifrost review and delivery records. No graph replay or
new review history. Use the `server_registry` journey target here.

## Architecture

The GitHub producer owns review generations, frozen membership, keys,
supersession and comparison references in the approved PR member table.
Remove PR decisions and extraction flags from queue operations. The queue
only reserves, activates, cancels and completes typed jobs. Use 001's
winner decision in the same transaction. Keep source content and distinct
delivery outcomes in Bifrost. Preserve current authorization and the
existing provider adapter.

## Acceptance

1. **REQ-001, REQ-002, REQ-005, REQ-007, REQ-009, REQ-012.** **PostgreSQL
   integration.** Add the prospective member mapping. Extend [reservation
   and supersession](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L4562).
   Commit generation, members, latest binding and reservations together.
   Rollback leaves none. A reservation cannot run before activation.
   Race late input with replacement, deactivation, refusal and cancellation.
   Check zero obsolete claims, tenant isolation and ordered current and
   requested membership at one statement each.

   **Evidence** at `bb140818b`: 96 selected, 96 passed. This run also covers
   entry 2.

   ```bash
   scripts/postgres/with-test-postgres.sh -- mise exec -- \
     cargo nextest run --locked -p wyrd-sql --all-features --lib --test integration \
     --no-tests=fail --no-fail-fast -E 'test(/pg_verifier_executions::/) or
       test(/queries::verifier_executions::/) or test(/pg_verification_activation::/)'
   ```

   - `a_generation_is_admitted_whole_or_not_at_all`: a rolled back generation
     leaves the previous jobs, members, latest bindings and reservations as they
     were. A committed one moves all of them. A refused member keeps its refusal
     after its job is removed.
   - `a_late_input_never_revives_the_reservation_it_races`: replacement, close,
     refusal and cancellation each race the input in both lock orders. Work that
     ended is never activated or claimed.
   - `reviews_are_read_without_their_jobs_in_one_statement_at_any_size`: with
     every completed job removed, generations of 1 and 50 members return their
     exact ordered IDs. Current membership, requested membership, reviews due for
     delivery, one member and the baseline cost exactly one statement each.
     Another tenant reads none of it.
   - `review_reads_seek_their_member_indexes_however_large_the_tenant`: over
     100,000 seeded members, `EXPLAIN` shows each read using its intended index
     without a sort or full scan. Round 2 adds the evidence subscribers and the
     wake, among 100,000 queued jobs with stale statistics. The first run caught
     the subscriber join reading the tenant's whole queue. It now probes each
     active member's job by key.
   - The existing supersession, ending and late input cases now run on both
     schemas, the prospective one with the suffix `_after_retirement`.
2. **REQ-002, REQ-007, REQ-009, REQ-012.** **Same SQL owner.** Extend the
   [baseline](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L4968)
   and [extraction parity](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L5193)
   cases after removing the previous job. Check exact-version preference,
   eligible prior source and the winning member marker in both completion
   paths. Stale, refused or rolled-back work cannot become the baseline.
   Reuse the existing extraction journey for provider behavior. No GitHub
   calls are needed to prove ordering or SQL atomicity.

   **Evidence** at `bb140818b`: the run under entry 1 covers this case. Each test
   runs on both schemas. Jobs are removed on the prospective one.

   - `pull_request_baseline_is_the_latest_extracted_review_under_the_same_policy`:
     the previous job is removed before it is compared with. An older review by
     the exact Verifier version is preferred to a newer one by another version.
     With only the other version left, the policy changed.
   - `pull_request_baseline_follows_extracted_source_not_the_verdict`: a review
     that could not read its source is skipped, and an inconclusive one that did
     read it is used, both after their jobs are removed.
   - `stale_or_rolled_back_completion_records_no_extracted_source`: stale, rolled
     back and cancelled completions mark no member, single or batched. These two
     baseline cases mark members one at a time, and the 1 and 50 member case under
     entry 1 marks them in a batch.
3. **REQ-004, REQ-007, REQ-012.** **Review journey.** Extend [signed webhook
   and explicit review](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_github_pull_requests.rs)
   where a real redelivery can create another generation. Lose the
   admission reply, redeliver, remove completed jobs and restart. After a
   head or policy change repeat the explicit key. Compare original ordered
   member IDs and generation, with no new activation. Revoke a required
   member grant and retry that key with the jobs still absent. Deny access
   without disclosing membership or creating work. Delivery checks cannot
   prove authorization of the caller. Keep the supersession matrix in entry 1.

   **Evidence** at `bb140818b`: 1 selected, 1 passed.

   ```bash
   mise run dev:journey -- server_registry 'test(a_review_replays_by_delivery)'
   ```

   `a_review_replays_by_delivery_and_key_after_its_jobs_are_removed` runs on the
   prospective schema:
   - Both the policy and the head move on. All five jobs finish, are published and
     are removed, and the server restarts.
   - GitHub redelivers the current delivery, whose answer was lost. The original
     key is repeated and returns its first generation and ordered members. Neither
     adds a member or a job.
   - A caller holds grants on both original members, and one is revoked. It is on
     the Verifier the current policy no longer binds, so the refusal proves the
     original membership is checked. The answer is
     `WYRD_PERMISSION_403_DENIED_RBAC`, names no execution or generation, and
     creates nothing.
4. **REQ-007, REQ-012.** **Delivery journey.** Extend [missing-outcome recovery](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_github_delivery_history.rs#L273)
   with the parent absent. Observe actual sends, unchanged report
   references and cancellation before input. A missing cancellation
   outcome cannot replace a normal outcome or rerun verification.
   Reuse current access-loss, generation-change and read-cost cases
   where equivalent. Verify retained inspection has no per-member
   lookups. 006 owns approval receipt replay.

   **Evidence** at `bb140818b`: 88 GitHub journeys selected, 87 passed. The one
   failure was in a test helper, described below. After its repair that test and the
   helper's other caller passed. Only test code changed after the run of 88.

   ```bash
   mise run dev:journey -- server_registry 'test(/pg_(github_|pull_request_)/)'
   ```

   - `a_restarted_server_delivers_a_completed_review_whose_job_is_removed`: the
     server stops during the first delivery. The restarted one sends one Check and
     one review, and records one outcome with the original result and report step.
     Inspection then costs one Bifrost statement and reads neither the queue nor a
     member.
   - `a_restarted_owner_sends_only_the_missing_github_delivery_without_its_jobs`:
     only the missing cancellation is sent. The normal outcomes are unchanged, no
     source is read and no job is queued.
   - `a_cancelled_reservation_whose_job_is_removed_is_delivered_once`: cancelled
     before its input arrives, it is delivered once under the reservation's own
     digest at revision 0.
   - Access loss, generation change and read cost keep their existing cases, on the
     installed schema.

   `an_agent_consumes_the_live_extraction_while_persistence_is_held` failed in both
   runs before the repair. Its helper `hold_scribe` flushed while holding the outbox
   slots that the flush needs to record usage. It now flushes once, before holding
   any, and the test passed three times in a row.

## Checks

Clippy with `-D warnings` on the three changed crates, a plain build of `wyrd-sql`,
`fmt:check`, `check:deps`, `check:tenant-isolation` and `git diff --check` passed.
The unit tests of `wyrd-server-verification` that need no Postgres passed, 145 of 145.

## Round 2 repair

Repairs the three findings on `068e2e5ea`.

1. **Bounded recovery.** On the prospective schema tenants page by their key, executions
   by observation and then execution, under row security for a tenant and the operator
   pool across tenants. Round 3 removes the paging from the installed schema.
   - `tenants_due_for_delivery_are_walked_in_pages`: 1 and 50 tenants, exact
     identities, one statement each page. It passes over a workspace being deleted
     and a tenant whose reviews all ended.
   - `reviews_due_for_delivery_are_walked_in_pages`: pages of 1, 2 and 9 on
     the prospective schema, exact order with no repeat, including pages that cut a
     generation. The installed schema answers with all of them at once.
   - `review_tenants_page_by_key_however_many_reviews_they_hold`: `EXPLAIN` over
     2,000 tenants and 100,000 members uses the three keys without a sort or scan.
   - `a_cancelled_reservation_whose_job_is_removed_is_delivered_once`: read one
     execution at a time, a review already delivered fills the first page and the
     missing cancellation is found and sent from the next. It also compares the
     exact reservation digest.
2. **Evidence subscribers and wake.**
   - `evidence_reaches_the_members_of_its_commit_in_one_statement_at_any_size`: 1 and
     50 members whose bindings the selected policy no longer owns. Exact subscribers
     and woken executions. Another commit, a closed review, settled work and another
     tenant are excluded.
   - `pg_deferred_evidence` runs its publication and supersession journeys on both
     schemas. The first publishes after the policy moves on, and asserts the parked
     execution is due at once instead of at its one-minute recheck.
3. **Lost leases.** `lost_completions_extract_nothing` reads the member right after each
   stale completion, single and batched, before any valid completion or rollback.

Checks at `9b9301819`, run in sequence. Entries 1 to 4 keep their Round 1
evidence where this repair does not change the behavior.

| Check | Result |
|---|---|
| The `wyrd-sql` selection under entry 1 | 100 of 100 passed |
| `mise run dev:journey -- server_verification 'test(/pg_deferred_evidence::/)'` | 15 of 15 passed |
| `mise run dev:journey -- server_registry 'test(/pg_github_delivery_history::/)'` | 10 of 10 passed |
| Clippy `-D warnings`: `wyrd-sql` lib and `integration`, `wyrd-server-verification` lib, `wyrd-testing` lib, `server_verification` and `server_registry` | Passed |
| `fmt:check`, `check:tenant-isolation`, `git diff --check` | Passed |

## Round 3 repair

Repairs the two findings on `4dbf3b2b5`.

1. **Installed recovery.** Both installed recovery statements are again the text at
   base `f40876516`, compared exactly, and take no arguments. Keyset paging applies
   to the prospective schema only. `reviews_due_for_delivery_are_walked_in_pages`
   runs both: the installed schema answers with everything at once, in order.
2. **Evidence subscribers and wake.** The subscriber, wake and tenant page
   measurements count every statement in their span, on any table. Each is exactly
   one at 1 and 50, with the same exact subscribers and woken executions.

Checks at `076b04eba`, run in sequence. Earlier evidence stands where this repair
does not change the behavior.

| Check | Result |
|---|---|
| `wyrd-sql`, run as under entry 1 with `test(/pg_verifier_executions::reviews::/) or test(review_reads_seek) or test(review_tenants_page)` | 8 of 8 passed |
| `mise run dev:journey -- server_registry 'test(a_restarted_owner_sends_only_the_missing_github_delivery) or test(a_cancelled_reservation_whose_job_is_removed)'` | 3 of 3 passed, both schemas |
| Clippy `-D warnings`: `wyrd-sql` lib and `integration`; `mise run dev:lint -- wyrd-server-verification` | Passed |
| `fmt:check`, `git diff --check` | Passed |

## Wait accounting

PostgreSQL statements on the prospective schema. "Measured" rows are pinned by
`StatementCapture` at 1 and 50. "From source" rows are counted by reading the code,
and no test pins them. For admission the tests pin only that 1 and 50 cost the same.

| Work | Statements | Basis |
|---|---|---|
| Current or requested membership, any size | 1, after the pull request's advisory lock for current | Measured |
| Page of tenants due for delivery recovery | 1 | Measured |
| Page of a tenant's executions due for delivery | 1 | Measured |
| Baseline of one execution | 1 | Measured |
| Subscribers of one commit's evidence, any size | 1 | Measured |
| Wake of one commit's consumers, any size | 1 | Measured |
| End a pull request's reviews, any size | 1 | Measured |
| Admit a generation, any size | 6: end, lock bindings, resolve, enqueue, hold members, fence. One more when a binding is refused | From source |
| Find a delivery whose job is gone | 2: queue miss, then member | From source |

- Recovery runs in the background at start. It reads 64 tenants, then 64 executions,
  at a time. A short page ends each walk, so a full last page costs one more read.
- Ending a review locks queue rows before members, in the order a completion does.
- Webhooks and explicit reviews wait on admission. Direct verification, gateway
  calls, Bifrost queries and appends are unchanged.

## Limits

- The installed schema still keeps reviews on the job until 007 registers the
  prospective one, so general deletion stays disabled.
- Until 007, recovery on the installed schema reads every eligible tenant at once, and
  every current execution of a tenant at once, as it does on `main`.
- Nothing removes members yet. They outlive their job and binding.
- `KEY_HOLDERS_INSTALLED_SQL` and `KEY_HOLDERS_SQL`, from 003, still name the tenant
  by hand. This task leaves them alone.
