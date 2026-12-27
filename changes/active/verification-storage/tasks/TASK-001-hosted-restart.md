---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-015]
depends_on: []
---

# Recover one submitted review through real storage

Deliver the [first useful result](../design/notes.md#first-useful-result).
Today HostedClaim::stored_state reads latest_state. Exercise the real
submission, worker and settlement owners on isolated fresh stores with
the selected Vala path. Include the bounded effects this graph needs.
Reuse the [accepted engine](../../../completed/2026/verification-replay.md)
and its canonical reader. The host supplies IO, never a second replay engine.

## Delivery order and shared evidence

Merge and verify 001 on main first. Its real records and fenced claim
unlock 002 (admission and effect limits) and 003 (settlement and publication).
004 consumes 003's published versions for direct and authorized reads.
005 joins those reads with 002's origins for dependent consumers. 006
activates the proven paths together. Keep these review boundaries because
a successful restart cannot prove admission safety, publication ordering,
authorization or downstream selection. No separate schema or test-only PR.

Through 005, exercise the actual prospective owners in isolated test
composition. Keep production wiring, leased installation, grants and
registrations unchanged. No runtime switch, parallel service, copy of
the schema, dual write or fallback. The [SQL migrator](../../../../crates/wyrd/wyrd-sql/src/lib.rs#L48)
embeds its directory. Keep the single prospective migration outside that
discovery path until 006 moves it into place. Use the existing test server
and resource injection. Never run candidate DDL against shared stores.
Serialize conflicting edits to the queue SQL, outbox, runtime and shared
fixtures. Independent work need not wait for unrelated edits. Coordinate
shared Cargo targets and repository Postgres lifecycles separately.

All tasks follow [revision 1](../spec.md) and [verification scope](../../../../TESTING.md#which-lane-do-i-run).
Add execution evidence to each numbered item (revision, command, observation,
limits). Reuse unchanged replay assertions. For every changed read apply
REQ-015 locally at its owner, including positive controls, StatementCapture
at 1 and 50, seeded EXPLAIN, pruning and actual wave counts. Account for
moved waits. Check both the new path and continued normal service.
Use focused `mise run dev:test -- <package> '<filter>'` for library cases,
`mise run dev:journey -- server_verification '<filter>'` for server cases,
and [SQL rules](../../../../crates/wyrd/wyrd-sql/AGENTS.md) with `mise run test:sql`
for SQL integration. dev:journey runs normal migrations first. Its green
setup alone cannot prove the isolated schema. Require actual passing cases
with the intended services. Apply relevant formatting, lint, dependency,
tenant and generation checks. Reuse equivalent selected CI evidence for
broader coverage. No benchmarks or rebuild gate here.

## Acceptance

1. **REQ-001–003.** On an isolated repository Postgres installation exercise
   the in-place rename, final pair constraints, admission bucket, pending
   index, functions and forced RLS with two tenants. Inspect actual Scribe
   records from server-outbox and bifrost-storage. Require one pinned root
   and incremental private frames in the right bucket. Verify normal boot
   still serves cumulative checkpoints without registering either new table.
2. **REQ-005–008, REQ-015.** Extend pg_queued_admission and
   pg_durable_verifier_work beyond manual state mutation. Drive a real
   bounded review through submit_history, full input ACK and revision-zero
   commit. Stop before park, discard worker memory and reclaim. Withhold
   the tail, show a sibling, interrupt after valid frames, inject an
   unsupported version and corrupt a predecessor separately. Assert the
   specified diagnostics, original deadline, no new attempts or provider
   and tool calls even on the final claim, and available cancellation.
   Restore the chain and approve. Only publish runs next. Compare exact
   receipts, counts, spend and ordered detail against uninterrupted work.
3. **REQ-008, REQ-015.** Extend batched_checkpoints_recover_exactly_the_accepted_batch
   with both takeover orders, a stale and healthy row together, expired
   leases and lost append and commit replies including expired receipts.
   Hold one frame ACK. Check coalescing without blocked independent work,
   no early advance, one logical successor, identical retries, grouped
   reconciliation and no continuation from a loser. Pin first claim,
   reclaim and reconciliation costs.
4. **REQ-007, REQ-009.** Stop again after terminal selection before commit.
   Reclaim beyond expiry and attempt exhaustion. Verify one fenced settlement
   with original ID, timing and detail without another judgment. Publication
   retry and competing dispositions belong to 003.
