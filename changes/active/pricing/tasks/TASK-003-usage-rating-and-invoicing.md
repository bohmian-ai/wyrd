---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-pricing
spec_revision: 4
requirements: [REQ-008, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-002]
---

# Invoice standalone storage alongside ingress and use decimal GB

Follow the [rating design](../../../initiatives/pricing/design.md#usage-rating)
and [approved specification](../spec.md#4-usage-rating). TASK-002 supplies
the charges and grants. Enable enrollment for invoiced storage only when
settlement works. Other unsupported charges remain unavailable.
Keep calendar estimates separate from invoices.

Extend the ingress-only subscription path from UsageReports::accepted_between
in wyrd-server-analytics through wyrd-gateway's CycleCharges to tenant_policy
cycle settlement in wyrd-server-platform. Reuse the latest proven storage_hourly
revisions for whole hours and ordered lifetime effects for exact overlap
within split hours. Require proven coverage through the billed interval.
Avoid rescanning raw history per segment. Reuse invoice
delivery, reconciliation and corrections. Change StoragePricing, usage and
invoice contracts, generated consumers, quota inputs, UI, SDKs, docs and
examples together. Leave Gateway subscription settlement and purchased
funds outside this task.

## Acceptance

1. **REQ-010, REQ-012–014.** Enter 1 GB in Resources, observe exactly
   1,000,000,000 bytes on the server and reload 1 GB. Verify prices and
   accepted terms are unchanged. Preserve integer bytes and explicit
   nonzero ByteRate denominators. Use Decimal included_gb_month and
   overage_per_gb_month across storage pricing and its projections.
2. **REQ-010, REQ-013.** Compare a full UTC calendar month's estimate
   at its scheduled revision and actual duration with current storage and
   a different anniversary period. Show limits, measured use, grants and
   rates separately. Preserve provisional state and estimate-only 12-place
   truncation. Unpriced categories contribute zero, absent pricing gives
   no estimate and incomplete priced data withholds that category and total.
3. **REQ-011.** Split 5 GB accepted ingress across reports and retry
   delivery. With 3 GB included, observe 2 GB excess. Hold 2 GB for half
   a subscription cycle. Verify 1 GB-month measured and 0.75 billable
   after a 0.25 grant. Apply each allowance once, independently of limits,
   with no rollover. Compare separate issued lines and simulator receipts
   against independently calculated amounts.
4. **REQ-008, REQ-011.** Carry incremental storage grants through quote,
   reservation and cycle segments. A halfway upgrade from 1 to 3 GB-months
   adds 1 GB-month for future use. Preserve unused allowance and prior
   excess. Use unequal confirmed lifetimes across a mid-hour rate
   change. Check integer byte-microseconds on each side at accepted terms,
   normalized by the full cycle duration. Exclude unfinished uploads,
   duplicate references and Bifrost files. Usage exactly at renewal belongs
   only to the next cycle. Reject estimates based on current capacity or
   proportional allocation of whole hours.
5. **REQ-011, REQ-013.** Aggregate by resource and rate before rounding.
   Two USD 0.004 amounts together and a separate USD 0.005 line each
   invoice as USD 0.01. Check pre-tax amounts, provider tax and totals.
   Preserve the 24-hour reconciliation window, withholding unverifiable
   charges and notifying eligible shortfalls. With missing or ambiguous
   storage history, withhold storage while billing verified ingress.
   Correct a storage overcharge
   twice. Observe one credit or refund, an unchanged issued invoice and
   distinct ingress and storage excess and corrections in Usage.
6. **REQ-013–015.** Verify existing usage reads and permission refusals
   across Rust, Python, TypeScript, HTTP and MCP. Keep calendar reports
   within one request, four product SQL statements and two Bifrost reads
   in one metadata wave then one parallel analytical wave. Preserve the
   [other read ceilings](../spec.md#integration-and-activation), including
   zero extra reads for local charts and export. Check changed reads with
   StatementCapture at two sizes and large seeded indexed EXPLAIN without
   scans of the full table or sorts. Preserve hot-path budgets.

## Evidence

Check units, grant arithmetic, exclusions and rounding at their owners.
Reuse existing storage coverage and Scribe usage evidence. Extend the
subscription invoice journey through real Bifrost, WyrdTestServer,
PostgreSQL and simulator receipts for the measurement and settlement gaps.
Use selected SDK and MCP integration results for affected reads. TASK-005
covers browser presentation and the Resources round trip.
