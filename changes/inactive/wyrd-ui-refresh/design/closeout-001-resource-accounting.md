# Resource accounting and generic pricing design

Status: complete resource-accounting approach approved 2026-11-30, including
versioned resource contracts, non-overlapping billing categories, generic
storage-time measurement/rating, independently configured caps/errors and
owner-aware retention. Exact record schemas and SQL are maintained in the linked owning supplements;
native implementation/recovery verification remains required. Retention is settled. No
production code, migrations or task packets have been implemented here.

Explicit maintainer boundary: build open-source plumbing only. Do not hardcode
the example plan names, fees, included quantities or overage prices. OSS accepts
operator/tenant-configured terms through generic versioned contracts; zero
commercial terms must not imply a paid plan or mandatory billing. Enterprise
supplies its offers, agreements and concrete values. Generic GiB-month/rate
units are contracts, not permission to install an example commercial tariff.

## User journey and billable categories

Authoritative maintainer ruling (2026-11-30): bifrost.storage.objects is the
source of truth for the lifecycle of every Wyrd-managed object in object
storage, including Bifrost Parquet and other persisted object types, except the approved
inventory-backing-file exclusion below. Its
current omission of Bifrost-managed objects is implementation drift to close,
not an approved split into two independent object inventories. Iceberg remains
authoritative for table/snapshot membership and references, not a substitute
for the unified object lifecycle inventory.

Explicit maintainer clarification: this does NOT replace PostgreSQL file_list
or Iceberg metadata, nor move their publication/promotion/coordination or
table/snapshot-reference responsibilities into storage.objects. Those owners
continue to serve their current operational purposes. The read boundary is:

| Question | Source |
|---|---|
| What objects have been saved, added or physically deleted? | bifrost.storage.objects |
| What is current/rolling retained-object storage usage? | bifrost.storage.objects |
| What is Scribe publication/promotion custody and coordination state? | Existing PostgreSQL file_list and coordination owners |
| What files belong to table snapshots and remain referenced? | Existing Iceberg metadata/manifests |

Inventory facts describe confirmed storage effects. Reading them for accounting
does not make them authorization for physical deletion or a replacement for
operational reference/custody checks.

Approved source-level recording boundary (maintainer, 2026-11-30): capture
inventory facts in shared storage operations, not separately in Cards,
Gateway, Forge, retention jobs or every producer. Successful PUT records
identity, size, trusted ownership/classification and completion time; verified
multipart completion records one completed object, not each uploaded part;
confirmed DELETE records deletion. Copy/replacement operations record their
corresponding lifecycle effects. Presigned uploads bypass the server data
transfer and therefore use shared verified completion. This applies equally
to Bifrost-managed and standalone objects.

Callers provide trusted operation context, not independently emitted facts.
Consolidate/remove their existing inventory emissions when routing through the
shared mechanism so one physical effect is not recorded twice. Resource-policy
admission remains at capability admission and is not automatically enforced
inside every storage operation. Shared recording uses batched outbox staging;
no new per-storage-operation Scribe acknowledgment wait is approved. Existing
required waits must be reconciled by their owning contracts, not silently
removed by this boundary decision. The storage-recording owner below defines
composition, retry/uncertain outcomes and existing capacity handling; private
interface factoring belongs to implementation, not another approval round.

[The storage-recording contract](closeout-001-storage-recording.md)
maps existing storage owners to the approved shared adapter/recording handle.
The adapter/composition and narrow inventory-self-file exception were approved
2026-11-30. Reuse the existing fact fields and approved timestamp/origin changes.
Outbox saturation handling was
approved using existing nonblocking reservation/capacity errors and retries,
without a new queue, journal or coordinator.

Successful creation and confirmed physical deletion must be recorded by the
owning writer/deleter through shared inventory machinery, including retention,
compaction/rewrite outputs and subsequent cleanup. Track each physical object
once by its trusted identity and preserve lifecycle history; retries do not
create new billable objects or resurrect deleted ones. Storage accounting
uses this inventory. Objects retained by older snapshots or awaiting cleanup
remain physically stored until confirmed deleted, rather than disappearing
from total storage when a current Iceberg snapshot drops them.

