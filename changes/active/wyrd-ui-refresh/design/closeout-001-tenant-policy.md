# CLOSE-001: shared tenant usage, pricing and policies

Status: approved CLOSE-001 decisions reconciled 2026-11-30. No policy,
accounting, storage or PR approval is outstanding in this record.
No production changes, migration, task, commit or new runtime proof is claimed.

## Problem and outcome

Tenant settings, resource accounting, Gateway governance and Usage must consume
one server-owned set of versioned contracts. A tenant can configure optional
budgets, see measured usage and estimates, and explicitly opt into rejection.
The UI must not calculate charges, infer policy or reconstruct inventory.

CLOSE-001 owns these OSS foundations, the approved flat PR metadata writer and
selective Oracle/Bifrost branch fixes. CLOSE-002 owns Observe/Verify page wiring;
CLOSE-003 owns Cards/Home/settings wiring and integrated verification. Preserve
exactly three sequential tasks. Enterprise supplies commercial terms through
OSS contracts; it owns subscriptions, agreements, invoice finalization and
payments. No hardcoded plan names, prices or private dependency belongs in core.

## Current contract owners

| Contract | Canonical design source |
|---|---|
| Resource fields, budgets, retention and usage pricing | [Resource accounting](closeout-001-resource-accounting.md) |
| Tenant lifecycle, background work, cache and snapshot | [Policy flow](closeout-001-tenant-policy-flow.md) |
| Shared storage adapter and confirmed effects | [Storage recording](closeout-001-storage-recording.md) |
| Usage SQL, response extensions and read budget | [Usage page](closeout-001-sql/usage/overview.md) |
| PR schema and branch disposition | [Flat PR rows](closeout-001-schema.md), [disposition](closeout-001-disposition.md) |

These owners supersede the earlier mutually exclusive MeterOnly/Budget/Priced
sketch, storage-only/overlapping-charge proposals, RetentionDefault enum and
current-Iceberg-plus-standalone byte sum. Do not implement those old proposals
or maintain compatibility for unshipped behavior.

## Approved top-level and revision contracts

```rust
#[serde(tag = "schema_version", content = "spec")]
pub enum TenantPolicyDocument {
    #[serde(rename = "1")]
    V1(TenantPolicyV1),
}

pub struct TenantPolicyV1 {
    pub resources: TenantResourcePolicyV1,
    pub gateway: GatewayGovernancePolicy,
}

pub struct TenantPolicyRevision {
    pub tenant_id: DataTenantId,
    pub revision: TenantPolicyRevisionId,
    pub effective_from: DateTime<Utc>,
    pub document: TenantPolicyDocument,
}

#[serde(tag = "schema_version", content = "spec")]
pub enum UsagePricingDocument {
    #[serde(rename = "1")]
    V1(UsagePricing),
}

pub struct UsagePricingRevision {
    pub tenant_id: DataTenantId,
    pub revision: UsagePricingRevisionId,
    pub effective_from: DateTime<Utc>,
    pub document: UsagePricingDocument,
}
```

The document format, immutable policy/pricing revision, meter version and model
price/catalog revision are distinct identities. Revision IDs are UUID-backed
domain types. Server authorization derives tenant identity. PostgreSQL supplies
activation timestamps. Updates use expected-current-revision concurrency and
atomically switch the active pointer, without an all-replica barrier or a new
future-policy scheduler. Settings changes do not reset measured period usage.
Nothing has shipped: rewrite the current ingress definition in place, retaining
meter_version for future evolution without a version bump/backfill/legacy branch.

## Approved shared primitives and Gateway changes

Promote existing GatewayDecimal into shared Decimal ownership and existing
GatewayBudgetPeriod into AccountingPeriod, preserving the existing validated
nonnegative decimal grammar and CalendarDayUtc/CalendarMonthUtc spellings.
Reuse CurrencyCode. No second implementation or compatibility aliases.

