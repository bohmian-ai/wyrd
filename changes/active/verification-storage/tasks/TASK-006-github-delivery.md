---
id: TASK-006
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-005, REQ-009, REQ-011, REQ-014, REQ-015]
depends_on: [TASK-002, TASK-004]
---

# Resume only missing GitHub delivery

Use 002's reservations and 004's authorized report reads at github_delivery
under the [consumer design](../design/notes.md#activation-and-acceptance).
Use [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence)
at recorded and deliver. Keep the complete signoff journey in 008.

## Local verification for GitHub delivery

Exercise `github_delivery` identity and eligibility in library tests.
Use the smallest recording and delivery fixture that can observe a
missing outcome, retained report, denied send and unchanged pointer.
Restart the delivery owner only. Reuse 002's reservation proof and 004's
authorization proof. Leave PR creation, webhook redelivery, complete
approval and signoff journeys to 008.

For local handoff, stop when the changed assertions and acceptance
entries have focused evidence and required checks pass. Use exact test
filters, combining related cases once. No `all()`, unfiltered journey
targets or family sweeps for routine task proof. If a mandatory gate or
a specific uncovered regression requires more, name it and use the
narrowest covering check. Reuse valid results on repair and review.
Keep cross-surface integration in 008.

## Execution record

Tested tree: the commit that adds this section, on
`task/verification-storage/TASK-006` from `4a5feac04`. The
`pg_github_delivery_history` journeys start a server on the renamed queue with
the two private tables. No ordinary server selects them.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_registry 'test(/^pg_github_delivery_history::/)'` | 6 passed |
| `mise run dev:test -- wyrd-server-verification` with the filter `test(/github_delivery/)`, `test(/groups::history/)`, `test(/history::tests/)`, `test(/published::tests/)` | 12 passed |
| `mise run dev:test -- bifrost-oracle 'test(/verification::sources/)'` for the added row column | 7 passed |
| `mise run dev:journey -- server_registry 'test(=pg_github_delivery::a_restart_before_the_outcome_finds_what_already_landed)'` on the ordinary path, whose recovery scan was split out | 1 passed |
| `mise run dev:journey -- server_verification` with exactly `selected_progress::reads::a_detail_costs_one_statement_whatever_its_history` and `an_incomplete_live_history_is_refused_in_one_statement` for the shared detail read | 2 passed |
| `mise run fmt:check`, `mise run lints`, `mise run check:tenant-isolation`, `mise run lint:bifrost:file-lines`, `mise exec -- git diff --check` | passed |

The last two journey rows ran before one correction, which only removed a
parameter from a test helper they do not use. No `Cargo.toml`, PostgreSQL
statement or migration changed.

What was built:

- **Record.** Where the queue selects progress, an outcome is one row of
  `execution_history` of kind `github_delivery` or
  `github_delivery_cancelled`, at the selected revision and digest. Without an
  input it is at revision 0 under a digest of the reservation. It holds the
  status, safe reason, refused anchors, result ID and which step output holds
  the report, never the report. No reader folds it into a history.
- **First outcome.** Scribe refuses a second row while the first one's receipt
  lives. After that the earliest ingested row answers.
- **Check.** The queue row and one Bifrost statement return the history and its
  outcome together, to inspection and to the delivery owner. The owner reads
  nothing else once an outcome is found.
- **Restart.** The worker's scan is `GithubDeliveries::deliver_missing`, which
  the worker still retries and the journeys can await.

Limits:

- An execution waiting for approval still reads its decisions in further
  statements, both when inspected and when an outcome is missing and must be
  rendered. The ceiling covers the check of whether it was delivered.
- An outcome sent but never recorded is sent again. It updates the same Check
  and review, as on the ordinary path.
- Rows after the first stay stored and are never served.

### Repair of review round 1

Tested tree: the commit that adds this section, on `6ece51a8c`.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_registry 'test(/^pg_github_delivery_history::/)'` | 7 passed, three runs in a row |
| `mise run dev:test -- wyrd-server-verification 'test(/github_delivery/)'` | 3 passed |
| `mise run fmt:check`, `mise run lints`, `mise exec -- git diff --check` | passed |

- **F1.** Each write is now a lookup that only decides the change, then a
  second check of access and generation with a fresh token, then the change.
  Creating a Check, updating one and creating a review all pass through that
  one place, on the ordinary path too. No database lock is held across a
  GitHub request, so a change committed once the write is on its way does not
  stop it. Each write costs one more token request and generation read.
- **F2.** The completed-report journey counts repository reads before the
  restarted owner starts, and compares after recovery and after the refusal.

With the second check removed, both held-lookup journeys failed on the
`POST /check-runs` sent after the change.

Two timing faults in the journeys were corrected. A wait now reads again when
a selected revision is not visible yet, which answers
`WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE`, and still fails on any other
refusal. A publication may drop a cached read cut, so a measured read may
refill one. The cost checks still reject every other statement, and pass only
on a read that refills none.

### Repair of review round 2

Tested tree: the commit that adds this section, on `7351ad4fa`. Only
`pg_github_delivery_history.rs` changed.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_registry 'test(/^pg_github_delivery_history::/)'` | 7 passed |
| `mise run fmt:check`, `mise exec -- git diff --check` | passed |

- **F3.** Each wait names the execution status it requires: `completed`, or
  `waiting`, `cancelled` or `errored` where the journey needs that. It reads
  again only after HTTP 503 with
  `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE`.
- **F4.** The replaced-generation journey requires a Check for head `b` alone
  when the create or the Check lookup is in flight, and head `a`'s earlier
  Check followed by head `b`'s when the review lookup is. The one review must
  be on head `b`.

## Acceptance

1. **REQ-001, REQ-009, REQ-014–015.** Withhold one outcome, observe pending,
   restart delivery and count only the missing send. Re-park and verify
   the first recorded outcome, safe metadata and original report reference
   survive without reacquiring extraction or advancing graph history.

   **Evidence.** `a_restarted_owner_sends_only_the_missing_github_delivery`
   delivers one completed and one waiting execution, then cancels the waiting
   one by revoking its principal, which tells GitHub nothing. It fails unless
   that execution alone reads as pending, a restarted owner makes exactly one
   write, the update of its Check, and a further complete scan makes none. It
   also fails if GitHub's repository is read again, a selected pair moves or
   the other execution's record changes.
   `the_first_github_delivery_outcome_survives_a_later_refusal` stalls one
   delivery while a restarted owner delivers and records. Receipts then expire
   and the stalled one records a different outcome. It fails unless both rows
   are stored, the first is unchanged with its result ID and report
   reference, inspection still serves it, the report still reads, and no
   source is read again from before the owner starts to the end.
   `inspecting_a_github_delivery_costs_the_same_at_any_number_of_outcomes` and
   `an_owners_github_delivery_check_costs_the_same_at_any_number_of_outcomes`
   store 1 and 50 outcomes beside a live execution. Each fails on a second
   Bifrost statement, on any PostgreSQL statement but one queue read in one
   transaction, or if the owner sends anything. The first proves that the
   capture sees a known queue read. The queue read supplies the pair the
   Bifrost statement is checked against, so there are two waves. The executed
   plan must restrict every file scan to the execution and return exactly its
   history and the 1 or 50 outcomes.
   `github_delivery_outcomes_read_back_beside_their_history` fails if a
   record answers for another pair or kind, or is read as a history frame.
2. **REQ-005, REQ-011, REQ-014.** Change generation with access intact.
   Separately revoke access while keeping generation unchanged.
   Count no unauthorized sends. Verify distinct normal and cancellation
   identities at the same pair and reservation identity without input.

   **Evidence.** `a_replaced_generation_is_sent_no_github_delivery` pushes a
   new head while the first delivery's create is in flight, and separately
   while GitHub holds its successful answer to the Check or the review lookup.
   It fails if anything more is written for the replaced execution or it is
   not skipped as superseded. The new head is delivered, so access was intact.
   `access_removed_during_a_lookup_is_sent_no_github_delivery` holds the same
   two answers and removes the installation with the pull request unchanged.
   It fails if any request follows the answer or the outcome is not
   `access_removed`.
   `the_first_github_delivery_outcome_survives_a_later_refusal` removes the
   installation with the pull request unchanged. It fails if the delivery in
   flight sends any request afterwards or records anything but
   `access_removed`.
   The restart journey fails unless the waiting and cancelled outcomes are two
   rows at the same revision and digest.
   `a_refused_reservation_is_delivered_once_without_an_input` refuses a member
   before any input exists. It fails unless its outcome is pending, then
   recorded once at revision 0 under the reservation's digest, with one
   write across two owners and still nothing selected.
   `github_delivery_identity_is_per_kind_and_selected_pair_or_reservation`
   fails if two of those identities collide or one is not repeatable.
