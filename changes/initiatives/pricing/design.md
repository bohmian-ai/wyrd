# Wyrd OSS pricing design

Status: finalized

An operator can express a cap-only plan and a priced plan using the same
versioned contract. A change to supported rates, included quantities or
resource limits is a new catalog revision. Usage and Resources display the
result in decimal GB. No tier names or prices are built into Wyrd.

The [roadmap](roadmap.md) maps these shared decisions to the
[change packet](../../active/pricing/design/notes.md). Decision numbers
identify the owning goal and remain stable across planning.

## Approved pricing decisions

**1.1 Plan inventory**

Refactor the existing SubscriptionCatalog and SubscriptionPlan in wyrd-spec.
Keep one ordered list of one or more plans. Remove the requirement for a
dedicated free record plus at least one paid entry. A single zero-price plan,
multiple zero-price plans and plans without ingress pricing are valid.

**1.2 Validation and authority**

Validate terms without payment credentials. Keep checkout authorization
and credentials separate. Validation alone never enables a payment or call.

**1.3 Version identity**

The document schema version chooses the decoder. The catalog revision
identifies the complete set of terms. PlanRef identifies one plan within
that revision. A new revision can change the plan set without changing
the Rust schema. Existing reservations and accepted terms keep their
original snapshot. Charges, grants and limits share the plan revision.

### Subscription funding and replenishment

**1.6 Funding order**

Each charge declares how to cover usage beyond its included grant. Invoice
accrues excess for billing. PrepaidOnly consumes eligible purchased credits
after the grant, with no invoice fallback. A plan can invoice ingress while
requiring prepaid Gateway usage. Charge funding expresses eligibility.

**1.7 Balance lifetime and replenishment**

Monthly grants reset at renewal. Purchased funds belong to the workspace,
are denominated in currency and survive renewal, plan changes and cancellation.
A balance alone grants no access. Manual purchases and optional automatic
top-ups replenish the balance independently of the subscription anniversary.
A failed top-up adds no funds and leaves subscription terms unchanged.

**1.8 Enterprise boundary**

This change defines those semantics only. Defer purchases, replenishment
workers, the ledger and distributed balance enforcement to enterprise work.
Invoice corrections remain separate. Approximate Gateway budgets cannot
guarantee that two replicas never spend the same purchased funds.

**1.9 Unsupported funding**

A monthly Gateway grant conveys no purchased balance or access. Refuse
unsupported funding before dispatch or debit, with no invoice fallback.
Keep existing Gateway budget admission and settlement unchanged.
Prepaid execution and the treatment of overspend remain outside this change.

## Catalog ownership

**2.1 Publication and refresh**

Operators submit YAML or JSON through the platform administration API.
Wyrd validates the same subscription catalog contract in wyrd-spec and
publishes an immutable revision in PostgreSQL. PostgreSQL retains the
complete revision history. Each billing-enabled replica loads the catalog
at startup and refreshes it in the background on publication notifications
and listener reconnect. Each load takes one indexed PostgreSQL lookup in
one wave. Reuse Gateway catalog recovery. Keep the last valid state on
failure and retry in the background without another notification. Only a
successful lookup can establish an empty catalog. Offer and Pricing
reads use memory and never initiate a load. New offers use the active revision
without a restart or redeployment. Verification and Gateway hot paths gain
no database reads.

**2.2 Accepted terms**

Existing subscription tables keep reserved and accepted terms. Publishing
a revision does not reprice them. An unreserved quote from a superseded
revision must be refused. Tenant estimate schedules and Gateway model prices
remain separate from subscription offers.

**2.3 Persistence scope**

