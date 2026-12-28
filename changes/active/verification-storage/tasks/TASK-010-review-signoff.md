---
id: TASK-010
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-005, REQ-007, REQ-009, REQ-011, REQ-012, REQ-014, REQ-015]
depends_on: [TASK-006, TASK-007, TASK-007-remediation]
---

# Resume signoff and open the review that admitted each member

002 fenced reservations and 006 proved missing-only GitHub delivery.
Complete [the review journey](../design/notes.md#2-keep-a-review-tied-to-its-admitting-generation)
through webhook, approval, retry and inspection. Keep frozen membership
at the PR owner and delivery outside graph progress. Use [shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 005, 007, 009, 012.** Exercise
   [the pending approval case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs#L286)
   on the selected server. Open PR 1 at H1, publish green CI, restart
   while signoff is pending, approve and retry. Compare the same execution,
   occurrence, durable receipt and passing result. Keep denied, foreign
   and conflicting decisions ineffective. No second judgment.

   **Evidence.** `a_pending_signoff_survives_a_restart_and_a_redelivered_webhook`
   opens PR 1 at H1, publishes green CI, restarts while only the approval is
   pending, then makes every decision of the ordinary case, through the same
   `decided_once` body. It fails if either server serves the ordinary queue,
   the execution or occurrence changes, a denied, misscoped, foreign or
   conflicting decision takes effect, or a retry returns another receipt.
   No second judgment: the history must hold exactly one digest for each
   revision up to the selected end, and `executions` must name the result
   that inspection serves. Both published sources are read after the restart,
   before and after the decision.
   `a_pending_approval_is_decided_once_and_resumes_the_same_execution` keeps
   the ordinary store covered.
2. **REQ-005, 009, 014.** Redeliver the webhook after interruption. Reuse
   [006](TASK-006-github-delivery.md) for extraction, access and generation
   checks, missing-only delivery and distinct cancellation identity.
   Check one frozen generation and unchanged progress through the real
   handoff. A delayed ACK cannot activate a cancelled or refused member.
   Select only the affected reservation or delivery cases if invalidated.

   **Evidence.** The same journey redelivers the original webhook to the
   restarted server under its delivery ID. It fails if there is a second
   generation, member or execution, the selected revision or digest moves, or
   GitHub is sent another write. No reservation, extraction or delivery code
   changed, so the 002 and 006 cases for a delayed ACK, cancellation identity
   and missing-only sends were not invalidated and were not rerun.
3. **REQ-011, 012, 014, 015.** Use [BoardReviews](../../../../crates/wyrd/wyrd-testing/tests/server_platform/board_reviews.rs)
   on the selected installation. Keep two generations of one head. From
   Verify and execution detail open the admitting generation for cancelled
   and queued members, then open a refused member beyond page one.
   Require the original generation, exact member and existing page/read
   budget. Use the authorized frozen review association even without input.
   No invented history, refusal in discovery, or disclosure to a reader
   outside the Repository. Preserve the existing denial case.

   **Evidence.** Both named browser cases ran and passed against their own
   selected `BoardReviews` deployment. Its start fails unless both servers
   select progress and, after the restart, both published sources show each
   queued member.
   The links case opens the older generation for the cancelled member, the
   newer for the queued one and, for refused member 51, its exact row in one
   history and one member read. The Repository preview must now name no
   refused member. The denial case also opens a refused execution as the
   outside reader and fails if any refused name, Repository or commit appears.
   `a_refused_execution_names_the_review_that_refused_it` fails if a refused
   member without input names another generation, costs more than one Bifrost
   statement or any PostgreSQL at 1 or 50 members, is not sought by execution
   in one scan, appears in discovery although its end is stored, or tells an
   outside reader more than an absent execution does.

Select the signoff case in `server_verification`. For item 3 use
`WYRD_UI_BOARD_FILTER` with `mise run test:board:ui` for
`Reviews open from Verify and an execution at the admitting set` and
`Reviews deny a Repository outside the reader's scope`. Check both ran.
Give these cases a separate selected `BoardReviews` deployment through
the existing Board harness. Leave the shared ordinary server for the
other review and account cases.

## Execution record

Tested tree: the commit that adds this section, on `9d8a850b1f`.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification` with exact selectors for the two approval cases, `a_refused_execution_names_the_review_that_refused_it` and `open_in_query_reads_what_verify_shows` | 4 passed, before the publication fix below |
| the same task selecting only the restart journey, after that fix | 1 passed |
| `WYRD_UI_BOARD_FILTER='^Reviews (open from Verify and an execution at the admitting set\|deny a Repository outside the reader.s scope\|page the latest and a pinned set of Verifiers)$' mise run test:board:ui` | 3 passed: the two required cases on the selected deployment, and one on the ordinary one, whose shared setup changed |
| `mise run dev:lint -- wyrd-sql`, `mise run dev:lint -- wyrd-server-verification` | passed |
| `mise exec -- cargo clippy --locked -p wyrd-testing --lib --test server_verification --test server_platform -- -D warnings` | passed |
| `mise run fmt:check`, `mise run check:tenant-isolation`, UI `pnpm run check`, `mise exec -- git diff --check` | passed |

The selected store had two defects, both fixed at their owner:

- **A refused member had no review.** `VerifySql::review_association` joined
  published executions, which leave refusals out. It now reads the frozen
  review row alone, on both stores. That row carries the Repository as its
  own read parent.
- **One refused member stopped its tenant's publication.** A refused queue
  row holds no authority, which `PendingRow` required, so every page holding
  one failed to decode and Verify showed none of the review. The Board
  deployment failed this way (`decoding column "authority": unexpected null`)
  and passes with the field optional.

Limits:

- The queue holds an execution parked on an approval as `pending`, so Verify
  and the published source list it as `pending` on the selected store.
  Inspection reports `waiting`. The ordinary store lists `waiting`. This
  predates this task and is unchanged. It needs an owner before activation.
- A decision or inspection made while a newly selected revision is not yet
  visible is refused with
  `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE`. The journey sends it again,
  on the selected store only.
- Only a runtime publishes lifecycles, and it would also run the second
  review. The Board fixture makes that review due a day later, publishes with
  the real runtime, then stops it.
- The restart journey took 16 seconds in its first passing run and 64 in the
  second. That fits an approved execution resumed by the documented
  one-minute park recheck instead of the decision's wake. The passing run
  kept no trace, so the cause is not confirmed.

### Repair of review round 1

Tested tree: the commit that adds this section, on `c4e7e483f3`. Only test
code changed.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification` with exact selectors for the two approval cases and `a_refused_execution_names_the_review_that_refused_it` | 3 passed |
| `mise run test:board:ui` with the filter above | the same 3 passed, two on the selected deployment and one on the ordinary one |
| `mise exec -- cargo clippy --locked -p wyrd-testing --test server_verification --test server_platform -- -D warnings` | passed |
| `mise run fmt:check`, `mise exec -- git diff --check` | passed |

- **F1.** The 50 refusals are flushed in batches whose execution ranges do
  not overlap. The test requires at least five published files and exactly
  one that the scan could not rule out. With the filter temporarily replaced
  by one that cannot prune, the plan reported `6 total → 6 matched`, where
  the new assertion requires 1. That run stopped at the earlier predicate
  assertion, so the new one was not itself reached.
- **F2.** The ordinary deployment again settles only when the review's own
  members show one `waiting`. Inspection decides on the selected deployment
  alone.
- **F3.** `decided_once` requires the completed occurrence to keep the
  original `approval_id`, on both stores.
- **Timing.** The restart journey took 15 seconds in this run.
