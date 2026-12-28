---
id: TASK-001
kind: implementation
status: complete
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-015]
depends_on: []
---

# Resume one hosted review and fence competing writers

Prove the [first useful result](../design/notes.md#first-useful-result).
Replace HostedClaim::stored_state's latest_state lookup in the isolated
path with Vala's selected reader. Exercise only the submit, approval,
bounded review and settlement path needed for this graph. Keep canonical
framing, validation and recovery in the [accepted engine](../../../completed/2026/verification-replay.md).

## Delivery order and shared evidence

Merge and verify 001 on main first. Its restart and takeover checks share
one claim, writer and reader. Keep admission with its pre-effect limits
in 002 and direct recording with its first authorized readers in 004.
Use focused checkpoints within each task.

| Task | Depends on | Result |
|---|---|---|
| 001 | — | Selected restart and takeover on isolated PostgreSQL and Scribe |
| [002](TASK-002-admission-and-limits.md) | 001 | Enforce admission and effect limits |
| [003](TASK-003-settlement-publication.md) | 001 | Settle and publish the winning disposition |
| [004](TASK-004-authorized-reads.md) | 003 | Record direct outcomes and authorize both modes |
| [005](TASK-005-consumer-selection.md) | 002, 004 | Select group sources and activate the snapshot |
| [006](TASK-006-github-delivery.md) | 002, 004 | Resume missing GitHub deliveries |
| [007](TASK-007-discovery.md) | 004 | Preserve discovery windows and query costs |
| [007 remediation](TASK-007-remediation.md) | 004 and open 007 candidate | Repair live capture authority and land with 007 |
| [008](TASK-008-activate-storage.md) | 005, 006, 007 and its remediation | Activate all paths together and verify integration |

Until 008, exercise the actual owners in isolated test composition only.
Keep ordinary hosted service, installation, grants and registrations intact.
No production toggle, second orchestrator, dual write or fallback. Coordinate
overlapping queue and scheduler edits in 002/003/005, PR edits in 002/006,
outbox edits in 003/004 and shared fixtures. These and shared Cargo or Postgres lifecycles
are scheduling conflicts, not extra dependencies.

Use the approved [spec](../spec.md) revision pinned by each task and
follow [verification scope](../../../../TESTING.md#which-lane-do-i-run).
Keep earlier evidence tied to the revision it tested.
Record tested revision, command, observed result and limits in the numbered
entries. Before 008 use the smallest owner tests and real-dependency checks
that catch each failure. Only 001 needs the complete restart trigger here.
Use `mise run dev:test -- <package> '<filter>'` for library cases and
`mise run dev:journey -- server_verification '<filter>'` for exact server
cases. It migrates ordinary stores first. Prove the intended isolated path
ran. Follow [SQL rules](../../../../crates/wyrd/wyrd-sql/AGENTS.md) for SQL tests.
Apply REQ-015 to each changed read at its owner with StatementCapture at
1 and 50, a known lookup, expected rows, seeded EXPLAIN, pruning, waves
and wait accounting. Keep applicable format, lint and boundary checks.
Save broad suites, cross-surface journeys and browser traffic for 008.
Reuse equivalent evidence once. No benchmarks or rebuild gate.

## Execution record

Tested tree: the round-1 repair of `2becf32d1`, which reran every command
below and replaces its results. "Journeys" below are
in `pg_durable_verifier_work::selected_progress`; each starts a fresh server
on the renamed queue and asserts `selects_progress()` first, so an ordinary
store fails it.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'all()'` | 239 passed, 2 live-credential smokes skipped |
| `mise run dev:journey -- server_verification 'test(selected_progress)'` | 8 passed |
| `WYRD_TEST_PACKAGES="wyrd-server-verification wyrd-sql wyrd-server-outbox wyrd-server-bifrost" mise run test:wyrd` | 545 passed |
| `WYRD_TEST_PACKAGES="vala-verify vala-verify-history vala-verify-eval vala-verify-agent bifrost-storage" mise run test:vala` | 709 passed |
| `WYRD_TEST_PACKAGES="wyrd-runtime wyrd-dev-fixtures" mise run test:shared` | 75 passed |
| `fmt:check`, `lints`, `check:deps`, `check:tenant-isolation`, `lint:bifrost:file-lines`, `check:workspace-hack`, `git diff --check` | clean |

The round-2 repair of `f7265f106` changes only tests and this record. It
reran what it affects; the other results above are from `f7265f106`.

| Command | Result |
|---|---|
| `mise run dev:journey -- server_verification 'test(selected_progress)'` | 8 passed; the recheck journey took 66 seconds |
| `WYRD_TEST_PACKAGES="wyrd-sql" mise run test:wyrd` | 331 passed |
| `fmt:check`, `lints`, `lint:bifrost:file-lines`, `git diff --check` | clean |

Two failures were corrected during the round-1 repair. Three journeys first failed
because their expected spend omitted the zero-cost `signoff` and `approved`
records; the recorded spend was right. The claim plan test first bounded each
index read at 21 rows; the incremental tie-break reads groups of 32, so it
now allows 53. One failure was corrected before `2becf32d1`. The held-frame journey
stalled when its sibling hashed to the held frame's outbox lane. A tenant's
writes keep order in [four lanes](../../../../architecture/bifrost-design.md),
so the journey now requires progress from a sibling in another lane, and
completion of any in the same lane after the release.

Limits:

- Only submitted executions run on the isolated path. Scheduled, group and
  pull request origins defer there until 002.
- Statements outside this path still name the old relation: the rest of
  `pull_requests.rs`, `operator_dispatches.rs`, `drift_baselines.rs`,
  `verification_target.rs` and `workspace_deletions.rs`. Their background
  loops log errors on an isolated server.
- Only Agent actions have an effect maximum. 002 adds the others.
- An approval that commits while its execution's park commits is found by
  the existing recheck within a minute, not by the wake.

## Acceptance

1. **REQ-001–003, REQ-005–006.** On isolated fresh stores use a single
   prospective migration outside [automatic discovery](../../../../crates/wyrd/wyrd-sql/src/lib.rs#L48).
   Include the [approval reads and writes](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/approvals.rs#L19-L34)
   in the rename. Inspect both isolated Bifrost layouts, including the narrow lifecycle
   schema shared by 003 and 004. Verify the actual submitted input reaches Scribe, all
   frames are acknowledged before revision zero and the bounded review
   writes incremental private history. Check the claimed pair and bucket.

   **Evidence.** The migration is `crates/wyrd/wyrd-sql/prospective/20261220100000_verification_progress.sql`,
   reachable only through the test-support `migrate_verification_progress`.
   `verification_progress_renames_the_queue_in_place_once` compares grants,
   policies, indexes, constraints and triggers before and after, and reruns
   it. `every_queue_transition_serves_two_tenants_on_the_renamed_relation`
   covers approvals, renewal and completion; `the_queue_refuses_an_invalid_selection`
   the checks. `prospective_tables_stay_out_of_the_inventory` and
   `every_builtin_declares_its_iceberg_form` cover both layouts. Every
   journey submits over HTTP and folds the stored frames from revision zero.
   Vala's `only_a_wholly_durable_input_is_selected` and
   `only_its_own_durable_input_makes_work_runnable`
   cover activation only after every input frame is acknowledged.
   `a_refused_target_settles_without_an_input` shows a refused target settles
   with an admission instant, selects nothing and stores no input in either
   table. The ordinary path encodes before it reserves:
   `staging_refusal_recovers_the_same_enqueue_identity` gets the input's own
   413 while the staging share is full.
2. **REQ-007–008, REQ-015.** Extend pg_durable_verifier_work with a real
   worker. Stop after selecting review before park. Discard live memory.
   On the final claim expose only a predecessor and separately only a
   sibling. Preserve evidence and cancellation. Require zero new attempts,
   provider and tool calls or deadline extension. Restore the chain and
   approve. Only publish runs next. Compare exact receipts, spend, calls
   and ordered detail against uninterrupted work. Pin first claim and
   reclaim reads.

   **Evidence.** `a_lost_worker_resumes_only_from_its_selected_history`
   aborts the worker and its database backend while `review`'s park waits.
   With only the predecessor and then with a stored sibling, the last claim
   is refused as `execution_state_unavailable` with unchanged attempts,
   selection, `created_at` and model calls. After restoration only `publish`
   runs (four calls in all), and the folded state equals an uninterrupted
   execution's apart from identities, instants and `duration_ms`.
   Tool runs are counted from the audit decision each one makes immediately
   before it starts: one `fs.write` before the loss, none across either
   refusal, one `publish` after it. Each attempt's recorded budget spend is
   compared after the refusals and against the uninterrupted execution. The
   approval receipt names the listed occurrence and the approver, and the
   resumed history and inspection carry that same decision.
   Cancellation of an unreadable execution is in entry 6.
   `a_claim_reads_any_history_in_one_statement` observes no PostgreSQL
   statement and one Bifrost statement inside an attempt at 0 and 50
   further revisions, after a positive control. Its plan pushes execution,
   admission instant and sequence into the scan and sorts only by sequence.
   With files of two admission days published, reading either day opens only
   its own files.
   `progress_reads_and_advances_cost_one_statement_at_any_size` pins the
   claim itself at one PostgreSQL statement for 1 and 50 rows, and
   `a_claim_reads_only_its_candidates` explains that exact statement against
   100,000 analyzed rows: index scans of `verifier_runs_due`,
   `verifier_runs_leased` and the primary key, at most 53 rows each for a
   claim of 20. The indexes give time order, so the only sorts are an
   incremental tie-break on `execution_id` above each index and the merge of
   at most 40 candidates. Rows sharing one exact due instant are sorted together. The history
   read needs the claimed pair, so the two are two waves.
3. **REQ-007, REQ-009.** In the same journey restart after terminal
   selection before settlement on an expired final attempt. Recover the
   original ID, timing and detail without rejudging. 003 covers publication retries.
   Use focused adapter checks for the remaining cases.

   **Evidence.** The same journey loses the second worker while settlement
   waits, expires the final lease and starts a third. It settles with the
   recorded `result_id`; the retained row, including verdict and both times,
   is unchanged and single, and the model receives no further call.
4. **REQ-001, REQ-008, REQ-015.** Extend the held-batch case in
   pg_durable_verifier_work. Hold one frame ACK, then race takeover in
   both orders with a healthy sibling. Check coalescing, no early advance,
   required selection before release, retry or park and no lost approval
   wake. Require a one-step advance only from the exact predecessor under
   the current unexpired lease. Stale rows lose alone.

   **Evidence.** `a_late_acknowledgement_loses_to_the_claim_that_took_over`
   holds an ACK, sees revision zero and no served approval, lets a sibling
   finish its review, then releases the ACK after the takeover: the selection
   does not move. `selected_work_survives_a_racing_approval_and_takeover`
   covers the other order, selection before park, coalescing (at most three
   revisions) and a park fenced by a replaced lease. The approval given while
   the park commits is found by the scheduler's own one-minute recheck, waited
   out in full. Both workers give the execution the same five minutes, the
   row is unchanged until a second before it falls due, and the test never
   writes to it. `stale_advances_lose_alone_and_a_takeover_inherits_the_selection`
   pins token, expiry, revision and digest in SQL. Vala's
   `a_takeover_inherits_or_fences_the_advance` and
   `a_held_batch_coalesces_and_never_repeats_old_facts` cover both orders in
   memory.
5. **REQ-008, REQ-015.** Drop append and commit replies independently,
   including receipt expiry. Compare identical retries, grouped ownership
   and pair reconciliation, stop on divergence and verify no losing branch
   becomes a predecessor. Verify grouped updates and reconciliation costs, with no progress
   locks held across storage IO.

   **Evidence.** `lost_replies_are_reconciled_with_what_was_stored` drops an
   append reply (the identical frame and batch identity is sent once more)
   and a selection reply, then expires
   the receipts, stores every frame again and resumes from the duplicates.
   It captures every selection and reconciliation statement in order,
   applied or not: one selection per revision, and after the lost reply one
   reconciliation before any other write. A lost reply therefore adds one
   PostgreSQL statement, no Bifrost statement and one wave.
   `a_diverged_writer_stops_and_its_branch_is_never_followed` covers
   divergence. The entry 2 cost test pins grouped selection and
   reconciliation at one statement for 1 and 50 rows, and
   `selection_and_reconciliation_read_only_their_group` their indexes
   against 100,000 rows. Neither path reads Bifrost. A selection is queued
   only after its append returns, and Vala's recording lock is released
   before the append is awaited.
6. **REQ-007.** Interrupt the hosted stream after valid frames, supply
   an unsupported format and corrupt a selected predecessor separately.
   Check distinct diagnostics, cancellation availability and zero dispatch
   or attempt spend even on the last claim. Preserve evidence. Require verified restoration
   before resuming.

   **Evidence.** `unreadable_history_is_named_and_costs_nothing` breaks a
   stream after its first batch (`execution_state_unavailable`), selects
   format 2 (`execution_state_incompatible`) and corrupts a selected
   predecessor (`execution_state_unavailable`, logged as corrupt), each on
   the last claim with unchanged attempts, selection, deadline, model calls,
   tool runs and recorded spend.
   The stored frames are unchanged, an execution with unreadable history is
   cancelled over HTTP, and selecting the verified revision again runs only
   `publish`.
