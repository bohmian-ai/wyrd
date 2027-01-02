---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-pricing
spec_revision: 4
requirements: [REQ-007, REQ-008, REQ-009, REQ-013, REQ-014, REQ-015]
depends_on: []
---

# Give Free its own subscription and end canceled terms explicitly

Follow the [lifecycle design](../design/notes.md#subscription-lifecycle)
and [approved spec](../spec.md#3-subscription-lifecycle). A workspace
administrator can choose Free, change plans or end service. Today quotes
infer status from price and cancellation depends on the catalog's Free plan.

Keep the current catalog input and simulator. Extend the quote and term
rules in wyrd-spec/src/subscription.rs and the existing tenant_policy
subscription, cycle and deletion handlers in wyrd-server-platform.
Carry explicit intent through wyrd-sql subscription queries, startup,
admission, tenant HTTP and SubscriptionSection.tsx. Reuse scheduling,
reconciliation and enforcement. Keep affected projections together.
Removing the fallback first lets the next task replace the fixed catalog
shape without changing lifecycle semantics. Leave pricing types, new
metering and billing transport replacement to their owning tasks.

## Acceptance

1. **REQ-007.** Enroll in Free without checkout or payment details.
   Verify active UTC monthly terms with short-month clamping. Exhaust a
   resource and observe refusal at its effective cap and no excess invoice,
   even for late usage. Preserve distributed admission, counters, operator
   overrides, workspace restrictions and shorter-retention acknowledgement.
2. **REQ-008.** Confirm first payment halfway through Free. Check the full
   fee on the receipt, full grants and a new anniversary one calendar month
   from confirmation, clamped only for a short month.
3. **REQ-008.** Confirm a higher paid fee halfway through a term. Charge
   half the difference and add 10 GB for a 10 to 30 GB change. Preserve
   unused allowance and accrued excess. Schedule lower or equal fees for
   renewal. Exercise both undo and a completed paid-to-Free change, checking
   the original terms after undo and active Free limits after the change.
4. **REQ-009.** Cancel Free and paid terms separately. Keep access until
   expiry, then verify no fallback, renewal or new chargeable work. Check
   final settlement, retention and authorized billing, export and
   resubscription. Warm admission must add no SQL.
   Distinguish nonpayment and deletion from cancellation.
5. **REQ-009.** Cancel during pending checkout. Expect HTTP 409 and no
   scheduled cancellation. Confirm the upgrade within its quote window and
   replay confirmation. Observe one incremental grant. Confirm separately
   after deletion and verify neither renewal nor Free enrollment resumes.
6. **REQ-013–015.** Compare tenant HTTP and browser states for Free,
   scheduled downgrade, scheduled cancellation and ended service. Verify
   refusals and ordinary OSS startup without hosted status. Hosted status
   costs at most one request, one product SQL statement and one wave,
   with no catalog statement, Bifrost read or provider call. For changed
   reads use StatementCapture at two sizes and large seeded EXPLAIN per
   [REQ-015](../spec.md#integration-and-activation).

## Evidence

Check quote arithmetic and admission at their owners. Extend only missing
persisted transitions in the existing server_platform tenant_policy
subscription, cycle, nonpayment and deletion cases with repository PostgreSQL
and the simulator. Reuse unchanged recovery evidence. TASK-005 combines
the workspace browser states with published plans.

For all five tasks follow [verification by stage](../../../../TESTING.md#which-lane-do-i-run).
At handoff select affected cases, required changed-surface journeys and
applicable checks, including `mise run codegen:check` for changed contracts.
Reuse equivalent evidence. Reserve full lanes for integrated coverage or
required CI. Missing prerequisites fail. Record results against the
acceptance items they prove.
