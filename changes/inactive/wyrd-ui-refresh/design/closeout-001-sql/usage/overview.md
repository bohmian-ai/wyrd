# Settings -> Usage

> **Superseded by `spec.md` revision 9 (`CLOSE-003-R1`, 2026-12-02):** The
> historical lifetime scans of `bifrost.storage.objects` (`STORED_BYTES_SQL`
> and `STORAGE_TIME_SQL`) and the `vala.usage_contributions` / `UsageProjector`
> pipeline below are superseded. `GET /v1/usage` now executes at most **two**
> range-bounded Bifrost queries (`bifrost.system.usage_hourly` and
> `bifrost.system.storage_hourly`) plus bounded Postgres metadata reads
> (`vala.usage_accounting`, `vala.cluster_nodes` watermark,
> `wyrd.tenant_storage_summary`, SYSTEM principal + pricing revision). Budgets
> read `wyrd.tenant_ingress_budget_usage` and `wyrd.tenant_storage_summary`
> with zero Oracle queries and per-resource staleness TTLs.

Status: layout, ingress/storage queries, authority and complete report budget
approved. The closeout spec delta reconciles authority wording. Implementation
and native/integrated verification remain pending.
No production change or runtime proof. This page is accepted-ingress/storage
accounting, not Gateway token/cost monitoring.

## Existing page and query roles

The administrator selects a UTC calendar month (current or either of two prior
months), sees accepted bytes by day/source, and checks storage retained now.

| Existing view | Current data source | Query purpose |
|---|---|---|
| Accepted-ingress total | GET `/v1/usage`, report totals | Total recorded accepted bytes |
| Daily stacked chart / alternative table | Same report buckets | Accepted bytes per UTC day/source |
| By-source table | Same report totals | Explain volume/percentage by recorded source |
| Retained storage | Same report storage field | Completed undeleted physical objects from storage.objects, including Bifrost files and excluding inventory backing files |
| Freshness/provisional state | Same report accounting/backlog fields | Distinguish pending/unavailable/unmeasured history from zero |
| CSV / legend toggles | Loaded report | No extra query |

Approved 2026-11-29: retain this layout and one report API. Month change reloads it;
Chart/Table, legend and CSV reuse loaded data. No new charts, billing plans,
charges or inferred compression estimates. Retained storage is a separate
current measure, not storage attributable to the selected month.

The dated layout approval alone did not settle SQL/authority; the later approvals
in this file do. Implementation and native proof are still required.