BudgetExhaustionAction is AllowAndReport (omitted-field default) or explicit
Reject. Budgets are optional and tenant-admin configured. Trusted operator
rules cannot be relaxed by a tenant. Do not collapse different periods/actions
into one minimum byte count.

```rust
pub struct GatewayBudget {
    pub subject: GatewayPolicySubject,
    pub target: GatewayPolicyTarget,
    pub period: AccountingPeriod,
    pub amount: Decimal,
    pub currency: CurrencyCode,
    pub on_exhaustion: BudgetExhaustionAction,
}
```

Reuse existing GatewayPolicyTarget All/Deployment/Model and existing tenant,
principal and Role subject vocabulary. Preserve process-memory reservations,
settlement and background aggregate synchronization. Each provider attempt,
including chargeable failure/fallback, counts against its actual model and
deployment; tenant totals include those costs. Check each fallback candidate.
Keep requested identity separately for reporting.

Unknown cost stays unknown. AllowAndReport does not itself reject unpriced
calls; explicit Reject refuses an attempt whose maximum cost cannot be bounded.
The existing separately configured UnknownCostPolicy remains authoritative.
Enforcement is approximate across replicas, not a strict distributed cap.
No per-call database row, billing call or new distributed quota coordinator.

## Approved connected implementation flow

1. Capability owners obtain trusted operation context and call TenantPolicies
   at new-work admission. Middleware supplies context, not a second enforcer.
2. Request cache hits perform no PostgreSQL query. Disabled entries are cached.
   A miss/invalidation shares one PostgreSQL policy/snapshot read-through among
   concurrent callers. Missing measurement admits under the approximate rule;
   a failed configuration lookup returns a retryable service error.
3. Accepted Bifrost data is measured by the existing persistence/custody/
   UsageProjector flow. Correct its definition at that owner, excluding object
   uploads, accounting bookkeeping and persistence/compaction. Admission does
   not generate a second usage event.
4. Shared RecordedObjectStore under StorageHandle/BifrostStorage and common
   verified upload completion record confirmed physical effects through the
   existing batched outbox. Reuse nonblocking reservation/capacity errors and
   existing retries. No per-operation Scribe ACK wait or new queue/journal.
5. The approved background worker claims due tenant rows in short transactions,
   calculates usage outside locks, and publishes fenced fixed-slot snapshots.
   Replicas pull updates in batches. Requests never initiate calculation.
6. GET /v1/usage runs the three approved shared aggregates regardless of budgets:
   monthly ingress, current storage, monthly storage-time. Budget workers reuse
   applicable SQL; report reads do not depend on a budget snapshot existing.
7. Retention automatically expires eligible Bifrost records through Forge.
   Cards/attached files and standalone Files require explicit authorized admin
   deletion. Their owning operation coordinates metadata and physical cleanup;
   confirmed deletion records reduce measured storage after refresh.

UTC calendar day/month periods retain existing usage when settings change.
Current storage has no period reset. Deletion never refunds accepted ingress or
provider spend. Reads, authorized deletion, policy administration, required
accounting, maintenance and settlement of accepted work remain available.
Do not put blanket rejection into Scribe or raw storage recording.

All caches, claims, timing and batch ceilings are maintained in the flow owner.
No public commercial scheduler-slot fields, fixed memory partitions or revived
distributed Oracle admission leases. Existing local scheduling caps remain.

## Approved bounds and proof approach

Reuse shared WyrdBodyLimit and owning contract validation. The arbitrary
256-rule caps were withdrawn, not approved. No new rule-count framework or
fixed-slot snapshot-size guard. Verify non-HTTP/internal configuration paths
reach shared validation. The snapshot contains fixed measurements, not history.

Reuse existing owner journeys, StatementCapture and native Oracle/Forge tests.
Prove policy CAS/activation, cache-hit zero SQL, shared misses, startup/enable/
disable/deletion, period rollover, incomplete measurements, operator versus
tenant rules, exact resource classification, no duplicate usage, retention and
manual-deletion recovery. Observe real stored/returned facts, not SQL spelling.
Each changed read retains explicit HTTP/statement/wave budgets and focused
native EXPLAIN evidence. A fixed query count does not bound a history scan.
No benchmark, new test framework or automatic remediation/review loop.

