---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-005]
---

# Activate one hosted format on a fresh installation

Switch the proven paths from 001–005 through the [normal installation](../design/notes.md#activation-and-acceptance)
and real server entry points. This is one inseparable production change.
A migration alone breaks existing SQL callers. A writer alone strands
readers. Keep behavior and focused tests in the earlier owners so review
here can concentrate on wiring, removal and production-path evidence.
Apply the [shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Acceptance

1. **REQ-001–003.** Move the proven migration into wyrd-sql once. Switch
   all relation users including approvals, PRs, drift baselines, target,
   dispatch and workspace deletion. Activate both Bifrost registrations,
   grants, outbox, runtime hosting and queue-only paths, scheduler, worker,
   publisher, Oracle, downstream consumers and fixtures together. Remove
   superseded physical registrations, cumulative recovery, separate result
   retries and obsolete isolated wiring. Inspect normal dependencies,
   startup and registered tables. Keep public logical names and independent
   stores. Publish matching grant documentation. No compatibility paths.
2. **REQ-001–003, REQ-008–010, REQ-015.** On empty stores run the normal
   leased sequence twice. Inspect one application, unchanged schema and
   checksums, startup rejection of incorrect schema or RLS, grants, tenant
   isolation, invalid pairs, index plans, lease functions and cancellation
   notification. Cover pg_migration and affected SQL clients via test:sql.
   An already migrated dev:journey database alone cannot establish this.
3. **REQ-004–011, REQ-015.** On that installation start the normal server,
   run both modes, interrupt selected work and restart through settlement
   and delayed publication. Check provider counts, original approval and
   result, live versus published access and retained queue rows. Run the
   earlier storage journeys through activated wiring. Reuse unchanged
   lower-level evidence, including replay, and recheck all invalidated
   costs, races, failure branches and caller paths. No test-only selector
   may be necessary for success.
4. **REQ-011–015.** Locally cover changed HTTP routes and affected consumer
   journeys including group, PR, permission denial, wait timeout, feedback,
   cancellation and independent dispatch. Reconcile selected CI and merged
   evidence for real CLI, MCP and Rust, Python and TypeScript journeys with
   repository Postgres. Start from the SDK durable verifier work, orchestration,
   capacity and real-time suites. Check wyrd-cli's pg_tests and github_journey
   and wyrd-mcp's bifrost/mcp/verification cases. Inspect selected cases in
   test:cli:journey, test:bifrost:journey:mcp, py:test:integration and
   ts:test:integration. A passing lane name alone proves no particular flow.
   Verify success, refusal and access denial separately through supported
   operations on each affected surface. Run missing coverage explicitly. A provider smoke test cannot establish restart.
   Verify docs and boundaries, including check:deps and check:tenant-isolation.
   Confirm the combined result on main using equivalent evidence once.
   Retain settled rows and leave deletion, performance claims and release
   outside this packet.