Convention: [Datadog Usage Details](https://docs.datadoghq.com/account_management/plan_and_usage/usage_details/)
provides monthly summaries, historical usage by product and CSV. Wyrd follows
that presentation pattern with its own documented accepted-byte meter/source
categories, not Datadog billing definitions.

## Ingress SQL — approved 2026-11-29

Retain `UsageReports::rows` daily form with current `meter_version=1`:

```sql
SELECT date_trunc('day', hour_start) AS bucket, source,
       sum(bytes_delta) AS bytes,
       sum(rows_delta) AS row_count,
       sum(object_count_delta) AS objects
FROM (
  SELECT DISTINCT delivery_id, hour_start, source,
         bytes_delta, rows_delta, object_count_delta
  FROM bifrost.system.usage_hourly
  WHERE meter_version = 1
    AND hour_start >= $1
    AND hour_start < $2
) AS delivered
GROUP BY 1, source;
```

$1 is the later of normalized month start and retained-from cutoff; $2 is
normalized month end. `hour_start` is the partition-time column. Server folds
at most 31 days x 8 source categories into totals, with no second total query
or per-source/day query. DISTINCT preserves this table's explicit once-per-
delivery accounting contract in architecture/bifrost-design.md; do not remove
it merely to shorten SQL or extend it to unrelated page sources.

## Retained storage — superseding approval 2026-11-30

Purpose/UI: the background tenant-policy calculation obtains current physical
storage by origin for storage budgets. The Usage report executes the same
aggregate independently of whether budgets are configured. The approved all-object inventory replaces the earlier sum of current
Iceberg files plus standalone inventory. Do not use the catalog pointer query
or Card-wide inventory window to calculate this value.

```sql
WITH objects AS (
    SELECT
        backend,
        storage_path,
        last_value(origin ORDER BY recorded_at, state) AS origin,
        last_value(state ORDER BY recorded_at, state) AS state,
        last_value(size_bytes ORDER BY recorded_at, state) AS size_bytes
    FROM bifrost.storage.objects
    WHERE recorded_at <= $1
    GROUP BY backend, storage_path
)
SELECT origin, sum(size_bytes) AS stored_bytes
FROM objects
WHERE state = 'completed'
GROUP BY origin;
```

$1 is the calculation cutoff. Missing categories mean zero. Tenant authority
is supplied by the existing tenant-bound read owner, not a tenant predicate.
The query targets the approved per-physical-object completed/deleted events;
current Card-wide tombstones are not sufficient input. Stable event timestamps
are preserved on replay. Deletion wins an equal-time completion/deletion tie
through state ordering. Resolve exact replacement identity/time ordering before
claiming coverage of every mutable/reused key.

One CTE selects each object's latest recorded state, then one aggregate sums
retained sizes by origin. All inventory history is required to include old
objects still retained. A selected-month lower bound would undercount storage.
BifrostData/BifrostMetadata contribute to total physical storage, not standalone
storage charges. Inventory's own backing infrastructure is excluded under the
approved narrow exception. No object listing or per-object HEAD/read.

Status: query approved; native execution, EXPLAIN and owner regression proof
remain implementation work. This supersedes the catalog/object split and its associated storage reads.
The complete report budget below reflects the approved live report aggregates;
do not preserve the obsolete catalog read.

## Monthly storage-time — approved 2026-11-30

Purpose/UI: supply accrued retained-object usage for the selected UTC calendar
month, including objects deleted within that month. The existing background
budget calculation can reuse this owner SQL where required. Only approved
standalone-object categories feed storage rating; Bifrost origins remain
operational storage measures with persistence included in ingress pricing.

```sql
WITH events AS (
    SELECT DISTINCT
        backend, storage_path, origin,
        recorded_at, state, size_bytes
    FROM bifrost.storage.objects
    WHERE recorded_at < $2
),
intervals AS (
    SELECT *,
        lead(recorded_at) OVER (
            PARTITION BY backend, storage_path
            ORDER BY recorded_at, state
        ) AS next_at
    FROM events
)
SELECT origin,
    sum(
        CAST(size_bytes AS DECIMAL(38, 0))
        * (
            CAST(least(coalesce(next_at, $2), $2) AS BIGINT)
            - CAST(greatest(recorded_at, $1) AS BIGINT)
        )
    ) AS byte_microseconds
FROM intervals
WHERE state = 'completed'
  AND coalesce(next_at, $2) > $1
GROUP BY origin;
```

$1/$2 are bound as microsecond UTC timestamps: month start and month end, or
calculation cutoff for the current month. The existing recorded_at field is
microsecond UTC. Rust converts byte-microseconds to GiB-month using exact
arithmetic and the full actual calendar month's duration, even for a partial
current month. Missing categories mean zero when the inventory is complete;
missing/uncertain accounting remains incomplete rather than fabricated zero.

Two CTEs are earned: identical event replays collapse, then lead establishes
each physical path's state interval, supporting replacement lifetimes. No
month-start source predicate: the state at month start may have been recorded
much earlier. Stable event times and deterministic same-time operation ordering
are prerequisites; distinct facts are not interchangeable with conflicting
mutations at an identical timestamp. Native casts, exact arithmetic, replay,
replacement/deletion, month boundaries and EXPLAIN remain to verify. Approval
settles the calculation shape, not a claim of native execution proof.

## Exact response extensions — approved 2026-11-30

Retain existing UsageReport ingress fields, accounting bounds and freshness.
Extend existing UsageStorage and add these response types:

```rust
pub struct UsageStorage {
    pub stored_bytes: u64,
    pub standalone_bytes: u64,
    pub measured_at: DateTime<Utc>,
    pub provisional: bool,
}

pub struct UsageStoragePeriod {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub measured_through: DateTime<Utc>,
    pub standalone_byte_microseconds: Decimal,
    pub provisional: bool,
}

pub struct UsageEstimate {
    pub pricing_revision: UsagePricingRevisionId,
    pub currency: CurrencyCode,
    pub base_amount: Decimal,
    pub ingress_amount: Option<Decimal>,
    pub storage_amount: Option<Decimal>,
    pub total_amount: Option<Decimal>,
    pub provisional: bool,
}
```

UsageReport gains storage_period: UsageStoragePeriod and
estimate: Option<UsageEstimate>. No configured pricing means estimate None.
Unknown component amounts remain None and cannot be summed into a claimed
complete total. An uncharged category contributes a known zero. The exact
storage-time numerator is byte-microseconds; GiB-month uses the full calendar
month, not merely elapsed time. Current storage measures come from the approved
inventory aggregate. Preserve one report endpoint; no new cache/ledger/framework.

## Usage report authority — approved 2026-11-29

User journey: a tenant member granted `usage:read` can inspect the tenant's
accounting summary without access to every raw telemetry/object table.
Retain the existing fixed-report boundary: check/audit the
caller's `usage:read`, then execute only the approved tenant-bound accounting
and object aggregates through the existing restricted internal read owner.
Return totals/freshness/stored bytes, not inventory paths, raw rows, payloads
or custody queues. The caller cannot supply SQL/table names to this operation.
The query language/custom Dashboard paths still run against viewer grants.

This follows `architecture/wyrd-security-posture.md`'s narrow `usage:read`
definition (tenant totals, freshness, storage). Existing `SystemReadAuthority`
constructs credentialless, read-only grants for the exact tenant table UIDs,
not a general query/write grant. No user credential/role is elevated or issued.
Verify denied users cause no downstream report reads and tenant A cannot read
B; a usage-only member can read the summary without receiving raw SQL access.

Standard comparison: Datadog has a distinct `usage_read` permission for usage
and attribution, separately from raw telemetry access. This supports the
report-level permission model; its documentation does not establish Wyrd's
internal execution mechanics. [Datadog role permissions](https://docs.datadoghq.com/account_management/rbac/permissions/).

Resolved conflict: older closeout Q5 says every query runs as the
viewer and flags Usage's internal read as needing replacement. The owning
security section specifically grants summary access via `usage:read` and the
existing implementation uses this internal fixed-report path. The maintainer
approved retaining this report boundary: clarify Q5 for this fixed summary;
do not add raw-table grants to everyone who can view usage. This is not
permission to run arbitrary chart SQL as SYSTEM.

## Complete report budget — superseding approval 2026-11-30

Approved report path: retain one GET /v1/usage operation. It executes three
shared aggregates independently of whether the tenant has budgets configured.
The budget worker reuses applicable SQL; request admission continues reading
its process cache. The report does not depend on a budget snapshot being present.
Do not introduce another cache, per-visual API or per-object query.

| Read | Purpose / actual UI role | Maximum |
|---|---|---|
| Hourly ingress -> daily/source aggregate | Monthly ingress chart/table and total | 1 Bifrost statement; at most 248 daily/source rows |
| Current inventory aggregate by origin | Current retained storage and category breakdown | 1 Bifrost statement; closed origin vocabulary |
| Monthly storage-time aggregate by origin | Accrued storage usage/estimate | 1 Bifrost statement; closed origin vocabulary |
| Accounting start | Avoid displaying unmeasured history as zero | 1 PostgreSQL SELECT |
| Tenant backlog + retained-from cutoff | Provisional/freshness display and historical bounds | 1 PostgreSQL SELECT |
| Tenant SYSTEM principal ID | Existing approved internal report authority | 1 PostgreSQL SELECT |

Page budget: one browser load and one /v1/usage HTTP request; at most three
Bifrost statements and three report-owned PostgreSQL data SELECTs. Chart/Table,
legend and CSV reuse the loaded report. A selected-month change makes one
replacement report request with the same fixed ceilings. No catalog metadata
pointer read, manifest traversal, per-object HEAD or object-store enumeration
is part of this report storage calculation.

These are report-owned reads, excluding authentication/transaction setup and
Oracle's existing authorization/cut/resource machinery, not permission to add
per-result reads. The two underlying Bifrost tables require at most two existing
registration lookups on a cold catalog, zero warm. Independent report metadata
reads start together; all three aggregates start once state/authority is ready:
two report data-read stages warm, at most one additional registration stage cold.
Statement counts are fixed; inventory scan work still grows with retained history.
Native verification must demonstrate real behavior and plans rather than claim
a month predicate prunes the all-history current-object state calculation.

Reuse existing report journeys, StatementCapture, inventory EXPLAIN and native
fixtures. Verify budgets at small/large result sizes, permission denial, tenant
isolation, replay/deletion/replacement, monthly boundaries, incomplete versus
zero accounting and exact integer/decimal transport. No new harness or benchmark.

### Metadata query sources to retain

```sql
SELECT accounting_start FROM vala.usage_accounting;
```

```sql
SELECT id
FROM wyrd.auth_service_accounts
WHERE principal_kind = 'system' AND status = 'active';
```

The latter runs on the existing forced-RLS tenant connection, once for the
report, not once per Bifrost statement. The accounting-start row is deployment
meter metadata. Neither exposes user payloads.

Backlog/retention uses existing `UsageCustody::tenant_state` unchanged: a
single statement combines the tenant's projection timestamp, pending count,
oldest contribution and effective expiry horizon. Its fixed source is
`crates/vala/vala-sql/src/queries/usage.rs::UsageCustody::tenant_state`; bindings
are tenant, usage table FQN, whether tenant policy applies, default amount/unit,
and minimum amount/unit. Policy/default/minimum resolution and the PostgreSQL
clock belong there. Do not replace them with UI arithmetic or duplicate
expiry logic. Existing `pg_usage_custody`/`pg_schema_usage` fixtures own those
invariants; callers verify only freshness/retention behavior and one-read cost.

## Still to review

- Retain native/integrated proof as implementation work rather than reopening
  the agreed page behavior. No further Usage product decision is identified.
- Closeout Q5 now records the approved report-specific authority clarification;
  it does not approve a general privilege change.
- Existing owner proof for retention/accounting start, partial days, delayed
  deliveries, zero/unavailable states, exact integer transport, tenant isolation
  and native partition pruning. No new harness or benchmark.

Sources: `settings/(admin)/usage/+page.server.ts`/`+page.svelte`,
`components/usage/service.rs::UsageReports::read/rows/tenant_state`,
`tables/audit/usage_hourly.rs`, `wyrd-spec/src/usage.rs`, and the Bifrost
architecture usage-accounting section. Current code is evidence, not approval.