## Approved activation, deletion and calculation contracts

Resource-price activation resolved by maintainer approval 2026-11-30: pin one
resource-pricing revision per tenant per UTC calendar month. Pricing changes take
effect next month; historical estimates retain their original revision. Months
without configured pricing expose usage without a monetary estimate. No mid-month
repricing or proration. This concerns resource pricing, not Gateway per-call rates.

Completed-File deletion contract approved 2026-11-30:
`DELETE /v1/storage/files/{upload_id}`, using existing UploadId and a dedicated
`storage:delete` grant explicitly assigned to authorized admins. Tenant derives
from authentication. Resolve the persisted upload owner and permit only
standalone Files; Card-owned uploads must use Card deletion. Coordinate metadata
cleanup and physical deletion through the existing storage owner, with safe
repeated deletion. Record storage.objects deletion only after confirmed physical
deletion; measured capacity falls when that inventory fact becomes visible.
No arbitrary client-supplied storage path or additional File identifier. Existing
verifier:run upload authority does not grant deletion. This defines the public
surface missing from the current router; it is not an already implemented API.
Resource-specific HTTP DELETE follows [AIP-135](https://google.aip.dev/135).

Decimal precision resolved by maintainer approval 2026-11-30: preserve exact
usage measurements and configured rates; calculate aggregate costs with the
existing decimal implementation and reuse Gateway's existing API precision
convention (12 fractional digits, existing truncation). UI currency formatting
is separate. No new numeric machinery or half-even policy change. This
supersedes the literal promise of exact decimals with UI-only rounding: repeating
fractions require finite API representation. Do not round each event before
aggregation or use UI-formatted amounts for budget checks.

Operator/tenant policy composition approved 2026-11-30: store operator rules
separately from tenant-editable rules, reusing the same policy types. Evaluate
both sources; any applicable explicitly configured Reject rule may deny
admission. Tenant edits cannot weaken or disable operator rules. Derive
has_budget from either source having a budget. Changes to either source use the
existing revision, background refresh and cache-invalidation mechanism. No new
fleet coordinator or per-request database accounting is authorized.

Evidence: server components/storage/routes.rs::storage_router;
components/storage/inventory.rs::ObjectFact/ObjectIntake; wyrd-storage
service.rs::put_file and tenant_path.rs; gateway/pricing.rs::GatewayCost and
COST_SCALE; the exact approved types and SQL in the linked owners. These are
source/mathematical findings, not claims of new runtime failures.

The existing public TenantPolicyRevision.document remains the tenant policy
contract. Persist operator rules separately under operator-only write authority;
do not replace that approved public contract with the subsequently proposed
operator/tenant wrapper. The cache's existing effective revision identifies the
complete evaluated state. An operator or tenant change atomically advances that
revision, updates has_budget from both sources, invalidates obsolete claims and
schedules refresh. Tenant writes preserve operator source records, and operator
writes preserve tenant source records. Internal table factoring is implementation-
owned; it must not introduce independent activation streams or per-request waits.

The maintainer confirmed that the PR work is already approved. Its existing
branch is an integration/adaptation source, not a reason for another schema
approval. Standards follow the existing approved A1–A5 and repository
requirements; existing A4 escalation remains without new review machinery.

## Handoff state

Policy, accounting, storage and PR decisions are approved. Do not present them
again as new decisions. Use these owning contracts and the current notes to
prepare CLOSE-001. Private persistence factoring and integrated verification
are execution work, not new product approvals.
No production implementation or task is created by this reconciliation.
Reversible internal factoring, helper names and native fixture reuse are
implementation-owned. The spec's closeout amendment records approved changes
without treating old conflicting clauses as an alternative implementation.
Native proof of new storage SQL and integrated behavior remains required during
execution; it is not a new product decision or a completed design experiment.
