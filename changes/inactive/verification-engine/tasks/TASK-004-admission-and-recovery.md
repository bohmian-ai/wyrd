---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-02, VE-03, VE-04, VE-05, VE-06, VE-07, VE-11, VE-12, VE-13, VE-15, VE-16, VE-18, VE-20, VE-21, VE-22, VE-24, VE-25, VE-27, VE-28, VE-29]
depends_on: [TASK-003]
---

# Admit the acknowledged input and resume only selected progress

[Run only affected checks](../acceptance.md#task-verification-scope) for the queue migration, admission, lease fencing and selected recovery.

Bind 003’s root, charged writer and fold to real Scribe and PostgreSQL.
Vala decides when to advance, defer or stop. The adapters batch IO and
report per-execution facts. Follow [queue contracts](../design/interfaces.md#4-verificationqueue),
[admission exceptions](../design/handoff.md#admission-and-delivery-exceptions)
and [progress selection](../design/notes.md#5-progress-pointer-and-acceptance).

## 1. Install the final queue schema · VE-13, 24

Read `sql/AGENTS.md`. Add one ordered `verification_progress` migration
under `sql/migrations/` as authorized by [VE-13](../spec.md#persistent-contracts).
First rename `wyrd.verifier_executions` in place to `wyrd.verification_queue`.
Install the pointer pair, immutable bucket, lifecycle version, pending
bit, partial index and final constraints in that same migration. Update
`wyrd.renew_verifier_leases` and `wyrd.complete_verifier_executions`,
`sql/src/queries/verifier_executions.rs`, its `pull_requests.rs` and
all callers including fixtures and probes. Leave applied SQL untouched.
Do not add a row copy, transitional schema, compatibility view or payload.

At `VerifierExecutionQueue` change **every** status writer, including
release, retry, park, completion, cancellation and principal revocation.
Advance version and mark pending on admission and actual transitions.
Keep transition time stable across renewal, progress and running-to-running
reclaim. A reservation starts at version zero without publication. First
activation or terminal no-input disposition starts at one. Keep the
reservation bucket when activating and use the queue’s activation-time
`created_at` for the original timeout.

Use the existing `sql/tests/integration/pg_migration.rs` fixture for the
installed schema, permissions, forced RLS, indexes, function references
and cancellation trigger. Leave the real migration rerun to 008.
At the SQL boundary reject missing or partial activated pairs, negative
revisions and malformed digests. Accept the defined no-input exceptions.
Extend the existing two-tenant queue cases for transitions, renewal,
cancellation notification and both completion paths. Check the returned
pair, stable transition times, tenant isolation and indexed pending read
where those operations already run.

## 2. Accept or refuse one submission · VE-02, 03, 11, 15, 16, 18, 20, 21, 29

Pass `runtime/control/service.rs`’s enqueue, schedule,
group and PR inputs through `VerificationEngine::submit`. For a resolved
target pin the actual version and routes before draining inputs. Apply
003’s preflight to runnable plans from every origin. Refuse plans that
cannot fit the recovery limits before activation
without summing mutually exclusive branches. Temporary saturation remains
retryable. Reserve queue capacity then one recording slot, releasing both
on failure. Transfer a single charged root plus reserved continuation to
`outbox/scribe_outbox.rs`. Only matching durable custody of all parts can
release activation metadata synchronously to `runtime/submissions.rs`’s
`SubmissionSink::write`. Dropping the receiver cannot cancel this work.

Use `accept_submissions`, `accept_scheduled`, `accept_grouped` and
`activate_pull_requests`. Keep each receipt with its admission through
sorting. Install revision zero, exact digest and frozen timestamp with
scope, cursor or selected generation in one transaction. Reply and wake
only after commit. Reconcile uncertain admission by original scoped key.
Port `testing/src/verification.rs`’s `VerificationFixture::submit` from
direct SQL to this handoff. `Verification::new` in `runtime/runtime.rs`
already starts the submission outbox independently. Preserve the test
hold on the whole queued runtime in `server/boot/mod.rs`. S2 manually
drives the scheduler and group pass. No competing claims, scheduling,
fitting or Operator worker may consume that fixture's work.

Move the admission readers with the writer. In `VerificationControl`
serve authorized live status for S1 and S2 from the committed queue
identity and selected root through `runtime/inputs.rs`. Use the current
parent and sensitive permissions, audit and [VE-20 probes](../acceptance.md#read-and-wait-observations).
Pending work has no judgment. No dependency on later summary publication.

### Preserve a refused manual submission

Keep the operation-level permission check in `runtime/control/service.rs`
when the target cannot resolve. An authorized caller can still submit
supplied input. Stage its real identity and values without inventing a
runnable plan. Keep the Scribe ACK and batched acceptance path. In S1
submit a keyed unavailable target with claims paused. Require no early
response, then HTTP 202 after commit, one nonclaimable errored identity
with `WYRD_VERIFICATION_400_INVALID_TARGET` and the same ID on retry.
Use the queue fixture in `sql/tests/integration/pg_verifier_executions.rs`
for the existing unready and deleted cases. Preserve their precise codes.
Keep both pointer fields null for a refusal before activation. No claim,
verdict, effect or dispatch. The supplied input remains private. Use a
refusal with a valid group source and current authority in 006.

### Schedule supplied input

In `outbox/scribe_outbox.rs` preserve `record_group_activity` on durable
supplied-input ACK before the admission handoff. In `runtime/groups.rs`
move the input arm of `Sources::read` to the fixed authorized history
reader, retaining first ingest, deduplication and eligibility even on
later refusal. Read only supplied roots in the declared group and source
scope. Keep the scheduling lock and one bounded selection. Exercise
[the real S2 sequence](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups.rs#L1399-L1505)
through two `Support::turn` requests, pending readback, the due group
pass and shared schedule/group commit. Observe the committed transaction
identities and pending generation. Never seed substitute legacy input
rows, invoke the activity hook manually or dual-write. 006 extends this
reader with winning results and checks cutoff and authorization.

### Prove admission at the commit boundary

- **S1, manual HTTP.** Hold Scribe ACK. Require no early 202 or claim.
  Lose the response after commit, retry the key after progress and
  require 202 with the original ID and unchanged selection. A changed
  body returns 409 with `WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT` and
  the original ID. Keep this response check at HTTP.
- **S2, scheduled and grouped.** In the shared batch above observe from
  a second connection. Rollback preserves cursor and pending generation.
  Commit activates once and retains concurrent activity. Compare the
  selected digest with the acknowledged root and the original bucket on
  claim across midnight. A swapped receipt must not activate the wrong
  root. On either capacity refusal release any acquired reservations.
  Reuse 003’s size boundaries.
- **Dropped receiver.** At `runtime/submissions.rs` drop the actual
  receiver paired with `Queued::reply` after staging. Confirm closure
  before releasing ACK, then one committed admission with the original
  root. An HTTP disconnect alone cannot demonstrate receiver loss.
- **SQL conflict.** In `accept_submissions` use the scoped holder and
  request digest even when the body-derived ID exists. Extend the
  [existing batch case](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L891-L923)
  with two changed-body copies in one batch and a later retry. Each
  returns `Conflict { original }`. Keep one errored conflict row, no
  claim or dispatch for it and no change to the holder or its digest.
  007 reuses this case across cleanup.
- **PR reservation.** Race PR cancellation and supersession against late or repeated ACKs under
  the existing membership lock. If activation wins, preserve its pair on
  cancellation. Otherwise keep both fields absent, including refused PR
  members and groups. Preserve truthful identity and reason without
  invented authority, claim, provider, verdict or dispatch. Distinguish
  transient failures retaining pending work.

## 3. Select a batch under a lease · VE-04–06, 20, 25, 29

Use `runtime/{claims,leases,completions}.rs`’s bounded lanes and fair
tenant poll. Claim within reserved slots. Register each non-cloneable
guard with batched renewal before preparation. Bind claim token, remaining
original deadline, routing and pair in one committed return. No blind
reclaim on unknown commit. Release never-started owned claims on stop.
Preserve unrelated Operator scheduling.

Confirm 003’s frozen parts through the keyed Scribe path at
`revision_batch_id`. Borrow immutable bytes until resolved. After custody
only, group ready changes immediately by tenant and operation with stable
lock order. Use one conditional update over unique keys returning applied
IDs and successors. Match running status, live token, expiry strictly after
PostgreSQL statement time, full predecessor pair and next revision exactly
one higher. Use `TenantConn` and RLS without manual tenant predicates.
Keep privileged discovery on typed `OperatorPool` capabilities. No SQL
connection, progress lock or state guard across storage waits.

In Q1 put a stale token, same revision with wrong digest and valid peer
in one update. Only the valid peer advances. In S3’s `Leased` and
`HeldRevisions` hold append and commit separately. No advance before
ACK. Race reclaim in both orders. The new owner inherits the committed
advance or the old writer loses.

- **Uncertain commit.** Lose append replies, regroup adjacent items and expire receipts. Retry
  identical bytes and part IDs. One logical selection survives siblings.
  Lose replies on either side of SQL commit. Reconcile ownership, pair
  and disposition together in one grouped SQL read. The successor proves
  selection, but only live authority permits further work. Retry only the
  unchanged authorized predecessor. Stop on loss or divergence. Never rebase.
- **Release and park.** Hold a required change. Independent computation
  proceeds within budget,
  but no retry, defer, park, graceful release or settlement passes it before
  selection. Deliver approval between check and park and observe one wake.
  Preserve File and evidence barriers. On loss or forced shutdown cancel
  waits and new effects, retain charges through outstanding IO and let an
  unsafe release expire. Progress and renewal leave lifecycle unchanged.

## 4. Reclaim from the selected bytes · VE-07, 12, 20–22, 25, 27–29

Replace `runtime/inputs.rs::InputResolver::latest_state` and duplicate
runner lookups with one authorized SYSTEM query per same-tenant set.
Restrict each execution to its bucket, ID and claimed revision ceiling.
First claim reads just the root. For reclaim order by execution then
descending revision, including the root. Do not use a row limit, per-step
gets or separate pages that reopen the query.

Use [`AuthorizedQueryRunner::run_with`](../../../../crates/wyrd/wyrd-server-bifrost/src/query.rs#L253)
instead of [collecting Arrow batches](../../../../crates/wyrd/wyrd-server-verification/src/inputs.rs#L802).
Pass frame fields to 003’s reader as each batch arrives. Retain only
charged selected bytes. Do not hold a batch through a slice. Require
`QueryTerminalOutcome::Success` and clean EOF. On failure, degraded
coverage or resource exhaustion discard partial results and defer.
The last expected frame alone does not prove a complete stream.

On a successful stream validate each anchor independently. Rebind
authority, approvals, evidence and File handles. Check ownership before
effects, preserve `system_missing` and resolve targets only for work
requiring evaluation. Keep renewal and cancellation available.
S3 stops here at the selected, validated terminal recipe. In 005 drive it
through the settlement transaction and compare the committed disposition
and published result. Keep that part of the control open until then.

Extend S3 in `integration/pg_durable_verifier_work.rs` and
`pg_verification_runtime.rs`. Reuse multi-step graphs with real claims.
Reclaim after attempt release, File publication, routing, compaction,
a wait and terminal choice. Cover interruptions before ACK, between ACK
and selection and after selection across those cases. Reuse §3’s races.
Compare next action, original deadline, remaining spend, exact File,
prompt, calls and selected detail against uninterrupted execution.
Only unselected calls may repeat.

Hide the selected tail on the last claim with a visible sibling. Require
deferral without losing an attempt. In the same S3 fixture return one
corrupt selected frame. Require a distinct private corruption diagnosis,
unchanged pair and retained evidence. Neither condition may dispatch,
reset or fail the graph. Restore the original bytes and resume once.
Leave byte variants to 003. Use the existing preparation failure and
shutdown cases for token loss, released holds and peer progress.
Under queued saturation a direct call and reserved closure still finish.

Use that S3 reclaim for VE-22. Keep selected bytes fixed inside the
limit and return enough exact repeats and losing siblings across batches
to exceed 32 MiB in physical input. Verify the fixture reached the reader.
Compare the same next action, call count and remaining budget. Observe
peak live charges and release through drain. Skipped rows cannot accumulate
in memory. Reuse the completed frames with two endings. Return a valid
`Degraded` terminal and clean EOF, then separately interrupt the stream
before its terminal. Both must defer without dispatch or advancement of
the selected pair. The runner returns `Ok` for the degraded case.

Apply [read probes](../acceptance.md#read-and-wait-observations) at 1
and 50 for first claim and reclaim (one SQL plus one history query) and
uncertain selection (one grouped SQL read). Inspect pruning, scan bytes,
ordering and any spill on the merged implementation. The ordering cost
counts against the existing limits. Keep the oversized fixture at one
execution and reuse ordinary inputs for the batched budget check.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
