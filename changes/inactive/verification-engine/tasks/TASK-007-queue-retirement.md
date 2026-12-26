---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-verification-engine
spec_revision: 7
requirements: [VE-11, VE-16, VE-18, VE-19, VE-20, VE-23, VE-25]
depends_on: [TASK-006]
---

# Retire eligible queue rows and preserve evidence

[Run only affected checks](../acceptance.md#task-verification-scope)
for queue retirement, replay and retained reads.

Use 005’s published winner and 006’s retained reads, grant identities,
group selections and GitHub receipts. Retire coordination state only.
Keep existing storage retention, receipt windows and WAL handoff intact.
Duplicate and abandoned history bytes are measured, never deleted here.
Follow the [retirement rules](../design/growth.md#retirement-rules).

## 1. Retire a row without losing its lookup · VE-16, 18–20, 23

Extend 005’s background supervision with bounded settled-row sweeps,
including tenants with no pending work. In `sql/src/queries/verifier_executions.rs`
select a keyset page with publication cleared, verify published terminal
identity in a set outside SQL, then lock and recheck status, version, pair,
lease and dependencies in one tenant transaction. Serialize new pins with
removal. Inspect scope and lookup in `verifier_executions/pull_requests.rs`,
including latest, current and historical requests. Retain indefinite keyed
replay proof, latest binding, group digest and previous verdict, schedules,
approvals, dispatch, publication and PR dependencies until proven released.
No new per-run tombstone or cascade into evidence.

### Preserve retry identity

Extend 004’s replay case across two sweeps. The changed-body conflict
has no key of its own. Retain it while it is the only proof. Check that
the original holder and conflict row survive before retry. Hold publication
and retry both bodies. Require the same ID or 409, unchanged terminal
identity and no reinsertion, publication, claim or dispatch.

For the other [VE-23 scopes](../spec.md#resource-and-installation-proof)
repeat the original scheduled window via `accept_scheduled`, group digest
via `accept_grouped` and superseded PR review key via `requested_pull_request`.
Expect the original identities, unchanged cursor and newer pending
generation and no reactivation. An unkeyed submission gets a fresh ID
while the retired execution remains readable.

## 2. Drain two cohorts and account for storage · VE-11, 20, 23, 25

Use the production sweep in the existing runtime journey. Reuse S5
for retained PR access and the existing Scribe promotion fixture to
observe the WAL handoff. Use the same cohorts for [cost measurements](../design/growth.md#required-regression-coverage).

- Hold one dependency and a WAL handoff past receipt eligibility.
  Place eligible rows beyond a page of pins. Require progress without
  further inserts. Add a pin during removal to exercise the transactional
  recheck. Release the holds and drain again. At 1 and 50 check the
  exact eligible sets, indexed plan and fixed statement count.
- Require zero eligible rows, receipts or reclaimable segments after
  repeated sweeps. Record remaining pins by reason and age. Verify
  retained evidence and check 006’s refused group source after a sweep
  before its first selection. Queue retirement cannot erase history.
- Vary depth at fixed concurrency using 001’s schedules. Separate fixed
  queue fields, payload and frame bytes, attempts, accepted batches,
  mutations, attributable WAL, pending segments, receipt age, cleanup lag,
  retained evidence, orphan bytes and live charges. Report increases too.
  Global database size and LSN deltas cannot attribute a run’s costs.

Count retained orphan and duplicate bytes separately from eligible
queue, receipt and WAL residue. The latter must drain even when the
former remain. No storage rewrite or new cleanup protocol.

Give 008 the real retirement path and retained terminal anchor.

[Spec](../spec.md) · [Control commands and evidence conventions](../acceptance.md)
