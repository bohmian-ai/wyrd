---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-pricing
spec_revision: 4
requirements: [REQ-001, REQ-002, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-001]
---

# Select and quote plans from one versioned catalog

Follow the [Rust contract](../../../initiatives/pricing/design.md#rust-contract)
and [pricing specification](../spec.md#1-pricing-contract). TASK-001 removes
the cancellation fallback. Replace the mandatory Free slot and fixed plan
fields in wyrd-spec/src/subscription.rs at the existing catalog decoder.
Keep file input until the publication cutover. Carry the selected terms
through quotes, wyrd-sql/src/queries/subscriptions.rs JSON writes and reads,
cycle processing, the simulator, fixtures, generated projections and workspace
views together. Reuse identifier, currency, decimal, ByteRate and resource
policy validation. No compatibility reader, migration or data conversion.

## Acceptance

1. **REQ-001, REQ-013.** Decode schema version "1" without payment
   credentials. Round-trip an ordered revision with multiple zero-price
   plans and separately a single cap-only plan with concrete limits and
   empty charges and grants. Resolve PlanRef by revision and ID. Verify
   selection, quote, persisted terms and displayed amounts agree even
   without base, ingress or grants. An absent base counts as zero,
   including when first payment is confirmed after Free renews.
2. **REQ-001.** Reject empty catalogs, duplicate IDs or repeated charge
   or grant kinds, unknown fields, versions or tags, invalid references,
   nonpositive or unmatched grants and grants against monthly base.
   Reject positive invoice usage on zero-base plans, including Gateway
   invoicing. Verify no provider call or change to accepted terms.
   At publication cutover check that refusals preserve the live revision.
3. **REQ-002.** Round-trip mixed Invoice and PrepaidOnly charges.
   Apply matching grants before supported overage. A Gateway grant confers
   neither access nor purchased funds. Reject enrollment or a plan change
   requiring unsupported settlement before checkout or activation. This
   includes PrepaidOnly, Gateway subscription charges and, until TASK-003,
   invoiced storage. Verify no dispatch, debit or invoice fallback. Preserve
   existing Gateway admission, cost and budget settlement. Exclude balance
   accounting, purchases, replenishment and Gateway subscription settlement.
4. **REQ-013–015.** Exercise supported enrollment and renewal through the
   existing input and simulator. Verify ordinary OSS startup and
   existing access refusals. Preserve [read budgets](../spec.md#integration-and-activation)
   including zero catalog statements on hosted status. For changed reads
   use StatementCapture at two sizes and large seeded indexed EXPLAIN.

## Evidence

Use focused decoder, round-trip and enrollment refusal checks. Reuse
TASK-001's payment path with an absent base to catch SQL assumptions about
the old serialized price. Keep the persistence check at that boundary.
Reuse existing Gateway evidence for unchanged behavior. TASK-004 proves
live publication refusals and TASK-005 checks browser projections.
