---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-retirement
spec_revision: 1
requirements: [REQ-002, REQ-008, REQ-009, REQ-012, REQ-013]
depends_on: []
---

# Deliver a scheduled failure after removing its job

Start with [the scheduled delivery journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery/selected.rs#L374).
It proves delivery while publication lags. Today [claim and exhaustion](../../../../crates/wyrd/wyrd-sql/src/queries/operator_dispatches.rs)
join the queue and a foreign key prevents removal. Use the existing
dispatch for the identity and authority needed by [each attempt](../../../../crates/wyrd/wyrd-server-verification/src/operators.rs#L365).
Keep approval replay with 006 and actual expiry under cleanup with 008.

## Delivery order and shared evidence

The [design](../design/notes.md#proof-and-cutover) requires delivery proof
before schedule replay. Verify 001 on main before dependent rollout. Use
the [completed Stage 3 layout](../../../completed/2026/verification-storage.md) for
integration.
Confirm the actual owners and reusable evidence on main before delivery.

| Task | Input and independently reviewable result |
|---|---|
| 001 | A scheduled failure proves shared fenced completion and a self-contained dispatch. |
| [002](TASK-002-scheduled-jobs.md) | Use 001's isolated store and delivery to prove the common job with a real scheduled occurrence and binding read. |
| [003](TASK-003-submission-retries.md) | Use 002's enqueue operation for manual requests, writer uncertainty and the keyed input consumed by groups. |
| [004](TASK-004-group-decisions.md) | Use 002's binding and job operations for group selection, settlement and delivery. |
| [005](TASK-005-review-members.md) | Use 002's job operations for GitHub reservation, comparison and delivery. |
| [006](TASK-006-retained-access.md) | Use 001's independent dispatch status and Stage 3 published reader to inspect, cancel and replay approval after removal. |
| [007](TASK-007-switch-writers.md) | Bring 003–006 together. Install one migration and switch all producers and consumers with deletion still off. |
| [008](TASK-008-retire-jobs.md) | Use 007's ordinary installation for the deletion worker, production races and rebuild acceptance. |

Each merge keeps the ordinary server usable. Follow [REQ-009](../spec.md#persistent-changes-proposed-for-approval).
Build the **one** prospective migration outside the applied sequence on
isolated fresh stores. Extend that same source through the producer tasks.
Only 007 registers it. Use the existing [database fixture](../../../../crates/shared/wyrd-dev-fixtures/src/pg.rs)
and real owner paths. Prove the connected server sees the intended schema.
Land compatible refactors directly. Exercise incompatible changes through
isolated test composition until the switch. No parallel production protocol,
dual writes, new test server, runtime flag or edits to an applied migration.
007 must use the same owner implementations and journey assertions. If
isolation would require duplicate logic, keep the inseparable wiring in 007.
Use controlled removal only to isolate a consumer. It cannot prove
eligibility, deletion or timing.

001 owns the common completion operation for individual and batched
settlement. 004 and 005 consume it through 002's integrated job path.
They depend on 001 for that result, not on each other.
003–005 share admission and completion files and prospective SQL. Coordinate
those edits in merge order. 003 owns input confirmation, 004 owns what
happens once a group has selected its inputs. 005 and 006 share inspection
and approval fixtures. These are write conflicts, not dependencies.
Keep producer-specific decisions and their affected journeys with each owner.
Only 007 needs all four in one batch. Only 008 needs automatic deletion.

### Shared proof

Apply [REQ-012](../spec.md#retire-and-read-back) and [verification scope](../../../../TESTING.md#which-lane-do-i-run)
throughout. Each entry names the cheapest observation for a distinct
failure. Entries are acceptance criteria, not a quota of new tests or runs.
Credit equivalent coverage first. Extend an existing assertion only for a
gap. Share setup across entries. If one observation catches the same
regression, use it once. Record what a narrower check would miss before
expanding coverage.

- **Inspection** verifies ownership and removals in the actual diff.
  Do not add source-text tests. **Unit** cases cover changed pure decisions
  and in-process failures at their owner via `mise run dev:test`.
- **Integration** exercises only a real dependency needed for the assertion.
  For PostgreSQL select exact `wyrd-sql --test integration` cases via the
  [repository wrapper](../../../../scripts/postgres/with-test-postgres.sh)
  through mise. Keep the server out of isolated SQL checks.
- **Journey** covers a real caller, restart or handoff across owners that
  lower tiers cannot prove. Preserve required journeys and negative paths
  on each changed shipped surface. For Rust server cases use
  `mise run dev:journey -- <target> '<filter>'` with `server_verification`
  unless specified. It migrates ordinary stores first. Confirm [actual
  selectors](../../../../TESTING.md#named-tests). Missing fixtures, skipped
  cases and empty selections fail. Serialize Cargo on a shared target
  and users of a shared database lifecycle.

At each changed read measure the spec's statement and wave limits at 1 and
50 with StatementCapture, exact rows and a known hit. Check large seeded
EXPLAIN plans, index use and pruning. Account for waits. Inspect changed
and reused assertions. Run applicable formatting, lint, isolation, boundary
and generated-output checks. Use affected real journeys locally, credit
equivalent selected CI once and reserve combined results for 007–008.
No benchmarks. Append [execution evidence](../../../implementation-execution.md#execution-record)
to each numbered entry with revision, command, observed assertion or artifact
and limits. Link shared results once. Repeat only invalidated coverage.

## Architecture

The queue decides which completion won. The server records the winner's
producer effects in that same tenant transaction. Remove group exclusions,
PR extraction and Operator handling from the generic completion function.
The existing dispatch owns its frozen target, execution and owner IDs,
origin, subject, actor and accepted permission ceiling. Remove its queue
foreign key and both queue joins. Recheck current authority at delivery.
Keep lease fencing, batching, independent deadlines, at-least-once delivery
and nonblocking audit. Never send while settling the job.

## Acceptance

1. **REQ-002, REQ-009.** **PostgreSQL integration.** In the prospective
   migration replace the [completion function](../../../../crates/wyrd/wyrd-sql/migrations/20261220100000_verification_progress.sql#L98)
   and preserve grants. Extend [single and batch parity](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L3822)
   where a replay currently looks like an applied completion. Lose the
   completion reply and retry. Distinguish new winners, replays and stale
   leases. A stale item must not suppress a healthy neighbor.
2. **REQ-002, REQ-008, REQ-009.** **Same SQL fixture.** Extend
   [dispatch uniqueness](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L2095).
   Roll back a failed verdict, then commit and replay. Expect zero then
   one dispatch per frozen target with stable IDs. Remove the parent.
   Claim and exhaust without it, verifying attribution, isolation and
   sibling independence. Reuse [deadline and fencing cases](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L2831).
   A missing join result must not silently strand work.
3. **REQ-008, REQ-012, REQ-013.** **Delivery journey.** Use the scheduled
   failure above. Hold a pending dispatch, remove the completed job as
   a fixture and restart before the five-minute deadline. With the job
   absent, verify one authorized send and its status. Use the same
   parent-absent restart for [revoked owner](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L2584).
   Revoke before the attempt, still inside the deadline. Require refusal
   and no send, so expiry cannot mask a missed permission check. A later
   grant cannot widen the original ceiling. Reuse [transient retry](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L2416)
   for stable dispatch identity. Do not repeat the provider matrix.
   This proves independence, not production cleanup.