Resource classification remains essential: Bifrost-owned files have storage
included in Bifrost ingress pricing; standalone-object storage alone feeds
the object-storage tariff. Being in storage.objects does not make a Bifrost
file a billable standalone artifact. Approved origin additions are BifrostData (Parquet data/delete files) and
BifrostMetadata (Iceberg metadata/manifests), using the existing origin column.
Record fields and meter corrections follow storage recording and the Usage SQL owner.

Approved narrow exception (2026-11-30): exclude storage.objects' own physical
backing Parquet/metadata files from automatic self-recording and tenant billing.
Otherwise persisting each inventory event creates another file/event indefinitely.
These files are internal accounting overhead; existing Iceberg/cleanup owners
still manage them. All other Bifrost, Card, Artifact and File objects remain
recorded. Inventory-derived totals exclude only this backing infrastructure.
This supersedes the earlier requirement to inventory the inventory's own files.
No new request-path acknowledgment/coordination wait is approved.

| Resource | Billable measure | Included persistence | Retention/deletion |
|---|---|---|---|
| Bifrost data | Logical accepted ingress in a calendar period | Its retained Parquet; no second storage fee | Existing eligible-table expiration |
| Standalone Card/Artifact/File objects | Retained object bytes over time | Uploading those objects; no Bifrost-ingress fee | Explicit authorized admin deletion through the owning entity; no automatic age expiry |

This agreement supersedes earlier proposals to bill Artifact uploads as ingress,
to price all physical storage again, or to use storage-only pricing for Wyrd.
The authoritative resource classification is semantic ownership, not the
object-store API: Bifrost Parquet does not become a billable standalone object
merely because it resides in the same bucket. Inventory/control bookkeeping
must not create an additional charge for object uploads. Bifrost rewrites and
compaction are not new ingress.

Total retained storage continues to include both categories and remains useful
operational information. It is not the standalone-object billing meter.
Gateway provider spending retains its independent existing model.

Approved concrete origin mapping (2026-11-30): RumSource source-map files
and GatewayCapture binary content use standalone storage accounting. Their
separate Bifrost event rows use Bifrost-ingress accounting. Uploading those
files does not consume Bifrost-ingress allowance or duplicate their stored
content bytes in that meter. Gateway provider spending remains independent.

## Approved versioned resource shape

TenantPolicyDocument is the approved schema-version envelope. Its V1 document
uses TenantResourcePolicyV1; immutable effective policy/rate revisions remain
separate from schema version. Incompatible definitions need a new document
version. Price/allowance changes create immutable effective revisions, not a
retroactive reinterpretation of old facts.

```rust
pub struct TenantResourcePolicyV1 {
    pub bifrost_ingress: Option<IngressBudget>,
    pub object_storage: Option<StorageCapacityBudget>,
    pub default_retention: Option<ExpirationHorizon>,
    pub retention: Vec<TableRetentionRule>,
    pub member_limit: Option<NonZeroU32>,
}

pub struct IngressBudget {
    pub period: AccountingPeriod,
    pub bytes: NonZeroU64,
    pub on_exhaustion: BudgetExhaustionAction,
}

pub struct StorageCapacityBudget {
    pub bytes: NonZeroU64,
    pub on_exhaustion: BudgetExhaustionAction,
}
```

Exact TenantResourcePolicyV1 shape approved 2026-11-30: the fields above
include the existing optional member-limit requirement. Reuse ExpirationHorizon;
None means retain rather than a new RetentionDefault enum. Budget None means
not configured. Retention applies only to eligible Bifrost tables and never
automatically deletes Cards or standalone Files. Prices/included commercial
allowances remain separate from enforcement limits. Storage capacity is not
period-based. The approved nested budget/rule wire shapes follow below.
The same typed rules are usable by tenant and operator administration; all
applicable rules are evaluated and tenant choices cannot relax operator rules.
Operator retention is a ceiling (maintainer, 2026-11-30): each table's effective
horizon is the shorter of the tenant and operator horizons; a tenant None (retain)
does not override an operator horizon, and existing table minimums still bind.
Omitted budget actions default to AllowAndReport; Reject is explicit.