The platform operator owns one deployment-wide catalog in
`platform.subscription_catalogs`. This table follows the
[platform exception](../../../architecture/wyrd-security-posture.md#postgres-tenant-binding)
with forced RLS, operator-only access and no `data_tenant_id`. Tenant
subscriptions retain their own accepted terms. Nothing has shipped, so no legacy data
conversion or compatibility reader is needed. The specification must name
the schema change before implementation.

**2.4 Opt-in catalog and startup**

Wyrd OSS supplies the shared types, validation and runtime machinery.
Wyrd Enterprise opts into the subscription catalog. Ordinary OSS deployments
start and operate without a catalog or subscription. Usage reporting and
resource policies remain available independently of hosted billing.

The executable enables catalog and subscription management by supplying
a billing adapter at startup. Ordinary OSS startup supplies none. Existing
platform and workspace permissions still govern access. No edition flag
is needed.

Enterprise starts normally before the first catalog is published.
Existing subscriptions retain their accepted terms. New enrollment remains unavailable until publication.
Publishing a catalog alone never enables checkout.

**2.5 Cutover**

Retire the startup catalog file and its configuration. The existing billing
simulator publishes fixture plans through the same platform API as operators.
Keep YAML and JSON as explicit import formats.

**2.6 In-process billing authority (locked)**

Wyrd defines one provider-independent Rust trait, `BillingAuthority`.
The executable supplies `Option<Arc<dyn BillingAuthority>>` through
`StartInputs`. Allocate the adapter once at startup and reuse it for the
process lifetime. Each method returns `futures_util::future::BoxFuture`
with its concrete result type. Boxing allocates one future per billing
call. Pinning adds no separate allocation.

This keeps provider types out of shared server state and handlers. Confine
the added dynamic dispatch and boxing to billing operations. Verification,
Gateway and Bifrost hot paths incur no additional dispatch or allocation.

The existing subscription owner uses it to submit and look up checkout
operations, submit invoices, issue credits and open billing portal sessions.
Reuse typed requests and receipts. Wyrd retains reservations, validation
of confirmed terms, entitlements, idempotency and background reconciliation.

The Stripe implementation in `wyrd-enterprise` calls Stripe directly, owns
provider credentials, validates checkout and portal URLs and verifies Stripe
webhooks before invoking shared reconciliation. Stripe sandbox checks belong
in that repository. No private dependency enters OSS.

Adapt the existing simulator to the same trait for tests and local
development. Preserve browser checkout, portal and failure journeys.
Once verified, retire the server-to-server HTTP transport and its authority
origin, checkout origin, bearer token and notice signing secret settings.
The platform catalog API and browser routes remain HTTP.

## Rust contract

Only the
serialization annotations relevant to the document and item tags are shown.
Reuse Decimal, CurrencyCode, ByteRate, NonZeroU64 and TenantResourcePolicyV1.
Keep the existing plan identifier and revision validation rules.

```rust
#[derive(Serialize, Deserialize)]
#[serde(tag = "schema_version", content = "spec", deny_unknown_fields)]
pub enum SubscriptionCatalogDocument {
    #[serde(rename = "1")]
    V1(SubscriptionCatalogV1),
}

pub struct PlanId(String);
pub struct CatalogRevision(String);

pub struct SubscriptionCatalogV1 {
    pub revision: CatalogRevision,
    pub plans: Vec<SubscriptionPlan>,
}

pub struct SubscriptionPlan {
    pub id: PlanId,
    pub label: String,
    pub currency: CurrencyCode,
    pub charges: Vec<Charge>,
    pub grants: Vec<Grant>,
    pub resources: TenantResourcePolicyV1,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Charge {
    MonthlyBase { amount: Decimal },
    Ingress { rate: ByteRate, funding: Funding },
    Storage { per_gb_month: Decimal, funding: Funding },
    Gateway { funding: Funding },
}

pub enum Funding {
    Invoice,
    PrepaidOnly,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Grant {
    Ingress { bytes: NonZeroU64 },
    Storage { gb_months: Decimal },
    Gateway { amount: Decimal },
}

pub struct PlanRef {
    pub catalog_revision: CatalogRevision,
    pub plan_id: PlanId,
}
```

## How terms work

- **3.1 Monthly subscriptions.** Every subscription, including Free, uses the
  existing monthly anniversary cycle. A plan can have a zero base fee.
  Reuse existing transitions without adding plan ranks. Self-hosted deployments
  can use resource policies without a subscription.
- **1.4 Plan components.** A charge specifies what is priced. A grant is the included quantity for
  its matching charge. A resource limit controls admission independently.
  A cap-only plan has empty charges and grants and a concrete resource policy.
- **1.5 Validation.** Reject duplicate plan IDs, duplicate charge or grant kinds, unknown tags,
  invalid references and grants without a matching charge. Grants are
  positive. Omit a grant when nothing is included. MonthlyBase has no grant.
- **4.3 Allowances.** Match ingress to accepted logical bytes, standalone storage to GB-months
  and Gateway to cost in the plan currency. Apply each allowance once over
  its applicable period. Splitting usage across reports or retrying a request
  must not replenish it. Retain existing exact arithmetic and rounding.

## Free tiers and cancellation

Decisions 3.2 through 3.4 are locked.

**3.2 Free tiers**

Wyrd Enterprise can offer Free alongside any number of other
catalog tiers. All use the same subscription and resource policy machinery.
Free activates immediately without checkout or customer payment details.
Free is an active plan. Its configured resource caps reject further
consumption at exhaustion. No Free overage is invoiced. Reject plans
with an absent or zero base fee and positive invoice-backed usage rates.
A zero base fee never signals cancellation. Moving from Pro to Free is a downgrade at renewal.

**3.3 Cancellation**

An explicit cancellation ends the subscription without selecting another
plan. Monthly subscriptions keep their terms through the end of the period.
Once cancellation takes effect, plan entitlements end and the workspace
cannot start chargeable workloads. Administrators retain access to billing,
data export and resubscription. Existing retention rules govern historical
data. Purchased credits remain with the workspace. Workspace deletion is
a separate operation.

**3.4 Monthly plan changes**

Free to paid starts a full paid cycle at first confirmed payment with
the full base fee, a new anniversary and full grants. For subsequent
paid upgrades, a higher base fee takes effect upon payment confirmation.
Prorate the increase and incremental grants for the remaining term. A lower or equal fee takes effect at renewal.
Treat an absent base fee as zero for this comparison. Price determines timing,
never whether the subscription is active. Explicit cancellation takes effect
at period end. A confirmed credit purchase takes effect immediately and
leaves the anniversary unchanged.

## Usage rating

### Decimal GB

**4.1 Decimal units**

The maintainer approved replacing the GiB-month contract in
[Wyrd resource pricing](../../../architecture/wyrd-design.md#tenant-resource-policy-and-pricing) and
[Bifrost usage estimates](../../../architecture/bifrost-design.md#ingress-accounting).
Both owners now specify decimal GB.

1 GB = 1,000,000,000 bytes. Preserve integer bytes and exact byte-time.
A ByteRate carries a decimal amount and a nonzero byte denominator. A rate
per GB uses 1,000,000,000 as that denominator. Round only for display or at
the existing invoice rounding boundary.

**4.2 Measurement periods**

Ingress measures accepted bytes during the period. Current storage measures
bytes held at observation time. Standalone storage estimates integrate usage
over the actual calendar month. Holding 2 GB for half the month contributes
1 GB-month. Keep UsagePricingDocument for tenant estimates. Its StoragePricing
fields are `included_gb_month` and `overage_per_gb_month`, both Decimal.
Keep pricing units consistent across contracts, UI, SDKs, examples and tests.

**4.4 Subscription storage overage (locked)**

Invoice standalone storage overage alongside ingress. Reuse the existing
byte-time measurement and overage arithmetic over the actual subscription
period, using the accepted terms for each segment. Keep calendar estimates
on their existing calendar boundaries. Resource limits remain independent
of included allowances.

Extend the existing subscription meter, cycle charges and invoice lines.
Reuse reconciliation, corrections, rounding and payment processing for both
resources. Preserve the [hosted subscription rules](../../../architecture/wyrd-design.md#hosted-subscriptions)
and [standalone storage accounting](../../../architecture/bifrost-design.md#ingress-accounting).

## Administration and presentation

**5.1 Catalog administration**

With catalog management enabled, platform operators can view and publish the subscription catalog through
a dedicated Pricing page in the platform console or the platform HTTP API.
The page supports a structured plan editor and YAML or JSON import. Both
submit through the same API and use the same server validation and
[publication rules](#catalog-ownership). Catalog administration excludes
CLI commands, SDK methods and MCP operations.

Reuse platform `tenants:read` for viewing and `tenants:write` with recent
authentication for publishing. Apply the existing HTTP body limit, which
defaults to 1,048,576 bytes. A warm Pricing page reads the catalog in one
HTTP request and one wave with zero catalog SQL or Bifrost statements.

**5.2 Existing surfaces**

Update Usage, subscription settings and platform Resources in place. Show
applicable fees and grants separately from measured usage and enforced
limits. Distinguish calendar estimates from subscription invoices and
itemize ingress and storage overages. Keep cancellation distinct from a
change to Free. Preserve billing visibility rules, decimal GB input and
display, and existing SDK and MCP usage reads.
