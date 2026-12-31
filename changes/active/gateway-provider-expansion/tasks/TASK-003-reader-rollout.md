---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Keep tenant snapshots usable across the provider rollout

[Phase 3](../design/notes.md#identity-cost-and-rollout) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

An old reader can fail the whole tenant because service.rs decodes all
deployments together. Ship a compatible reader before the first writer.
This protects unrelated calls through snapshot invalidation. TASK-002
supplies the projection which must not advertise inactive combinations.

Extend the existing wyrd-spec gateway contracts, administrative readers
and prepared provider bindings for the four REQ-004 identities. Keep
server writes closed for new values in this revision, even through direct
API calls. No new flag, migration, compatible alias or enabled operation.

## Acceptance

1. Load a tenant snapshot containing existing custom bindings and each
   new REQ-005 adapter and credential pair through the real storage decode
   boundary. Exercise invalidation and reload. Confirm redacted readback,
   continued operation of an existing allowed model and unchanged price
   and payer. No supplier traffic or advertised support for inactive routes.
2. Keep nonreserved custom IDs valid. Accept only the four additional
   builtin: identities in gateway decoding. Reject mismatched identities,
   unknown variants and new-value writes including direct credential,
   deployment and composite apply through the public server. Verify no
   partial state. Existing administration remains operational.
3. Pin this reader-only build by commit. Demonstrate the supported cold
   cutover in an isolated local lifecycle. Drain and stop every old
   replica, verify zero old readers and no traffic, start the candidate
   everywhere, then verify ordinary admin writes and continued refusal of
   all four new identities before restoring traffic. Document downtime
   and the direct upgrade path in operator guidance even if the reader
   and writer ship in one release.

## Handoff boundary

Retain the pinned reader for TASK-004 through TASK-006. Those writers own
compatibility and rollback proof for their values. No tag or deployment
prerequisite for merge. Do not claim rolling upgrades. Overlap requires
[mutual compatibility evidence](../../../../architecture/operations/deployment-and-release.md#rollout-and-version-skew)
and an identified reader-only release installed everywhere first.
Keep release tooling and actual deployment outside this change.

## Verification

Run dev:test on wyrd-spec credential/deployment contracts and server PG
snapshot invalidation checks. Use Rust gateway HTTP and the affected
test_gateway_admin.py journeys under the TASK-001 lifecycle. Run
test:principals:integration for schema changes. Add a focused mise cutover lane for item 3.
Preserve each pinned build:server artifact before the next build replaces
it. Fail on missing or wrong builds. Keep the same tenant on one repository
Postgres lifecycle across both builds. Record versions, stops, traffic,
writes and readback. Fail on any remaining old replica before writes.
TASK-004–006 reuse this lane for their values and rollback.

Apply shared file and Clippy caps, open baseline and evidence rules.