Exact IngressBudget shape approved 2026-11-30: period: AccountingPeriod,
bytes: NonZeroU64, on_exhaustion: BudgetExhaustionAction. Periods are UTC
calendar day/month; the action defaults to AllowAndReport and Reject is explicit.
The optional parent field disables the budget when absent. Count accepted
logical Bifrost data, excluding standalone file uploads, physical persistence
and compaction. Policy edits do not reset period usage. Keep prices/plan names
out of this quantity-budget contract. Admission uses background-refreshed usage.

Exact StorageCapacityBudget shape approved 2026-11-30: bytes: NonZeroU64,
on_exhaustion: BudgetExhaustionAction. It limits current retained standalone
object bytes, with no accounting period. Parent absence disables it; omitted
action defaults to AllowAndReport and Reject is explicit. Confirmed deletion
frees capacity after background measurement refresh. Bifrost-owned Parquet and
metadata do not consume this object-only budget. Monthly GiB-month pricing is
separate; reuse the ingress exhaustion-action contract.

Exact TableRetentionRule shape approved 2026-11-30:

```rust
pub struct TableRetentionRule {
    pub table: String,
    pub horizon: Option<ExpirationHorizon>,
}
```

The table is an exact fully qualified Bifrost name, validated by the existing
table-name owner. Some(horizon) selects that duration; a matching rule with
None explicitly retains; an absent rule inherits the tenant default. Preserve
this distinction when integrating existing expiration resolution: a present
None must not silently become default inheritance. No wildcards or new rule
matching engine. Reject duplicate table entries. Existing table ownership,
protected-table declarations and minimum-retention restrictions remain binding.
Use this same authoritative rule through the existing retention API/owner,
not a second independently mutable expiration configuration.

Exact UsagePricing shape approved 2026-11-30:

```rust
pub struct UsagePricing {
    pub currency: CurrencyCode,
    pub base_fee: Decimal,
    pub bifrost_ingress: Option<IngressPricing>,
    pub object_storage: Option<StoragePricing>,
}
```

This is monthly resource pricing, separate from enforcement budgets. Base fee
is a configured monthly recurring amount (zero valid); absent resource pricing
means that category has no configured charge. Core supplies estimates to Usage;
operators/enterprise supply values. Promote the existing validated nonnegative
GatewayDecimal implementation into shared Decimal ownership and reuse
CurrencyCode; no second decimal implementation or compatibility alias. The
approved IngressPricing and StoragePricing shapes follow below.
Enterprise owns invoice finalization. No hardcoded commercial terms.

