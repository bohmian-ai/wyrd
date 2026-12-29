---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-verification-retirement
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-011, REQ-012, REQ-013]
depends_on: [TASK-003, TASK-004, TASK-005, TASK-006]
---

# Install the producer-owned layout and serve mixed batches

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
003–005 supply the three producer stores and working consumers. 006
supplies retained access. The ordinary [completion function](../../../../crates/wyrd/wyrd-sql/migrations/20261220100000_verification_progress.sql#L98)
still handles PR state and excludes groups. Its callers, queue columns and
new owners have to switch together. This task owns the combined behavior
and removal of superseded paths. No general cleanup until 008.

## Architecture

The server composes four producers around one typed job. Producers own
their decisions, the queue owns coordination, Vala owns execution and
Bifrost owns evidence. Replace the old SQL signature, producer-specific
queue columns, branches and repeated input attachment in one switch.
Use the same implementations as the isolated proofs. Preserve the Vala
interfaces, one commit per tenant batch, grouped completion and the
queue-free direct path. No dual writes or populated pre-release upgrade.

## Acceptance

1. **REQ-001, REQ-002, REQ-009, REQ-013.** **Inspection.** Require old
   writers stopped before activation. Trace all four producers through
   [submission](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs),
   claim, [completion](../../../../crates/wyrd/wyrd-server-verification/src/group_commit.rs)
   and publication. Check 004 and 005 consume 001's winner decision.
   An existing input must admit another producer with only its own
   implementation and server wiring. Remove isolated wiring and obsolete
   paths. An old branch can survive a happy-path journey, so check the
   actual SQL, handlers and worker composition directly.
2. **REQ-002, REQ-009, REQ-013.** **Migration integration.** Promote the
   prospective migration with all callers and fixtures into [ordinary
   installation](../../../../architecture/operations/deployment-and-release.md#verification-queue-installation).
   Use [the existing leased sequence](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_migration.rs#L1280)
   on an empty store and rerun it unchanged. Check one application,
   checksums, REQ-009 columns, indexes, signatures, grants, tenant-first
   keys, forced RLS, cross-tenant denial and invalid shapes. Preserve lease
   renewal and cancellation notification. Verify startup rejects incorrect
   schema or RLS. A cloned fixture misses registration errors. Credit
   selected CI's `mise run test:sql` when it covers these cases.
3. **REQ-001–007, REQ-009.** **Writer integration with PostgreSQL.**
   Mix producers in one tenant batch and commit another tenant independently.
   Count one admission commit per tenant batch. Lose a commit reply.
   Compare each item's outcome, durable identity and job count for replay,
   refusal, conflict and unresolved admission. No repeated activity.
   Verify rollback retry at both boundaries. In that same fixture, roll
   back a mixed completion after a producer effect. No new winner,
   baseline, extraction marker or dispatch may survive before retry.
   With stale and healthy completions together, compare individual and
   batch winner effects, dispatch IDs and baseline
   order after lost replies. Check external IO stays outside settlement
   locks. Exercise only mixed behavior missing from 001–005.
4. **REQ-002–004, REQ-006, REQ-008, REQ-011–013.** **Ordinary server
   journeys.** Connect 003's confirmed input to 004's real group selection.
   Check the ordinary server still retains completed jobs. Verify the
   [held direct reply](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_direct_execution.rs#L612)
   with a positive capture control and zero SQL, queue operations or
   Bifrost queries. Release retry descriptions and examples with the
   behavior. Verify changed HTTP, MCP and SDK projections, including
   refusals. Reuse the earlier assertions and equivalent selected CI for
   unchanged surfaces, approval and dispatch access, deadlines, takeover,
   cancellation, revocation and publication after restart. Recheck only
   the paths and read budgets affected by ordinary wiring.
