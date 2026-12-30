---
id: TASK-006
kind: implementation
status: complete
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-008, REQ-011, REQ-012]
depends_on: [TASK-001]
---

# Inspect and cancel settled work after the queue forgets it

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
001 permits removal without losing dispatches. [Inspection](../../../../crates/wyrd/wyrd-server-verification/src/control/service/inspection.rs#L1484)
still requires a queue row on repeat cancellation. Extend the
[published reader](../../../../crates/wyrd/wyrd-server-verification/src/published.rs)
and existing consumers only where current behavior fails. Use proven
Stage 3 publications and controlled removal. 005 owns GitHub-specific
comparisons. 008 proves the production sweep.

## Architecture

Inspection uses the live queue selection while present and the matching
published terminal version after removal. Remove the mandatory queue lookup
for settled cancellation and receipt replay. Keep the live cancellation
fence, exact run permission, audit, independent delivery status and
current access checks. Bifrost holds approval decisions, history and exact
File associations. No replacement archive or broader SYSTEM access.

## Acceptance

1. **REQ-011.** **Unit.** Reuse the [published reader cases](../../../../crates/wyrd/wyrd-server-verification/src/published.rs#L755)
   for incomplete history and unknown parents. Cover any new pure
   classification gap there. A direct execution, mismatched version or
   unproven parent cannot establish a queued terminal disposition.
   Do not create a server fixture for each invalid record.

   **Evidence** at `19bbdd779`: 7 selected, 7 passed. All runs in this record tested
   this tree before it was committed. Only route documentation changed after
   the journeys, and the OpenAPI run under entry 2 followed it.

   ```bash
   mise run dev:test -- wyrd-server-verification \
     'test(published::tests) | test(control::service)'
   ```

   - `only_a_queued_end_settles_without_its_queue_row`: a direct end and a
     version without an end settle nothing. Versions that name different origins
     are refused, and the same pair with one origin is accepted. With the origin
     comparison disabled, this test failed at that refusal.
   - The existing reader cases still cover incomplete history, mismatched
     versions and unprovable parents.

   **Repair R1-1** at `12c8d723f`: 3 selected, 3 passed. The published reader now
   refuses versions that name different Verifiers, and any version without a
   valid summary, instead of keeping the first valid one.

   ```bash
   mise run dev:test -- wyrd-server-verification 'test(published::tests)'
   mise exec -- cargo clippy --locked -p wyrd-server-verification --lib -- -D warnings
   mise run fmt:check
   ```

   - `only_a_queued_end_settles_without_its_queue_row` now covers a second
     Verifier UID and an undecodable one, each read before and after the valid
     end. All four are unavailable. The same pair with one Verifier still settles.
   - The test failed with the Verifier comparison disabled, and again with a
     later invalid summary masked by an earlier valid one.
   - Clippy, formatting and `git diff --check` passed. The journeys were not
     rerun. Their evidence stands at `19bbdd779`, since only the refusal of
     contradictory versions changed.
2. **REQ-011, REQ-012.** **Inspection journey.** Reuse [live versus
   published visibility](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/visibility.rs#L232)
   and extend [retained detail](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3593)
   for repeat cancellation after controlled removal and restart. Require
   the same settled status under audited run permission, no new step or
   dispatch, and denial for read-only or foreign callers. A direct call
   cannot become cancellable. Capture the retired lookup including the live
   miss and published detail without queue access. Only 008 races the
   production sweep.

   **Evidence** at `19bbdd779`: 7 selected, 7 passed, covering entry 3 as well. The
   GitHub run selected 2 and passed 2. The OpenAPI run selected 30 and passed 30.
   Nextest marked `an_incomplete_live_history_is_refused_in_one_statement` leaky
   once. It passed without the marker in the run under entry 4.

   ```bash
   mise run dev:journey -- server_verification 'test(details_preserve) |
     test(a_scheduled_failure_is_delivered_after_its_job_is_removed) |
     test(a_detail_costs_one_statement_whatever_its_history) |
     test(an_incomplete_live_history) | test(a_decision_outlives_its_retry_receipt) |
     test(cancelling_a_waiting_execution_ends_its_input_waits)'
   mise run dev:journey -- server_registry \
     'test(a_cancelled_reservation_whose_job_is_removed_is_delivered_once) |
     test(cancelling_a_waiting_execution_completes_its_check_cancelled)'
   mise run dev:journey -- server_transport 'test(/^pg_openapi_contract::/)'
   ```

   - `details_preserve_retained_execution_evidence`: after removal and restart,
     a runner of the exact Verifier gets `completed` over HTTP and MCP, with one
     audited `verifier:run` decision each. A viewer and a runner of another
     Verifier get 403 with an audited denial. A foreign admin, a direct
     execution and an unknown id get 404. Details are unchanged and the queue
     stays empty.
   - `a_scheduled_failure_is_delivered_after_its_job_is_removed`: a repeat
     cancellation leaves the status and both dispatches unchanged and sends
     nothing.
   - `a_cancelled_reservation_whose_job_is_removed_is_delivered_once`: an end
     without an admitted input settles as `cancelled` under its Verifier's
     grant. Another Verifier's grant gets 403, and GitHub receives nothing.
   - `a_detail_costs_one_statement_whatever_its_history` counts every statement
     in the request span at 1 and 50 revisions, and with a buried history.

   | Read | PostgreSQL | Bifrost | Sequential waves |
   |---|---|---|---|
   | Retired cancellation, including the live miss | 1 | 1 | 2 |
   | Published detail | 0 | 1 | 1 |

   Statement counts are measured. Waves are derived from source: cancellation
   awaits the queue miss, then the Bifrost read. Excluded are the tenant
   transaction's `set_config` and `COMMIT`, and permission and selector
   operations, which are counted separately. An end without an admitted input
   adds one Card scope lookup for permission.

   The queue lookup's SQL is unchanged. No seeded `EXPLAIN` runs that exact
   statement. The closest existing proof is
   `writer_lookups_probe_by_identity_however_large_the_tenant`, recorded in
   [TASK-003](TASK-003-submission-retries.md) and not rerun. Over 100,000 seeded
   rows with stale statistics, it shows `verification_queue` probed by
   `execution_id` and `cards` by `card_uid`, without a sort. These are the
   conditions the lookup uses. It runs on the installed schema. The prospective
   schema also reads the review member by `execution_id`, which that proof does
   not cover.
3. **REQ-008, REQ-011.** **Approval journey.** Reuse [pending signoff](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs#L582)
   for restart, wakeup, conflicting decisions and denial. Extend the
   existing [approval replay](../../../../crates/wyrd/wyrd-server-verification/src/control/service/approvals.rs)
   after settlement and removal. Require the same receipt and occurrence,
   result and execution count. This catches replay that wrongly depends
   on a live job. Check dispatch status in the existing delivery journey.

   **Evidence** at `19bbdd779`: the first run under entry 2 covers this case.

   `a_decision_outlives_its_retry_receipt`: after settlement, removal and
   restart, replay returns the same receipt. A contradictory decision and another
   approver's decision get 409, and a viewer gets 403. Status, result, history
   kinds and execution count are unchanged. Replay wakes the job only while one
   exists. Dispatch status after removal is checked by
   `a_scheduled_failure_is_delivered_after_its_job_is_removed`.

   `a_pending_signoff_survives_a_restart_and_a_redelivered_webhook` is credited
   for restart and wakeup of a live signoff. It was not rerun.
4. **REQ-011, REQ-012.** **Inspection and evidence reuse.** Trace the
   [Stage 3 readers](https://github.com/bohmian-ai/wyrd/blob/5430a299bca0e1d8b7469d4f79680934cdcab6c1/changes/active/verification-storage/spec.md#readers-and-downstream-work)
   for status, invocation and publication pages, feedback, reports,
   discovery, exact File downloads and managed SQL. Credit existing proof
   only where the absent-row path is covered or independent of queue
   presence. For any changed authorization or storage boundary, extend
   its existing negative and positive cases. Use Oracle integration for
   filtering before expressions and separate grants. Use existing caller
   journeys for surviving grants after Card deletion and denial of revoked,
   foreign, unprovable and same-digest substitute access. Do not rerun
   unrelated reader suites or repeat the full matrix at activation.

   **Evidence** at `19bbdd779`: 3 selected, 3 passed.

   ```bash
   mise run dev:journey -- server_verification \
     'test(inspection_follows_the_queue_and_sql_the_publication) |
     test(only_a_proven_history_is_served) | test(an_incomplete_live_history)'
   ```

   Status, details, pages, feedback, reports, input downloads and approvals share
   one selection. It reads the published end first and asks the queue only when
   there is none. No authorization or storage boundary of these readers changed.

   | Reader | Absent-row proof | Run here |
   |---|---|---|
   | Status, details, report Files, invocation and publication pages, same-digest substitute, managed SQL grants | `inspection_follows_the_queue_and_sql_the_publication`, extended to compare both pages before and after removal | Yes |
   | Surviving grant after Card deletion; revoked, foreign, other-parent and contradictory records | `only_a_proven_history_is_served_to_its_parents_readers` | Yes |
   | Unprovable parents | Unit cases under entry 1 | Yes |
   | Feedback, with revoked author, foreign and wrong-parent denial | The `feedback_keeps_its_boundaries` cases in `pg_github_delivery.rs` | No, credited |
   | Input File downloads | `input_file_downloads_enforce_parent_authority_and_return_exact_bytes`. Its direct executions never have a queue row | No, credited |
   | Discovery and SQL filtering before expressions | Both read `bifrost.verification` only. `output_grants_show_only_winners_across_pods` | No, credited |
   | Dispatch status | Reads `operator_dispatches` only. `a_scheduled_failure_is_delivered_after_its_job_is_removed` | Yes |

   Clippy with `-D warnings` on `wyrd-server-verification` and the two changed
   `wyrd-testing` targets, `fmt:check`, `check:tenant-isolation` and
   `git diff --check` passed.