Resource-price activation approved 2026-11-30: one resource-pricing revision per
tenant per UTC calendar month. Changes take effect next month; historical
estimates retain their original revision. Months without configured pricing show
usage without a monetary estimate. Do not reprice earlier usage or split the
month for proration. Gateway per-call model pricing remains separate.
Billing-boundary changes are an established option, not a universal requirement:
[Stripe scheduling guidance](https://support.stripe.com/questions/create-update-and-schedule-subscriptions).


Exact IngressPricing shape approved 2026-11-30:

```rust
pub struct IngressPricing {
    pub included_bytes: u64,
    pub overage: ByteRate,
}
```

Monthly overage bytes are max(corrected accepted Bifrost bytes - included_bytes,
0). Included bytes may be zero. ByteRate supplies an exact amount per explicit
byte quantity; the UI may format bytes as GiB without changing measurement.
No rejection action belongs here: independent IngressBudget controls rejection.
Only the corrected Bifrost-ingress meter feeds this resource estimate.

Exact ByteRate shape approved 2026-11-30:

```rust
pub struct ByteRate {
    pub amount: Decimal,
    pub per_bytes: NonZeroU64,
}
```

Estimated ingress overage cost is overage_bytes * amount / per_bytes.
Use exact arithmetic; per_bytes explicitly identifies the byte denominator
(1_073_741_824 for a rate per GiB). Amount uses the parent UsagePricing currency;
zero amount is valid. No duplicate currency, floating-point rate or hardcoded
commercial default. This contract does not itself round a final invoice.

Exact StoragePricing shape approved 2026-11-30:

```rust
pub struct StoragePricing {
    pub included_gib_month: Decimal,
    pub overage_per_gib_month: Decimal,
}
```

Both fields use the shared nonnegative Decimal and permit zero. Currency is
inherited from UsagePricing. Monthly overage is max(measured GiB-month minus
included GiB-month, 0); estimated cost multiplies that by overage_per_gib_month.
The unit is fixed to GiB-month; no extra rate-unit enum or rate wrapper.
Current capacity budgets remain separate from time-weighted storage pricing.

Generic pricing/rating composes separately: base recurring amount; included
Bifrost ingress and exact per-byte overage rate; included standalone-object
storage-time amount and exact storage-time overage rate. The included amounts
are not automatic rejection caps. Optional quantity/spending rejection rules
are independent of pricing. Do not reintroduce mutually exclusive
MeterOnly/Budget/Priced capability states.

StorageCapacityBudget is explicitly scoped to current standalone-object bytes.
Total physical storage is a separate operational measurement; this contract does
not introduce an additional all-storage budget field or billing category.

Current-capacity SQL approved 2026-11-30: use the per-object latest-state
aggregate in [Usage overview](closeout-001-sql/usage/overview.md#retained-storage--superseding-approval-2026-11-30).
It returns stored bytes by origin at a cutoff using one CTE and one final sum.
Native execution/EXPLAIN remain pending. This replaces the older catalog-plus-
object inventory calculation, not Iceberg's operational metadata responsibilities.

## Approved storage-time measurement approach

Use GiB-month as the billable storage unit. A month means the actual UTC
calendar billing month, not an assumed 30-day duration. Define monthly object
usage as byte-seconds occupied divided by seconds in that month and 2^30.
Included allowance and overage use that same unit. Subtract the included
GiB-month allowance from measured usage once; never bill a negative amount.
Persist exact quantities; apply the separately defined currency rounding rule
only at the appropriate final rating boundary.

Current capacity snapshots suffice for admission but not monthly storage-time
billing. Reuse authoritative object completion/deletion inventory facts and
stable object identities to derive occupancy intervals. Replays must not start
another interval or double-count content. Logical policy expiry alone does not
make an object absent: deletion/inventory state determines its counted end
under the defined retained-object measurement.

Existing source review (2026-11-30): bifrost.storage.objects already contains
storage_path, size_bytes, origin, completed/deleted state, recorded_at, intake
identity and subject Card identity. ObjectInventory::stored_bytes already
queries that source for current capacity, including one object per path and
Card-wide deletion dominance. Completion intake rows have a durable accepted
instant; envelope/reconciliation/deletion rows use their recording instant.

Use the approved background aggregate over the existing inventory, without
hourly storage-accounting records or another delivery pipeline: current capacity
for admission, and recorded
object lifetime overlap with the selected period for storage-time estimates.
For one object, byte-seconds are its size multiplied by the nonnegative overlap
of completion-to-deletion (or period end when still present) with the requested
period. Resolve replayed physical-object effects once at the shared recording
owner. Card-wide domain tombstones do not substitute for confirmed physical
deletions. Historical billing
must include objects deleted during the period; the current-survivor sum alone
cannot provide that total. Retain required inventory facts through accounting
history requirements independently of payload deletion.

The source exists, but the exact storage-time query has not been executed or
proven. Verify start/end recording semantics for all object origins, full
deletion coverage, delayed/reconstructed facts, query bounds and native EXPLAIN
before calling it sufficient for final rating. Correct a demonstrated missing
fact at the shared storage-recording owner, not each producer; no second ledger.
Add a rollup only if measured query evidence later earns it. The snapshot cache
stores derived results, not another authoritative history. Missing records
remain incomplete rather than zero; approximate enforcement does not authorize
inaccurate final invoices.

Approved timestamp contract (2026-11-30): storage.objects uses existing
recorded_at for confirmed creation/deletion time, preserved on event replay.
The automatically injected wyrd_ingested_at identifies Bifrost acceptance.
No occurred_at column is added. Storage-time queries use recorded_at; the
current producer differences described above must be reconciled at the shared
recording owner. Historical uncertainty must not be silently treated as exact.

Monthly storage-time SQL approved 2026-11-30: use the event/interval aggregate
in [Usage overview](closeout-001-sql/usage/overview.md#monthly-storage-time--approved-2026-11-30).
It collapses identical facts, uses lead per physical object path, clips occupied
intervals to the requested month/cutoff and returns exact byte-microseconds by
origin. Convert in Rust using the full UTC calendar month's duration. Native
execution/EXPLAIN and complete record/ordering coverage remain verification work.

## Retention

Maintainer requirement (2026-11-30): confirmed deletion must append a delete
record to Bifrost, whether initiated by Card deletion, standalone artifact
deletion or retention of Bifrost/object data. Record after confirmed physical
deletion, not merely after scheduling expiry. Preserve existing retry/cleanup
ownership; this does not authorize synchronous accounting waits in hot paths.

Current implementation evidence: standalone objects are recorded in bifrost.storage.objects.
Bifrost Parquet is not recorded there: Iceberg metadata/manifests own current
live-file membership and stored sizes, while vala.file_list tracks Scribe
publication/promotion custody and does not include all compaction outputs.
Forge physical cleanup uses durable maintenance/task settlement and telemetry;
it does not write ObjectInventory delete facts. Thus a universal Bifrost object
deletion-record requirement has a real integration gap; this is not evidence
that physical retention cleanup itself is absent. The subsequent maintainer
ruling above settles ownership: extend the unified object inventory to cover
Bifrost-managed objects and physical deletion facts. Do not introduce a
competing lifecycle inventory or bill Parquet as standalone-object storage.

Every tenant has an explicit default retention policy, with supported overrides
and mandatory owner minimums. OSS defaults to Retain unless configured; SaaS
assigns explicit terms through the same contract.

Approved retention scope (2026-11-30): the tenant default retention applies to
Bifrost records. It does not expire registered Cards or their attached files.
Cards are never deleted automatically, including by age or storage-budget
exhaustion. Deletion requires an explicit HTTP/CLI request or UI action from an
admin with the applicable deletion permission enabled. The UI uses the same
server-owned deletion capability; it does not implement a separate workflow.
Approved UI placement: Card deletion is available only from the owning Card
page, not a storage browser, usage page or bulk object action. HTTP and CLI
likewise invoke the owning Card deletion operation, never direct deletion of
its backing objects. That operation owns registry deletion and storage cleanup
together as one lifecycle, using existing retry/reconciliation for incomplete
physical cleanup. This does not promise an atomic transaction across PostgreSQL
and object storage. Inventory deletion facts follow confirmed physical deletes.

This supersedes the earlier proposal for configurable Card expiration rules
and an automatic reference-protected Card expiration scheduler. Do not build
those rules, eligibility scans or cascading deletion. Preserve existing explicit
Card deletion invariants, authorization and cleanup/reconciliation behavior.
Attached files are cleaned up through that explicit owning Card deletion flow,
not independently expired by the tenant default retention policy.

Bifrost uses the existing Forge partition/snapshot/object cleanup sequence.
Approved standalone File scope (2026-11-30): standalone uploaded Files are
also retained until an authorized admin explicitly deletes them through the
owning File operation. No automatic age-based File expiration is introduced.
The operation owns metadata deletion, physical storage cleanup/retries and
confirmed inventory facts together. Tenant default retention automatically
expires only Bifrost records, subject to existing owner protections; it never
independently expires Card-owned or standalone File objects.

Card and standalone File retention eligibility is settled by these explicit
deletion rules. Do not add an object-expiration scheduler. Existing abandoned
upload cleanup and incomplete-deletion reconciliation remain operational
cleanup, not expiration of successfully retained Cards or Files.

Approved deployment constraint (2026-11-30): provider bucket age-expiration
must not delete completed Wyrd-managed objects outside their Wyrd deletion
owners/shared recorder. Bifrost retention uses Forge; Cards/Files require
explicit admin deletion. Existing incomplete-multipart provider cleanup remains
allowed. No new bucket-event or reconciliation subsystem is authorized.

Expiry/deletion reduces future retained-object storage-time and current
capacity. It does not refund previously accepted Bifrost ingress or storage
time already consumed. Protected accounting-history retention remains separate
from tenant evidence/object retention.

## Approved ingress meter correction

Approved 2026-11-30: nothing has shipped. Rewrite the current ingress meter
definition in place; do not introduce a new meter version, legacy branch,
historical conversion, backfill or compatibility handling for this correction.
Keep the existing meter_version contract for future evolution.

Billable Bifrost ingress measures logical accepted Bifrost data once. Exclude
standalone object uploads, internal accounting bookkeeping, Parquet persistence
and compaction. Existing ObjectContent usage must not enter the Bifrost-ingress
quantity used by Usage or budgets. Keep operational physical-storage accounting
separate. Implement the correction at the existing accounting owner, not as
page-specific subtraction or route-level accounting logic.

## Shared admission, status and errors

Use the approved TenantPolicies cache and background claim/refresh mechanism:
Bifrost new data checks its ingress rule; standalone object creation checks
object capacity. Total physical storage is reported separately and does not
introduce another billable meter. No second billing event follows Parquet persistence.

Return typed limit violations identifying resource, policy origin, usage,
limit, measurement time and applicable period. Ingress recovery is a new
period/raised threshold; object capacity recovery is deletion/raised threshold.
If multiple explicit rules block, return all relevant violations. Tracking
does not reject; admitted work/accounting/recovery continue to settle.

Usage UI must label monthly Bifrost ingress, current standalone-object capacity
and total retained storage distinctly. Paid estimates additionally show accrued
object GiB-month, not just today's bytes. Existing per-source reports must be
reconciled at their owner: ObjectContent cannot be summed into billable Bifrost
ingress just because the old usage report totals those quantities together.

Approved Usage report integration (2026-11-30): retain GET /v1/usage and run
three shared aggregates (monthly Bifrost ingress, current storage by origin,
monthly storage-time by origin), regardless of configured budgets. Budget workers
reuse applicable owner SQL; admission remains process-cache based. No additional
report cache, catalog-storage read or per-object IO. The Usage page SQL record
owns the reconciled request/statement budget.

Approved monetary precision (2026-11-30), reconciled with the later explicit
precision disposition: exact usage measurements and configured rates, existing
decimal implementation and Gateway API precision, separate UI formatting. See
Calculation precision below. Do not claim repeating fractions are exact finite
decimals or introduce a half-even policy change. Enterprise owns invoice
finalization; this adds no invoice or payment pipeline.

## Closeout boundary and proof

OSS/CLOSE-001 owns versioned generic measurement/policy/rate/status contracts,
resource classification, accepted-ingress projection correction, existing
inventory-based object storage-time accounting, Bifrost retention integration and explicit admin-only Card deletion,
budget evaluation and errors, and the already-approved bounded caches/workers.
Enterprise owns named offers, concrete commercial amounts, customer agreements
and invoices/payments, using those contracts. No commercial identifiers or
prices belong in core.

Verify mixed Bifrost/object tenants and artifact-only tenants, no overlapping
billable categories, replay/compaction neutrality, fractional storage-months,
expiry/deletion and protected references, late/missing measurements, revision
changes, tenant/operator rules, cached Disabled states and existing read/write
budget ceilings. Reuse existing owner journeys and fixtures; no new framework.

## Calculation precision — approved 2026-11-30

Preserve exact bytes and byte-time measurements and configured decimal rates.
Calculate aggregate costs with the existing decimal implementation; reuse the
Gateway API precision convention (12 fractional digits, existing truncation).
The UI formats currency separately. This supersedes any literal promise of
exact decimals with UI-only rounding. Do not round each event before aggregation
or use UI-formatted amounts for budget checks. No new numeric engine and no
change to half-even rounding are authorized.
