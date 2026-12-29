# Let producers own their decisions and retire completed verification jobs

Status: finalized

[Stage 4](../../../initiatives/verification-engine/roadmap.md#delivery-order)
separates producer decisions from the queue. After a queued verification
finishes, callers can still inspect it, retry
within the agreed window and receive any outstanding delivery. The queue
can delete the job without knowing what submitted it.

[Stage 3](../../../completed/2026/verification-storage.md#landed-work)
publishes the winning execution and retains completed jobs. Today the
[admission code](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L1300)
also uses those jobs to remember producer decisions. Adding exceptions to
cleanup would keep that dependency for every future producer. Stage 4
removes it before enabling deletion.

## One job, separate responsibilities

Consider a 09:00 scheduled verification. The scheduler chooses the binding,
window and exact observations. Scribe takes custody of the input. In the
[existing tenant batch](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs#L404),
the scheduler checks that 09:00 is still due and advances the binding while
the queue accepts the job. Both changes commit together or neither does.
The worker runs the Verifier and publishes the result. Even after deletion,
a duplicate 09:00 trigger cannot run it again. Return the original ID from
the live job or matching published history. Missing history cannot make
09:00 due again.

- **Producers** decide whether to submit. Each supplies one typed job with
  tenant, execution ID, exact target and subject, accepted authority,
  input reference or explicit readiness state, and execution limits.
  Origin records provenance. Only the producer interprets its trigger.
- **The server** connects producers to the existing batch writer. The queue
  stores and coordinates jobs, including activation, claims, leases, retries,
  cancellation, completion and pending publication. Remove producer branches
  from queue operations and cleanup. No plugin registry or second queue.
- **The engine** keeps [VerificationQueue](../../../../crates/vala/vala-verify/src/engine.rs#L272)
  and [HistoryQueue](../../../../crates/vala/vala-verify/src/progress.rs#L119).
  These connect the engine to its host. Producers share a job format and
  enqueue operation. Preserve one admission commit per tenant batch and
  [batched completion](../../../../crates/wyrd/wyrd-server-verification/src/group_commit.rs#L409).
  Direct verification bypasses this path and gains no waits.
- **Bifrost** retains inputs, history, results and evidence. PostgreSQL
  keeps only the coordination state each owner needs. No duplicate
  execution archive, permanent manual key ledger or history rewrite.

## What survives a job

| Owner | Decision it must still be able to make |
|---|---|
| Manual submission | Within tenant, subject and actor, return the original ID for the same key and content while active and for five minutes after settlement. Changed content returns 409 with the original ID and creates no second execution. Neither response extends the window. After expiry the key starts a fresh execution with a new ID, even if cleanup is late. An unkeyed submission is a new request. |
| Binding and scheduler | Keep the next due time and the latest accepted execution for the binding. An old trigger cannot advance the schedule twice or replace the latest execution. |
| Group | Recognize the same selection, preserve newer pending activity and compare each new verdict with the previous one in settlement order. Save the verdict and any resulting delivery together, including within one batch. |
| GitHub review | Remember the chosen revision, members, explicit rerun requests and comparison baseline. A reserved job cannot run before activation. Superseded or cancelled work stays stopped. Resume only missing deliveries. |
| Approvals and Operators | Preserve decisions, receipts, wakeups and pending deliveries independently. Recheck current permissions before delivery. A completed parent job is never required to send a notification. |

For keyed submissions, a group waits until Bifrost identifies the accepted
or explicitly refused attempt. Count that supplied input once at its
original ingest time. Confirmation can delay inclusion. Staged duplicates,
abandoned attempts and conflicts neither count nor reschedule the group.
Other inputs keep their existing eligibility.

Keep each change to producer state atomic with the queue operation it
depends on. Only the winning completion can create delivery work. Keep
external delivery outside the transaction. Exact group and review lookups
can still require persistent identifiers. Account for that storage separately.

A known rollback permits retry. A lost commit reply does not prove rollback.
Never blindly insert a delayed copy of an uncertain submission after the
original job could have been deleted. Acknowledge only confirmed admissions.
Preserve the [caller recovery path](../../../../architecture/wyrd-design.md#verifier)
and handle each request in a mixed batch according to its owner.

## When deletion is safe

Apply the [same five-minute minimum](../../../../architecture/operations/reliability-and-recovery.md#verification-execution-state-and-recovery)
after settlement for all queued jobs. This
retains nonmanual jobs briefly in exchange for one cleanup rule. It adds
no delay to result visibility or delivery. PostgreSQL owns the clock.

1. Scan bounded tenant pages, including quiet tenants. Require an acknowledged
   publication of the current terminal version and no live lease.
2. Outside locks, verify the matching execution and required history in
   Bifrost in batches. Include terminal outcomes without input or result
   where allowed. Missing, inconsistent or unreadable proof keeps the job.
3. In a tenant transaction recheck the same execution, version, publication,
   state, age and lease before deleting. A replacement key mapping must
   survive removal of the old job. Skip blocked rows and revisit them.
   Report retained counts and oldest age by reason.

[Scribe](../../../../architecture/bifrost-design.md#receipt-handoff-and-cleanup)
continues to own receipts and WAL. Their lifetime never decides whether
a request is new.

## Proof and cutover

Start from accepted Stage 3. First prove a pending Operator delivery can
survive removal of its completed job and a restart, deliver once with
permission and stay blocked after revocation. Then prove the 09:00 case.
Stop old writers before switching admission. Preserve and verify outstanding
work and producer decisions before enabling general deletion. Never resume
old writers against retired data. Keep deletion disabled until every owner
works independently. No dual writes.

- Hold publication of the [tally request](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3562)
  with input `1`. Verify retention, release publication, let the production
  worker remove the exact job and restart. Authorized readback returns the
  same result ID, judgments, `{"words": 1}`, provenance and evidence.
  Repeated authorized cancellation returns settled status. Deny revoked
  and foreign access. Neither path reruns work.
- Race retries, expiry and cleanup on real PostgreSQL. Lose a commit reply
  and restart the writer. Repeated conflicts must return 409 with the
  original ID and leave exactly one execution. Read both results independently
  after valid key reuse.
- Hold confirmation of concurrent keyed attempts. Verify no early group
  activity, then one contribution for the confirmed input. Repeat with a
  genuine refusal. Check ordered group notifications, approval replay and
  PR cancellation before activation.
- A producer using existing inputs must need only its implementation and
  server wiring. A required change to the queue, engine or cleanup fails
  this test.
- Follow the [initiative closeout and read budgets](../../../initiatives/verification-engine/design.md#integration-activation-and-release).
  Drain two cohorts past a page of temporarily blocked rows. Require zero
  eligible jobs, eligible receipts and reclaimable WAL segments after
  release. Account separately for unused history and remaining protected
  data. Keep reads bounded by page, verify warm direct calls issue no SQL
  and preserve published detail at one Bifrost read with no queue lookup.
  Storage savings and throughput are unmeasured. Stage 5 and release are
  separate.
