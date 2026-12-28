---
id: TASK-011
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-003, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-007, TASK-007-remediation]
---

# Grant output alone and count it across Oracle peers

007 established four logical identities. Complete [the administrator path](../design/notes.md#3-grant-and-enforce-scoped-sql-access)
and prove what a real peer returns. Keep the [grant example](../design/sql-grants.md)
in this packet until activation. Use [shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 011, 012.** As a User administrator read `tenant_id` from
   `Principals::me`. Show the existing [ExecutionGrant mapping](../../../../crates/vala/vala-sql/src/queries/olap_catalog.rs#L109-L156)
   for summary, input, progress and output. Exercise the example through
   the real role binding for `bifrost_query:read` with a table scope and
   independent parent access. Check the example's IDs against the owner.
   A foreign tenant's UID or a physical UID must confer no execution rows.
   No wire, catalog, tool or role-default changes. Supply 012 with the
   same scoped setup for summary.
2. **REQ-003, 011, 015.** Adapt [the distributed reader case](../../../../crates/wyrd/wyrd-testing/tests/bifrost/oracle/distributed.rs#L2061)
   on the isolated path. PeerCluster uses WyrdTestCluster's shared
   PostgreSQL fixture. Select that store and both sources on producer,
   coordinator and executing peers. Keep the ordinary case. Require actual
   remote work and real writes spanning two parents. Keep the direct
   producer. Also run a queued claim on a worker-capable target sharing
   the store. For an authorized parent retain a distinct losing candidate
   beside the selected outcome. Hold back terminal publication, then
   release it. Derive expected IDs and counts from those writes. Compare
   both local and peer results over live and persisted rows. Neither
   candidate is visible before publication, only the winner afterward.
3. **REQ-011, 012, 015.** With output alone, read only winning outputs,
   never summaries, progress or private candidates. Check authorized IDs
   and counts before and after revocation. An uncovered join must refuse,
   and expressions, aggregates and pages cannot reveal another parent
   or tenant. Reuse 004/007's local matrix, diagnostic, stream revocation
   and receiver cost proofs. Keep the distributed differences here.

Use one focused role journey for item 1 if the peer setup cannot exercise
the User flow. For items 2–3 use the [serialized Oracle setup](TASK-007-remediation.md#execution-record)
with repository Postgres after migration, `-P journey --test-threads 1
--run-ignored=all --no-tests=fail --test oracle` and only the exact
affected case names. Plain `dev:journey` skips the ignored peer case.
