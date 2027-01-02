---
id: SPEC-pricing
revision: 4
status: approved
---

# Pricing and hosted subscriptions

A platform operator can publish a new set of plans without restarting Wyrd.
A workspace administrator can choose Free or a priced plan, see what usage
costs and cancel without being enrolled in another plan. A change to the
offers leaves existing agreements intact. An ordinary OSS installation
continues to work without a catalog, payment credentials or a subscription.

This specification covers the five goals in the [roadmap](../../initiatives/pricing/roadmap.md).
The [change notes](design/notes.md) and [shared design](../../initiatives/pricing/design.md)
record the approved decisions.

## 1. Pricing contract

**REQ-001 · One catalog.** Use the [versioned Rust contract](../../initiatives/pricing/design.md#rust-contract)
in wyrd-spec for imports, server validation and generated projections.
Schema version "1" selects the decoder. A revision identifies one immutable
ordered set of plans. PlanRef selects one ID within it. Changing limits,
rates, grants or membership requires a new revision. Reuse identifier,
currency, amount and resource policy validation. Accept one cap-only plan,
multiple zero-price plans and plans without a base fee or ingress. A cap-only
plan has concrete limits and empty charges and grants. No built-in tiers.

Validate without payment credentials. Reject empty catalogs, duplicate IDs,
duplicate charge or grant kinds within a plan, unknown fields or tags, invalid
references, nonpositive grants and grants without a matching charge. Monthly
base has no grant. Treat an absent base as zero. Reject positive
invoice-backed usage rates on any zero-base plan, including Gateway
funding that would invoice consumption. Check each refusal leaves the active revision unchanged
and causes no provider call.

**REQ-002 · Funding.** A metered charge declares Invoice or PrepaidOnly.
Apply the matching included amount first. Invoice accrues supported overage.
PrepaidOnly describes eligible workspace funds in the plan currency. A
Gateway allowance conveys neither access nor purchased funds. Verify a
mixed invoice and prepaid document round trips. An attempt requiring
unsupported funding must fail before dispatch, debit or invoice fallback.

The [future Enterprise funding rules](../../initiatives/pricing/design.md#subscription-funding-and-replenishment)
describe balances surviving renewal, plan changes and cancellation, with
independent top-ups. This revision proves representation and refusal only.
Purchases, replenishment, balance accounting,
overspend policy and Gateway subscription settlement are outside this change.
Preserve current Gateway cost calculation, admission and budget settlement.

## 2. Catalog management and billing activation

**REQ-003 · Activation.** Supply one optional shared billing authority at
startup. Without it, omit catalog and subscription administration, offers,
commercial requests and provider work. Usage, estimates, cleanup and quota
controls remain usable. With the adapter but no published catalog, allow
authorized publication and preserve accepted terms. No new enrollment until
publication. Exercise both startup modes and verify that publishing alone
cannot authorize checkout. Preserve the existing workspace and platform
permission checks on every operation, including direct HTTP calls.

**REQ-004 · Live publication.** Authorized operators read and publish the
deployment catalog through the platform HTTP API. YAML and JSON use the same
validator. PostgreSQL owns immutable revisions and identifies the active
revision. Retain all revisions. Keep tenant calendar pricing and Gateway
model prices independent. Each billing-enabled replica loads the active
catalog at startup and refreshes it in the background on publication via
LISTEN/NOTIFY and on listener reconnect. A successful lookup with no
published revision is a loaded empty state. Offer and Pricing reads use
memory even in that state. They never initiate a catalog load. This leaves
the durable reservation check in REQ-005 intact.

Reuse the Gateway catalog recovery pattern. A failed lookup never establishes
an empty catalog. Keep serving the last successfully loaded state and retry
in the background without waiting for another publication or a customer
request. Each attempt uses the single indexed lookup in REQ-015.

Publish on one running replica and observe the changed offers on another without restarting. Restart and verify the same
active revision. Exercise publication at the startup boundary between
listener registration and the initial lookup, in whichever order they run.
Verify the replica adopts that revision without another publication. Also publish while a
replica is disconnected from notifications and verify it catches up after
reconnect without a restart. Separately, fail a refresh after publication
while the listener stays connected. Verify the prior offers remain visible
from memory and a superseded quote cannot start checkout. Restore access
and observe the new revision without another notification or restart.
Unauthorized administration must neither disclose the catalog nor mutate it.

**REQ-016 · Catalog persistence.** The new wyrd-sql migration creates
`platform.subscription_catalogs` for validated plan terms shared by all
workspaces. Store the immutable revision key (primary key), the typed catalog
document and publication order. Index publication order for a deterministic
latest-revision lookup. Enable and force RLS with an operator-only policy
using `wyrd.operator_session()`. The approved [platform exception](../../../architecture/wyrd-security-posture.md#postgres-tenant-binding)
omits `data_tenant_id` on this deployment-wide table alone. Existing
tenant-scoped agreements keep their isolation. Verify a tenant session
cannot read or publish catalog rows and a reused revision cannot overwrite
terms. Check active lookup against a large revision history.

**REQ-005 · Quote boundary.** Before reserving a change, refuse a superseded
unreserved quote even if the replica has not processed the notification.
Overlap publication and reservation. Classify the outcome by the durable
reservation boundary, without relying on notification timing. A rejected
quote causes no checkout or entitlement change. Conversely, reserve before
publication, then retry after replacement and restart. The original actor,
request identity, plan revision, amounts, grants and limits must still
govern that operation. An accepted plan renews under its pinned terms
unless an authorized transition changes them.

**REQ-006 · Billing integration.** Follow [decision 2.6](../../initiatives/pricing/design.md#catalog-ownership).
The shared server accepts `Option<Arc<dyn BillingAuthority>>` in `StartInputs`.
Reuse one adapter per process and return typed `BoxFuture` results from
checkout submission, operation lookup, invoice and credit delivery, and
portal creation. Keep provider identity mapping and URL validation with
the adapter. Wyrd validates the corresponding workspace, operation or
document, terms and amount before applying results. Mismatched receipts
must leave the operation unsettled. Verified provider notices trigger shared
reconciliation. Browser returns cannot confirm payment.

The existing simulator implements that interface for tests and local
development. Preserve checkout and portal pages, failure injection, retries
and recovery. Verify a duplicate confirmation across restart grants once
and a provider outage preserves current access. Use two authorized workspace
administrators in separate tenants to check that changing the tenant or
operation reference cannot expose a portal, apply a receipt or change terms
across tenants. Enterprise owns direct
Stripe calls, credentials, webhook verification and sandbox checks. OSS
builds independently. No new provider calls, dispatch, allocation or
database waits on verification, Gateway or Bifrost hot paths.

## 3. Subscription lifecycle

**REQ-007 · Monthly terms.** Every plan uses the existing UTC monthly
anniversary with short-month clamping. Free activates immediately without
checkout or payment details. Show an active subscription and enforce its
limits. At the effective Free cap, reject further consumption of the
exhausted resource through existing admission controls. Verify no invoice
for Free excess, including usage observed late. Preserve the existing
distributed enforcement guarantees. Enforce plan defaults,
absolute operator overrides and workspace restrictions separately. Preserve
counters, explicit overrides and shorter-retention acknowledgement.

**REQ-008 · Change of plan.** First confirmed payment ends Free and starts a
full paid term with a new UTC anniversary, full fee and full grants.
For a first payment halfway through Free, verify the full fee on the
receipt, the full allowance, and renewal one calendar month after the
confirmed payment instant, clamped only for a short month.
For subsequent paid upgrades, higher fees take effect on confirmation. Prorate
the price increase and positive incremental grants by actual time remaining
under the existing quote rules. Preserve unused in-cycle allowance and
already accrued excess. Lower or equal fees take effect at renewal. An
explicit move to Free keeps the workspace subscribed under Free limits.
Verify a halfway paid upgrade from 10 to 30 GB adds 10 GB for future use, and
undoing a scheduled downgrade before renewal leaves the original terms.
Preserve [hosted subscription guarantees](../../../architecture/wyrd-design.md#hosted-subscriptions)
including the distinction between first payment and subsequent upgrades.

**REQ-009 · Cancellation.** An administrator can explicitly cancel any
tier. Keep access through period end, then end the subscription without
fallback, further renewal or new chargeable work. Preserve billing access,
export and resubscription for authorized administrators. Existing retention
and final settlement still apply. Exercise cancellation separately from a
downgrade, nonpayment and workspace deletion. Preserve the existing single
pending-change rule. Cancel during a pending upgrade and verify HTTP 409
with no cancellation scheduled. Confirm that upgrade within the quote
window and replay the confirmation. The new plan must be active with
exactly one incremental grant. Separately confirm a pending payment after
deletion and verify it cannot restart renewals or enroll Free.

## 4. Usage rating

**REQ-010 · Units and estimates.** Use 1 GB = 1,000,000,000 bytes across
pricing, quota input, display, SDKs, documentation and examples. Preserve
integer bytes, exact byte-time and explicit nonzero ByteRate denominators.
Use Decimal `included_gb_month` and `overage_per_gb_month` in StoragePricing.
Preserve [calendar pricing](../../../architecture/wyrd-design.md#tenant-resource-policy-and-pricing)
apart from the unit change. Price a full UTC calendar month using its
scheduled revision and actual duration. Report current storage separately.
Unpriced categories contribute zero, no pricing gives no estimate and
incomplete priced data withholds that category and total. Retain provisional
indicators and 12-place truncation for estimates only.

**REQ-011 · Subscription charges.** Extend the subscription meter,
CycleCharges and issued lines to invoice standalone storage alongside
accepted logical ingress. Reuse [Bifrost accounting](../../../architecture/bifrost-design.md#ingress-accounting).
Measure confirmed standalone lifetimes in integer byte-microseconds.
Exclude unfinished uploads, duplicate references and Bifrost files.
Normalize storage by the actual full subscription cycle duration, splitting
at accepted term boundaries. Use half-open periods. Usage exactly at
renewal belongs to the next cycle. No extrapolation from current capacity
or uniform splitting of hourly totals.

Apply each resource allowance once over its period. No rollover at renewal.
Limits govern admission independently. Aggregate excess by resource and
applicable rate before rounding each invoice line half up to currency minor
units. Preserve pre-tax amounts, provider tax and totals, the 24-hour
reconciliation window, withheld unverifiable charges, immutable issued
invoices, deduplicated credits or refunds and eligible notified shortfalls.

Verify 5 GB accepted against 3 GB included yields 2 GB excess across split
reports and delivery retries. Holding 2 GB for half a cycle yields 1 GB-month.
With 0.25 GB-month included, only 0.75 is billable. Use unequal lifetimes
on opposite sides of a mid-hour rate change to detect misallocation.
For a USD example, two excess amounts of $0.004 at the same rate within
one resource and cycle must invoice as $0.01 in total. A separate line
of exactly $0.005 must round half up to $0.01. Compare the actual
invoice lines and simulator receipts against independent expected values. Correct
a storage overcharge twice and observe only one correction.

## 5. Administration and presentation

**REQ-012 · Operator workflow.** With billing enabled, the platform Pricing
page displays active terms and publishes through the same API from its
structured editor and YAML or JSON import. Read back the resulting revision
through the other surface. Require a platform session with `tenants:read`
to view and `tenants:write` plus recent authentication to publish. Use the
existing HTTP request body limit for both formats (default 1,048,576 bytes).
Verify valid input at the configured bound succeeds. Oversized, invalid
or unauthorized writes leave the prior catalog live. A tenant credential
alone cannot administer it.
The existing Resources page edits one workspace's limits. Enter 1 GB,
observe exactly 1,000,000,000 bytes on the server and reload 1 GB. Verify
the change leaves catalog and subscription pricing unchanged.

**REQ-013 · Workspace workflow.** Update Usage and subscription details
in place. Distinguish rates, included quantities, measured use, effective
limits, calendar estimates and anniversary invoices. Show ingress and
storage excess separately, including corrections. Handle absent fees and
grants without inventing charges. Unknown measurements stay unknown.
Verify distinct Free, scheduled downgrade, scheduled cancellation and
ended states through the browser and tenant HTTP API. Preserve existing
Rust, Python, TypeScript, HTTP and MCP usage reads and permission refusals.
No new CLI, SDK or MCP catalog administration, signup flow or tier ranking.

## Integration and activation

**REQ-014 · Safe cutover.** Every merged revision must remain buildable
and deployable. Keep wire types, generated projections and consumers
compatible within each revision. Keep existing behavior available until
the replacement is verified. Cut over startup, simulator, dev:full and
configuration together. Publish fixture plans through the platform API.
Remove the startup catalog file, temporary catalog, server-to-server billing
transport, signed relay endpoint and related authority origin, checkout
origin, token and notice-secret settings. Inspect configuration, simulator
and mise consumers for remaining dependencies. Preserve browser and
platform HTTP routes. No legacy data conversion or compatibility reader.
No commercial activation on an ordinary install.

**REQ-015 · Evidence and read costs.** Use existing journeys against
WyrdTestServer, repository PostgreSQL, real Bifrost and the injected simulator
where applicable. Missing prerequisites fail. Exercise each shipped surface,
actual publication, measurement and reconciliation. No mocked success.
Follow [repository testing rules](../../../AGENTS.md#testing) and
[verification lanes](../../../TESTING.md#which-lane-do-i-run).
Verify generated contracts with `mise run codegen:check`.

Preserve the [existing read ceilings](../platform-console/spec.md#persistence-and-read-limits).
Counts below are per requested view or replica refresh, excluding shared authorization,
transaction framing and restricted system resolution, which remain
separately observable. Independent browser reads start in one wave.

| Read | HTTP | Product SQL | Bifrost | Product data waves |
|---|---:|---:|---:|---:|
| Calendar usage report | 1 | 4 | ≤2 | 1 metadata then 1 parallel analytical |
| Hosted subscription status | ≤1 | ≤1 | 0 | ≤1 |
| Platform Resources | 1 | ≤3 | 0 | ≤1 |
| Platform Pricing / active or empty catalog | 1 | 0 | 0 | 1 HTTP wave |
| Catalog load or refresh attempt per enabled replica | 0 | 1 indexed lookup | 0 | 1 SQL wave |

Stock OSS omits hosted status. No provider call for status. Local chart
and export actions add zero reads. Each changed read requires StatementCapture
at two sizes and EXPLAIN on large seeded inputs for indexed access without
a full scan or sort. Bound and page lists. No per-row requests or statements. Preserve
fixed hot-path budgets with positive probe controls. Exercise the catalog read with
one and fifty plans. Capture the entire request to detect hidden per-plan
reads. Repeat before first publication to detect repeated empty lookups.
Capture startup, publication and reconnect separately with one and fifty
stored revisions. Verify the latest revision is loaded in one lookup
regardless of history size. Count the refresh separately from the publication
write and listener setup. Hosted status retains its own metadata read and
adds zero catalog statements.

## Scope of approval

This revision covers the five pricing goals only. It replaces the former
platform-console assumptions about automatic Free fallback and included
hosted storage. The architecture owners linked in REQ-010 and REQ-011
specify decimal GB. Approval of the specification does not approve a
delivery plan or authorize implementation.
