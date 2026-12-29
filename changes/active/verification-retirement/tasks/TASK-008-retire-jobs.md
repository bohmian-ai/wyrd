---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013]
depends_on: [TASK-007]
---

# Drain eligible jobs and prove the rebuild on a fresh installation

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
007 supplies the ordinary layout and independent consumers. Extend
[worker supervision](../../../../crates/wyrd/wyrd-server-verification/src/runner/publication.rs)
with bounded cleanup using the existing [publication owner](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/publication.rs)
and published reader. Leave [receipts](../../../../crates/vala/bifrost-ingest/src/scribe/receipt_cleaner.rs)
and WAL with Scribe. This is the only task enabling general deletion.
Keep benchmarks, throughput optimization, deployment and release separate.

## Architecture

The background worker deletes jobs using only terminal state, age,
lease and verified publication. No producer callbacks, manual-key rules
or historical lookups specific to a trigger belong in cleanup. Retain
jobs with missing proof. Preserve the five-minute minimum for every
origin, current tenant and parent checks, and independent Scribe receipt
and WAL retention. Keep the direct path and existing delivery deadlines
unchanged.

## Acceptance

1. **REQ-001, REQ-010.** **Inspection and unit.** Trace the worker's
   decision through the same published reader as 006. Check no
   producer branches, per-job reads or locks across Bifrost IO. Reuse
   reader validation. Cover changed comparison logic with matching
   tenant, execution, admission, parent, terminal version, disposition,
   selected pair and result, varying only distinctions the owner does not
   already prove. A legitimate inputless end still needs parent proof.
   Missing, conflicting or unreadable history cannot authorize removal.
2. **REQ-003, REQ-009, REQ-010, REQ-012.** **PostgreSQL integration.** Exercise
   the conditional deletion at the five-minute boundary by database time.
   Hold a lease, delay the current acknowledgement, race a stale version
   and change state between page selection and deletion. The final tenant
   transaction must retain every changed or ineligible ID. Lose the delete
   reply and repeat safely. Check quiet-tenant discovery at one statement
   and indexed page access. Keep this state matrix out of SDK tests.
3. **REQ-002–004, REQ-010–013.** **Production cleanup journey.** Share
   the two cohorts in entry 5. Only the real worker may remove jobs here.
   Compare the same active jobs, pending
   deliveries and producer decisions before restart, after restart before
   cleanup and after the first production pass. Hold [tally](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3593)
   with input `1` at publication. Observe live retention and release.
   Race authorized cancellation with actual worker deletion. Verify audited
   run permission, settled status and no new work. Restart, read and cancel
   again. Compare the result ID, judgments, `{"words": 1}`, evidence and
   provenance. Count one execution. Resume 003's delayed writer after
   removal. Check no new admission, claim or delivery. Use 003's
   cross-replica race after restart at expiry, this time with concurrent
   cleanup. Require a single replacement, its ID on each matching reply
   and conflict in the new window, survival of the new mapping after
   deletion and independent readback of both results.
4. **REQ-005–008, REQ-010–012.** **Same journey, surviving consumers.**
   Sample schedule, group and PR decisions in those cohorts. Check
   original execution and delivery IDs, latest binding, approval receipt
   and retained status after restart. Hold Operator delivery past expiry
   and cleanup. Verify exhaustion and attribution with no late send.
   Reuse 001's pre-deadline proof and 002–007's detailed variants.
   This checks actual deletion side effects that fixture removal cannot.
5. **REQ-010, REQ-012, REQ-013.** **Integrated drain.** Use real workers.
   Hold publication and [WAL handoff](../../../../architecture/bifrost-design.md#receipt-handoff-and-cleanup)
   beyond ordinary eligibility. Compare reported counts and oldest ages
   per reason with independent fixture expectations. Check exact survivors
   and removal of eligible IDs both in a quiet tenant and past a full
   blocked page. Capture the whole proof and delete page at
   two PostgreSQL statements, one Bifrost statement and three waves maximum.
   Release both holds, stop arrivals and require every released ID to
   disappear after repeated sweeps. Derive receipt eligibility and
   reclaimable segments from receipt times and WAL positions independently
   of cleaner counters. Require zero eligible jobs, eligible receipts and
   reclaimable WAL segments. Receipt removal cannot reactivate work.
   Account for protected data, producer storage and unused history bytes.
6. **REQ-002, REQ-011–013.** **Rebuild closeout only.** On the [integrated
   installation](../../../initiatives/verification-engine/design.md#integration-activation-and-release)
   connect direct execution and queued restart after selection to settlement,
   deletion and authorized readback. Credit 007's identical migration rerun,
   applicable CI, shipped CLI, HTTP, MCP, Rust, Python, TypeScript and UI
   journeys including denial, and unchanged Verify, Home and Drift budgets.
   Run `mise run gate` once at closeout as required by REQ-013. Count each
   covered lane once. Keep missing integrated proof explicit at handoff.
