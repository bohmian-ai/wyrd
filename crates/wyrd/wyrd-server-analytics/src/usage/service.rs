//! The authorized tenant usage read shared by HTTP and MCP.
//!
//! A read authorizes `usage:read`, stages the decision on the audit outbox,
//! then sums the caller tenant's recorded hourly deltas through Oracle under
//! the tenant SYSTEM principal granted only the usage table. The SQL binds its
//! range and is bounded by [`UsageQuery::normalized`]. Freshness reads the
//! caller tenant's own custody rows on an RLS-bound connection, so a caller
//! never sees another tenant's totals or queues. Storage is measured apart,
//! from the object inventory: stored bytes now and standalone storage-time
//! over the range. The accounting start, the tenant's state, and its SYSTEM
//! principal with the pricing revision pinned to the range's month are read
//! concurrently; one read authority granting the usage table and the
//! inventory is then resolved, and the sums and both inventory aggregates
//! start together under it. A range of exactly one UTC calendar month with
//! pricing in effect at its start is estimated from those measures.

use std::collections::BTreeMap;
use std::num::NonZeroU128;

use arrow::array::{Array as _, AsArray as _, RecordBatch};
use arrow::datatypes::{Decimal128Type, Int64Type, TimestampMicrosecondType};
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::{DomainTable as _, StorageHourlyTable, UsageHourlyTable};
use chrono::{DateTime, DurationRound as _, TimeDelta, Utc};
use tokio_util::sync::CancellationToken;
use vala_sql::queries::usage::UsageAccounting;
use wyrd_gateway::GatewayCost;
use wyrd_runtime::Permission;
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::{AccountingPeriod, Decimal};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantPolicyRevisionId;
use wyrd_spec::storage::ObjectOrigin;
use wyrd_spec::tenant_policy::{IngressUsage, TenantPolicySnapshotV1};
use wyrd_spec::tenant_policy::{UsagePricingDocument, UsagePricingRevision};
use wyrd_spec::usage::{
    STORAGE_HOURLY_TABLE, USAGE_HOURLY_TABLE, USAGE_METER_VERSION, UsageBucket, UsageEstimate,
    UsageFreshness, UsageGranularity, UsageQuery, UsageReport, UsageSource, UsageSourceTotal,
    UsageStorage, UsageStoragePeriod,
};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam};
#[cfg(any(test, feature = "test-support"))]
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::tenant_policies::{
    TenantStorageSummaryRow, read_tenant_ingress_budget_totals, read_tenant_storage_summary,
    read_tenant_storage_summary_operator, usage_report_reader,
};

use crate::state::AnalyticsState;
use wyrd_server_auth::Caller;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_auth::tenant_policy::pricing;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};

/// Audit operation of a usage read.
const READ: &str = "usage.read";

/// Summed bytes, rows, and objects of one bucket and source.
type Sums = (u64, u64, u64);

/// Bytes in one GiB, the storage-time pricing unit's size.
const GIB: u128 = 1 << 30;

/// The tenant usage read.
pub struct UsageReports<'s> {
    /// Server state providing authorization, Oracle, and Postgres.
    state: &'s AnalyticsState,
}

impl<'s> UsageReports<'s> {
    /// The usage reads of `state`.
    pub const fn new(state: &'s AnalyticsState) -> Self {
        Self { state }
    }

    /// The caller tenant's accepted ingress over `query`'s range.
    ///
    /// Hours before the configured history retention are not served, and the
    /// report is provisional while any of the tenant's summaries await
    /// recording or the range reaches past now. A range of exactly one UTC
    /// calendar month carries an estimate when a pricing revision is in
    /// effect at its start.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without `usage:read`,
    /// `WYRD_SPEC_400_VALIDATION` for an empty, reversed, or over-long range,
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the accounting state
    /// or the usage table cannot be read, and the query's own error when
    /// Oracle fails it.
    pub async fn read(&self, caller: &Caller, query: UsageQuery) -> Result<UsageReport, WyrdError> {
        self.state
            .authorize(caller, &Permission::usage_read(), READ, "usage")?;
        let query = query
            .normalized()
            .map_err(|message| WyrdError::Validation {
                message,
                details: serde_json::json!({ "location": "query" }),
            })?;
        let tenant = caller.data_tenant_id;
        let accounting = UsageAccounting::new(
            self.state
                .postgres
                .operator_pool()
                .ok_or_else(|| unavailable(&"no operator pool"))?,
        );
        let now = Utc::now();
        let measured_through = query.to.min(now);
        let (accounting_state, (retained_from, pricing, storage_summary, batches, storage_batches)) =
            tokio::try_join!(
                async {
                    accounting
                        .state()
                        .await
                        .map_err(|error| unavailable(&error))
                },
                async {
                    let (retained_from, (system, pricing, storage_summary)) = tokio::try_join!(
                        self.retained_from(tenant),
                        self.report_reader_and_storage(tenant, query.from)
                    )?;
                    let tables = [
                        TableRef::new(BifrostNamespace::Audit, UsageHourlyTable::NAME),
                        TableRef::new(BifrostNamespace::Audit, StorageHourlyTable::NAME),
                    ];
                    let read = SystemReadAuthority::resolve(
                        &self.state.bifrost,
                        &self.state.postgres,
                        tenant,
                        system,
                        &tables,
                    )
                    .await
                    .map_err(|error| unavailable(&error))?;
                    let bounded_from = query.from.max(retained_from);
                    let (batches, storage_batches) = Box::pin(async {
                        tokio::try_join!(
                            self.rows(
                                read.for_statement(),
                                query.granularity,
                                bounded_from,
                                query.to
                            ),
                            self.storage_hourly_rows(read, bounded_from, measured_through),
                        )
                    })
                    .await?;
                    Ok((
                        retained_from,
                        pricing,
                        storage_summary,
                        batches,
                        storage_batches,
                    ))
                },
            )?;
        let accounting_start = accounting_state.accounting_start;
        let ingress_watermark = accounting_state.oldest_unemitted_usage_at;
        let storage_reconciled_through =
            storage_summary.as_ref().and_then(|s| s.reconciled_through);
        let storage = summary_to_usage_storage(storage_summary.as_ref(), now);
        let (standalone_time, reconciled_hours) = fold_storage_hourly(&storage_batches)?;
        let expected_storage_hours = u64::try_from(
            (measured_through - query.from.max(retained_from))
                .num_hours()
                .max(0),
        )
        .unwrap_or(u64::MAX);
        let storage_provisional = measured_through < query.to
            || storage_reconciled_through.is_none_or(|t| t < query.to)
            || (expected_storage_hours > 0 && reconciled_hours < expected_storage_hours);
        let storage_period = UsageStoragePeriod {
            from: query.from,
            to: query.to,
            measured_through,
            standalone_byte_microseconds: Decimal::new(&standalone_time.to_string())
                .map_err(|error| unavailable(&error))?,
            provisional: storage_provisional,
        };
        let sums = fold(&batches)?;
        let mut totals: BTreeMap<UsageSource, Sums> = BTreeMap::new();
        let buckets = sums
            .into_iter()
            .map(|((start, source), (bytes, rows, objects))| {
                let total = totals.entry(source).or_default();
                *total = (total.0 + bytes, total.1 + rows, total.2 + objects);
                UsageBucket {
                    start,
                    source,
                    bytes,
                    rows,
                    objects,
                }
            })
            .collect();
        let totals: Vec<UsageSourceTotal> = UsageSource::ALL
            .into_iter()
            .map(|source| {
                let (bytes, rows, objects) = totals.get(&source).copied().unwrap_or_default();
                UsageSourceTotal {
                    source,
                    bytes,
                    rows,
                    objects,
                }
            })
            .collect();
        let pending_summaries = u64::from(ingress_watermark.is_some());
        let total_bytes = totals.iter().map(|total| total.bytes).sum();
        let ingress_provisional =
            query.to > now || ingress_watermark.is_some_and(|wm| wm < query.to);
        let provisional = ingress_provisional || storage_provisional;
        let month = AccountingPeriod::CalendarMonthUtc
            .bounds(query.from)
            .filter(|month| *month == (query.from, query.to));
        let estimate = month.zip(pricing).map(|(month, pricing)| {
            let ingress_complete = accounting_start <= month.0 && retained_from <= month.0;
            let expected_hours =
                u64::try_from((measured_through - month.0).num_hours().max(0)).unwrap_or(u64::MAX);
            let storage_complete = accounting_start <= month.0
                && retained_from <= month.0
                && (expected_hours == 0 || reconciled_hours >= expected_hours);
            estimate(
                &pricing,
                month,
                ingress_complete.then_some(total_bytes),
                storage_complete.then_some(standalone_time),
                provisional,
            )
        });
        Ok(UsageReport {
            meter_version: USAGE_METER_VERSION,
            accounting_start,
            retained_from,
            granularity: query.granularity,
            from: query.from,
            to: query.to,
            total_bytes,
            buckets,
            totals,
            provisional,
            freshness: UsageFreshness {
                last_projected_at: storage_reconciled_through.or(Some(now)),
                pending_summaries,
                oldest_pending_at: ingress_watermark,
            },
            storage,
            storage_period,
            estimate,
        })
    }

    /// `tenant`'s measurement for the background budget refresh, stamped
    /// with `policy_revision`: reads real-time ingress totals from
    /// `wyrd.tenant_ingress_budget_usage` and reconciled standalone bytes from
    /// `wyrd.tenant_storage_summary` with zero Oracle queries.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when Postgres
    /// metadata cannot be read.
    pub async fn measure(
        &self,
        tenant: DataTenantId,
        policy_revision: TenantPolicyRevisionId,
        ingress: bool,
        storage: bool,
    ) -> Result<TenantPolicySnapshotV1, WyrdError> {
        let mut snapshot = TenantPolicySnapshotV1 {
            policy_revision,
            meter_version: USAGE_METER_VERSION,
            ingress_day: None,
            ingress_month: None,
            storage: None,
        };
        if !ingress && !storage {
            return Ok(snapshot);
        }
        let operator = self
            .state
            .postgres
            .operator_pool()
            .ok_or_else(|| unavailable(&"no operator pool"))?;
        let now = Utc::now();
        let period = |period: AccountingPeriod| {
            period
                .bounds(now)
                .ok_or_else(|| unavailable(&"the current period is out of range"))
        };
        let (day, month) = (
            period(AccountingPeriod::CalendarDayUtc)?,
            period(AccountingPeriod::CalendarMonthUtc)?,
        );
        if ingress {
            let totals = read_tenant_ingress_budget_totals(&operator, tenant, day.0, month.0)
                .await
                .map_err(|error| unavailable(&error))?;
            let slot = |(from, to): (DateTime<Utc>, DateTime<Utc>),
                        bytes,
                        measured_at: Option<DateTime<Utc>>| {
                measured_at.map(|measured_at| IngressUsage {
                    from,
                    to,
                    bytes,
                    measured_at,
                    provisional: true,
                })
            };
            snapshot.ingress_day = slot(day, totals.day_bytes, totals.day_measured_at);
            snapshot.ingress_month = slot(month, totals.month_bytes, totals.month_measured_at);
        }
        if storage {
            let summary = read_tenant_storage_summary_operator(&operator, tenant)
                .await
                .map_err(|error| unavailable(&error))?;
            snapshot.storage = summary.map(|row| UsageStorage {
                stored_bytes: u64::try_from(row.stored_bytes).unwrap_or(0),
                standalone_bytes: u64::try_from(row.standalone_bytes).unwrap_or(0),
                measured_at: row.measured_at,
                provisional: true,
            });
        }
        Ok(snapshot)
    }

    /// `tenant`'s SYSTEM principal, read once per report so the sums and
    /// the inventory aggregates all run under it.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when it cannot be
    /// read, and the registry connection's error.
    #[cfg(any(test, feature = "test-support"))]
    async fn system_principal(
        &self,
        tenant: DataTenantId,
    ) -> Result<Option<PrincipalId>, WyrdError> {
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let system = system_principal_id(&mut conn)
            .await
            .map_err(|error| unavailable(&error))?;
        conn.commit().await.map_err(|error| unavailable(&error))?;
        Ok(system.map(PrincipalId::new))
    }

    /// `tenant`'s SYSTEM principal, pricing revision pinned to `month_start`,
    /// and reconciled current storage summary, read on one tenant connection.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when they cannot
    /// be read, the registry connection's error, and `Internal` for an
    /// invalid stored revision.
    async fn report_reader_and_storage(
        &self,
        tenant: DataTenantId,
        month_start: DateTime<Utc>,
    ) -> Result<
        (
            Option<PrincipalId>,
            Option<UsagePricingRevision>,
            Option<TenantStorageSummaryRow>,
        ),
        WyrdError,
    > {
        let mut conn = self.state.registry_tenant_conn(tenant).await?;
        let (system, row) = usage_report_reader(&mut conn, tenant, month_start)
            .await
            .map_err(|error| unavailable(&error))?;
        let storage_summary = read_tenant_storage_summary(&mut conn, tenant)
            .await
            .map_err(|error| unavailable(&error))?;
        conn.commit().await.map_err(|error| unavailable(&error))?;
        Ok((
            system.map(PrincipalId::new),
            row.map(pricing).transpose()?,
            storage_summary,
        ))
    }

    /// The first UTC day whose usage history is still retained for `tenant`.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the retention
    /// cutoff cannot be read.
    async fn retained_from(&self, tenant: DataTenantId) -> Result<DateTime<Utc>, WyrdError> {
        let mut conn = self
            .state
            .postgres
            .vala()
            .tenant_conn(tenant)
            .await
            .map_err(|error| unavailable(&error))?;
        let cutoff = UsageAccounting::retained_cutoff(
            &mut conn,
            tenant,
            USAGE_HOURLY_TABLE,
            UsageHourlyTable::EXPIRATION,
        )
        .await
        .map_err(|error| unavailable(&error))?;
        conn.commit().await.map_err(|error| unavailable(&error))?;
        Ok(cutoff.map_or(DateTime::<Utc>::MIN_UTC, day_start))
    }

    /// Reconciled hourly storage-time rows in `[from, to)` from
    /// `bifrost.system.storage_hourly`, strictly partition-pruned by
    /// `hour_start`.
    ///
    /// # Errors
    /// Returns the query's own error when it fails.
    async fn storage_hourly_rows(
        &self,
        read: SystemReadAuthority,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        if from >= to {
            return Ok(Vec::new());
        }
        let sql = format!(
            "WITH latest AS ( \
                 SELECT hour_start, origin, \
                        last_value(byte_microseconds ORDER BY wyrd_ingested_at) AS byte_microseconds, \
                        last_value(reconciled ORDER BY wyrd_ingested_at) AS reconciled \
                   FROM {STORAGE_HOURLY_TABLE} \
                  WHERE hour_start >= $1 AND hour_start < $2 \
                  GROUP BY hour_start, origin \
             ) \
             SELECT origin, \
                    sum(byte_microseconds) AS byte_microseconds, \
                    count(DISTINCT hour_start) FILTER (WHERE reconciled) AS reconciled_hours \
               FROM latest \
              GROUP BY origin"
        );
        self.run(read, sql, from, to).await
    }

    /// The tenant's sums per `granularity` bucket and source over the hours
    /// in `[from, to)`, aggregated by one grouped query whose `hour_start`
    /// range prunes the table's daily partitions, under `read`, the tenant
    /// SYSTEM authority granted the usage table. A table the tenant never
    /// wrote reads as no rows.
    ///
    /// Each delivered delta counts once by its delivery identity: a
    /// delivery's rows are immutable with one row per key, so an offer that
    /// lands again after its receipt left Scribe's retry history, such as a
    /// delayed sender's after a takeover, appends exact duplicates that the
    /// `DISTINCT` keeps once.
    ///
    /// # Errors
    /// Returns the query's own error when it fails.
    async fn rows(
        &self,
        read: SystemReadAuthority,
        granularity: UsageGranularity,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        if from >= to {
            return Ok(Vec::new());
        }
        self.run(read, ingress_sql(granularity), from, to).await
    }

    /// The executed plan of [`Self::rows`]' daily sum of `tenant`'s hours in
    /// `[from, to)`, analyzed under the same SYSTEM authority and query path:
    /// `plan_type` and `plan` text rows whose `Plan with Metrics` row reports
    /// what each scan read, so a caller can see which partition files the
    /// time bounds left unopened.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the SYSTEM
    /// principal or read authority is unavailable, and the query's own error
    /// when it fails.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn explain_ingress(
        &self,
        tenant: DataTenantId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let system = self.system_principal(tenant).await?;
        let tables = [TableRef::new(
            BifrostNamespace::Audit,
            UsageHourlyTable::NAME,
        )];
        let read = SystemReadAuthority::resolve(
            &self.state.bifrost,
            &self.state.postgres,
            tenant,
            system,
            &tables,
        )
        .await
        .map_err(|error| unavailable(&error))?;
        let sql = format!("EXPLAIN ANALYZE {}", ingress_sql(UsageGranularity::Day));
        self.run(read, sql, from, to).await
    }

    /// Run `sql`, binding `from` and `to` as `$1` and `$2`, under `read`
    /// within half the request timeout. A table the tenant never wrote reads
    /// as no rows.
    ///
    /// # Errors
    /// Returns the query's own error when it fails.
    async fn run(
        &self,
        read: SystemReadAuthority,
        sql: String,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<RecordBatch>, WyrdError> {
        let mut batches = Vec::new();
        let query = AuthorizedQueryRunner::new(
            std::sync::Arc::clone(&self.state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        );
        let instant = |at: DateTime<Utc>| {
            QueryParam::String(at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
        };
        let budget = self.state.settings.limits.timeout / 2;
        let run = query.run_with(
            BifrostQueryRequest {
                sql,
                params: vec![instant(from), instant(to)],
                deadline_ms: Some(i64::try_from(budget.as_millis()).unwrap_or(i64::MAX)),
                profile: false,
                row_limit: None,
            },
            |batch| {
                batches.push(batch);
                Ok(())
            },
        );
        match run.await {
            Err(error) if error.code() == TABLE_NOT_FOUND => {}
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        Ok(batches)
    }
}

/// The ingress sum of the delivered hours in `[$1, $2)` per `granularity`
/// bucket and source, each delivered delta counted once.
fn ingress_sql(granularity: UsageGranularity) -> String {
    let unit = match granularity {
        UsageGranularity::Hour => "hour",
        UsageGranularity::Day => "day",
    };
    format!(
        "SELECT date_trunc('{unit}', hour_start) AS bucket, source, \
         sum(bytes_delta) AS bytes, sum(rows_delta) AS row_count, \
         sum(object_count_delta) AS objects \
         FROM (SELECT DISTINCT delivery_id, hour_start, source, bytes_delta, \
         rows_delta, object_count_delta FROM {USAGE_HOURLY_TABLE} \
         WHERE meter_version = {USAGE_METER_VERSION} \
         AND hour_start >= $1 AND hour_start < $2) AS delivered \
         GROUP BY 1, source"
    )
}

/// The unavailable-read error, logged with its cause.
fn unavailable(error: &dyn std::fmt::Display) -> WyrdError {
    tracing::warn!(%error, "tenant usage cannot be read");
    WyrdError::from(BifrostError::QueryVisibilityUnavailable)
}

/// Maps `wyrd.tenant_storage_summary` into the public [`UsageStorage`] view.
fn summary_to_usage_storage(
    summary: Option<&TenantStorageSummaryRow>,
    now: DateTime<Utc>,
) -> UsageStorage {
    match summary {
        Some(row) => UsageStorage {
            stored_bytes: u64::try_from(row.stored_bytes).unwrap_or(0),
            standalone_bytes: u64::try_from(row.standalone_bytes).unwrap_or(0),
            measured_at: row.measured_at,
            provisional: true,
        },
        None => UsageStorage {
            stored_bytes: 0,
            standalone_bytes: 0,
            measured_at: now,
            provisional: true,
        },
    }
}

/// Folds `bifrost.system.storage_hourly` aggregate batches into
/// `(standalone_byte_microseconds, max_reconciled_hours)`.
///
/// Bifrost origins (`bifrost_data`, `bifrost_metadata`) are excluded from
/// standalone byte-time charges.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a row is malformed.
fn fold_storage_hourly(batches: &[RecordBatch]) -> Result<(u128, u64), WyrdError> {
    let invalid = |what: &str| unavailable(&format!("a storage_hourly row is malformed: {what}"));
    let mut standalone_time = 0_u128;
    let mut reconciled_hours = 0_u64;
    for batch in batches {
        let origins = batch
            .column_by_name("origin")
            .and_then(|column| column.as_string_opt::<i32>())
            .ok_or_else(|| invalid("origin"))?;
        let byte_micros = batch
            .column_by_name("byte_microseconds")
            .and_then(|column| column.as_primitive_opt::<Decimal128Type>())
            .ok_or_else(|| invalid("byte_microseconds"))?;
        let hours = batch
            .column_by_name("reconciled_hours")
            .and_then(|column| column.as_primitive_opt::<Int64Type>())
            .ok_or_else(|| invalid("reconciled_hours"))?;
        for row in 0..batch.num_rows() {
            if origins.is_null(row) {
                return Err(invalid("null origin"));
            }
            let origin =
                ObjectOrigin::parse(origins.value(row)).ok_or_else(|| invalid("unknown origin"))?;
            let h = if hours.is_null(row) {
                0
            } else {
                u64::try_from(hours.value(row)).map_err(|_| invalid("negative reconciled_hours"))?
            };
            reconciled_hours = reconciled_hours.max(h);
            if !origin.is_bifrost() && !byte_micros.is_null(row) {
                let value = u128::try_from(byte_micros.value(row))
                    .map_err(|_| invalid("negative byte_microseconds"))?;
                standalone_time = standalone_time.saturating_add(value);
            }
        }
    }
    Ok((standalone_time, reconciled_hours))
}

/// The estimate of `month` under `pricing`, from its accepted ingress bytes
/// and standalone byte-microseconds, either `None` when not completely
/// measured.
///
/// Each category's charge is exact and the total sums the exact charges
/// before rendering truncates to the shared cost precision. An unpriced
/// category charges a known zero; a priced one whose usage is unknown is
/// `None`, and so is the total. Storage is rated in GiB-months of the full
/// calendar month, so the included allowance and overage use that unit
/// even while the month is in progress.
fn estimate(
    pricing: &UsagePricingRevision,
    (from, to): (DateTime<Utc>, DateTime<Utc>),
    ingress_bytes: Option<u64>,
    standalone_byte_microseconds: Option<u128>,
    provisional: bool,
) -> UsageEstimate {
    let UsagePricingDocument::V1(terms) = &pricing.document;
    let base = GatewayCost::from_decimal(&terms.base_fee);
    let ingress = match (&terms.bifrost_ingress, ingress_bytes) {
        (None, _) => Some(GatewayCost::zero()),
        (Some(_), None) => None,
        (Some(price), Some(bytes)) => Some(
            GatewayCost::from(u128::from(bytes.saturating_sub(price.included_bytes))).mul_div(
                &GatewayCost::from_decimal(&price.overage.amount),
                NonZeroU128::from(price.overage.per_bytes),
            ),
        ),
    };
    let gib_month = (to - from)
        .num_microseconds()
        .and_then(|micros| u128::try_from(micros).ok())
        .and_then(|micros| GIB.checked_mul(micros))
        .and_then(NonZeroU128::new);
    let storage = match (
        &terms.object_storage,
        standalone_byte_microseconds,
        gib_month,
    ) {
        (None, _, _) => Some(GatewayCost::zero()),
        (Some(_), None, _) | (Some(_), _, None) => None,
        (Some(price), Some(byte_micros), Some(gib_month)) => {
            let one = NonZeroU128::MIN;
            let included = GatewayCost::from_decimal(&price.included_gib_month)
                .mul_div(&GatewayCost::from(gib_month.get()), one);
            Some(
                GatewayCost::from(byte_micros)
                    .saturating_sub(&included)
                    .mul_div(
                        &GatewayCost::from_decimal(&price.overage_per_gib_month),
                        gib_month,
                    ),
            )
        }
    };
    let total = ingress
        .clone()
        .zip(storage.clone())
        .map(|(ingress, storage)| (base.clone() + ingress + storage).to_decimal());
    UsageEstimate {
        pricing_revision: pricing.revision,
        currency: terms.currency.clone(),
        base_amount: base.to_decimal(),
        ingress_amount: ingress.map(|amount| amount.to_decimal()),
        storage_amount: storage.map(|amount| amount.to_decimal()),
        total_amount: total,
        provisional,
    }
}

/// The start of the UTC day holding `at`, the daily partition it lies in.
fn day_start(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(TimeDelta::days(1)).unwrap_or(at)
}

/// Collect bucket rows by start, then source.
///
/// # Errors
/// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a row is
/// malformed, names a source outside the closed set, holds a negative sum,
/// or repeats a bucket and source.
fn fold(
    batches: &[RecordBatch],
) -> Result<BTreeMap<(DateTime<Utc>, UsageSource), Sums>, WyrdError> {
    let invalid = |what: &str| unavailable(&format!("a usage row is malformed: {what}"));
    let mut sums: BTreeMap<(DateTime<Utc>, UsageSource), Sums> = BTreeMap::new();
    for batch in batches {
        let count = |name: &str| {
            batch
                .column_by_name(name)
                .and_then(|column| column.as_primitive_opt::<Int64Type>())
                .ok_or_else(|| invalid(name))
        };
        let (bytes, rows, objects) = (count("bytes")?, count("row_count")?, count("objects")?);
        let starts = batch
            .column_by_name("bucket")
            .and_then(|column| column.as_primitive_opt::<TimestampMicrosecondType>())
            .ok_or_else(|| invalid("bucket"))?;
        let sources = batch
            .column_by_name("source")
            .and_then(|column| column.as_string_opt::<i32>())
            .ok_or_else(|| invalid("source"))?;
        for row in 0..batch.num_rows() {
            if starts.is_null(row) || sources.is_null(row) {
                return Err(invalid("null key"));
            }
            let start = DateTime::from_timestamp_micros(starts.value(row))
                .ok_or_else(|| invalid("bucket"))?;
            let source = UsageSource::parse(sources.value(row)).ok_or_else(|| invalid("source"))?;
            let value = |column: &arrow::array::Int64Array| {
                u64::try_from(column.value(row)).map_err(|_| invalid("negative sum"))
            };
            let sums_row = (value(bytes)?, value(rows)?, value(objects)?);
            if sums.insert((start, source), sums_row).is_some() {
                return Err(invalid("repeated bucket"));
            }
        }
    }
    Ok(sums)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, StringArray, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

    use super::*;

    /// The instant RFC 3339 `text` names.
    ///
    /// # Panics
    /// Panics when `text` does not parse.
    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("test instant parses")
            .with_timezone(&Utc)
    }

    /// History is served from the start of the daily partition holding the
    /// expiry cutoff, which Forge never removes.
    ///
    /// # Panics
    /// Panics when the first retained hour is wrong.
    #[test]
    fn retention_starts_at_the_cutoffs_day() {
        assert_eq!(
            day_start(at("2025-10-25T10:15:00.5Z")),
            at("2025-10-25T00:00:00Z")
        );
        assert_eq!(
            day_start(at("2025-10-25T00:00:00Z")),
            at("2025-10-25T00:00:00Z")
        );
    }

    /// Grouped bucket rows collect in start then source order; a source
    /// outside the closed set or a repeated key is refused, never dropped.
    ///
    /// # Panics
    /// Panics when the rows collect wrongly or an invalid row is accepted.
    #[test]
    fn bucket_rows_collect_in_order_and_refuse_invalid_keys() {
        let batch = |sources: Vec<&str>, days: [&str; 2]| {
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(
                        "bucket",
                        DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                        false,
                    ),
                    Field::new("source", DataType::Utf8, false),
                    Field::new("bytes", DataType::Int64, false),
                    Field::new("row_count", DataType::Int64, false),
                    Field::new("objects", DataType::Int64, false),
                ])),
                vec![
                    Arc::new(
                        TimestampMicrosecondArray::from(
                            days.map(|day| at(day).timestamp_micros()).to_vec(),
                        )
                        .with_timezone("UTC"),
                    ),
                    Arc::new(StringArray::from(sources)),
                    Arc::new(Int64Array::from(vec![7, 15])),
                    Arc::new(Int64Array::from(vec![1, 3])),
                    Arc::new(Int64Array::from(vec![1, 0])),
                ],
            )
            .expect("test batch builds")
        };
        let (late, early) = ("2026-11-25T00:00:00Z", "2026-11-24T00:00:00Z");
        let rows =
            fold(&[batch(vec!["other_managed", "traces"], [late, early])]).expect("rows collect");
        assert_eq!(
            rows.into_iter().collect::<Vec<_>>(),
            vec![
                ((at(early), UsageSource::Traces), (15, 3, 0)),
                ((at(late), UsageSource::OtherManaged), (7, 1, 1)),
            ]
        );
        assert!(fold(&[batch(vec!["traces", "requests"], [late, early])]).is_err());
        assert!(fold(&[batch(vec!["traces", "traces"], [late, late])]).is_err());
    }
    /// `pricing` as revision `revision` of the test tenant.
    ///
    /// # Panics
    /// Panics when the pricing does not decode.
    fn priced(pricing: serde_json::Value) -> UsagePricingRevision {
        UsagePricingRevision {
            tenant_id: DataTenantId::new_v7(),
            revision: wyrd_spec::ids::UsagePricingRevisionId::new_v7(),
            effective_from: at("2026-01-01T00:00:00Z"),
            document: serde_json::from_value(
                serde_json::json!({ "schema_version": "1", "spec": pricing }),
            )
            .expect("test pricing decodes"),
        }
    }

    /// The UTC calendar month holding `text`.
    ///
    /// # Panics
    /// Panics when `text` does not parse.
    fn month_of(text: &str) -> (DateTime<Utc>, DateTime<Utc>) {
        AccountingPeriod::CalendarMonthUtc
            .bounds(at(text))
            .expect("test month")
    }

    /// Byte-microseconds of `numerator / denominator` GiB-months in `month`.
    fn gib_months(
        month: (DateTime<Utc>, DateTime<Utc>),
        numerator: u128,
        denominator: u128,
    ) -> u128 {
        let micros = u128::try_from((month.1 - month.0).num_microseconds().unwrap_or_default())
            .unwrap_or_default();
        GIB * micros * numerator / denominator
    }

    /// `estimate`'s amounts as text, `None` for an unknown amount.
    fn amounts(estimate: &UsageEstimate) -> [Option<&str>; 4] {
        [
            Some(estimate.base_amount.as_str()),
            estimate.ingress_amount.as_ref().map(Decimal::as_str),
            estimate.storage_amount.as_ref().map(Decimal::as_str),
            estimate.total_amount.as_ref().map(Decimal::as_str),
        ]
    }

    /// A minute of storage in April costs one cent and a coverage gap withholds the total.
    ///
    /// # Panics
    /// Panics if the reported estimate confuses missing coverage and measured time.
    #[test]
    fn console_storage_minute() {
        let pricing = priced(serde_json::json!({
            "currency": "USD",
            "base_fee": "0",
            "object_storage": {"included_gib_month": "0", "overage_per_gib_month": "7.2"}
        }));
        let april = month_of("2026-04-30T23:59:00Z");
        let minute = 60 * GIB * 60_000_000;
        assert_eq!(
            amounts(&estimate(&pricing, april, Some(0), Some(minute), true)),
            [Some("0"), Some("0"), Some("0.01"), Some("0.01")]
        );
        assert_eq!(
            amounts(&estimate(&pricing, april, Some(0), None, true)),
            [Some("0"), Some("0"), None, None]
        );
    }

    /// Independent invoice examples cover included usage, unknown history and exact overages.
    ///
    /// # Panics
    /// Panics when the pricing owner loses precision or bills included traffic.
    #[test]
    fn console_ingress_prices() {
        const G: u64 = 1_073_741_824;
        let month = month_of("2026-04-17T00:00:00Z");
        for (base, allowance, rate, bytes, overage, total) in [
            ("0", 5, "0", 0, "0", "0"),
            ("0", 5, "0", 5 * G, "0", "0"),
            ("0", 5, "0", 5 * G + 1, "0", "0"),
            ("15", 25, "1", 0, "0", "15"),
            ("15", 25, "1", 25 * G - 1, "0", "15"),
            ("15", 25, "1", 25 * G, "0", "15"),
            (
                "15",
                25,
                "1",
                25 * G + 1,
                "0.000000000931",
                "15.000000000931",
            ),
            ("15", 25, "1", 25 * G + G / 2, "0.5", "15.5"),
            ("15", 25, "1", 30 * G, "5", "20"),
            ("49", 100, "1", 100 * G, "0", "49"),
            ("49", 100, "1", 100_000_000_000, "0", "49"),
            ("49", 100, "1", 112 * G + G / 2, "12.5", "61.5"),
            ("249", 500, "0.75", 500 * G, "0", "249"),
            ("249", 500, "0.75", 502 * G, "1.5", "250.5"),
        ] {
            let pricing = priced(serde_json::json!({
                "currency": "USD", "base_fee": base,
                "bifrost_ingress": {
                    "included_bytes": allowance * G,
                    "overage": {"amount": rate, "per_bytes": G}
                }
            }));
            assert_eq!(
                amounts(&estimate(&pricing, month, Some(bytes), Some(0), false)),
                [Some(base), Some(overage), Some("0"), Some(total)],
                "{allowance} GiB allowance with {bytes} bytes"
            );
            if bytes == 30 * G {
                assert_eq!(
                    amounts(&estimate(&pricing, month, None, Some(0), true)),
                    [Some("15"), None, Some("0"), None]
                );
            }
        }
    }

    /// A priced month charges overage above its included ingress bytes and
    /// GiB-months exactly, in the revision's currency, and totals the base
    /// fee with both charges.
    ///
    /// # Panics
    /// Panics when an amount, the currency, or the revision differs.
    #[test]
    fn a_priced_month_charges_exact_overage_above_its_allowances() {
        let pricing = priced(serde_json::json!({
            "currency": "EUR",
            "base_fee": "12.5",
            "bifrost_ingress": {
                "included_bytes": 1000,
                "overage": { "amount": "0.25", "per_bytes": 1_073_741_824_u64 },
            },
            "object_storage": { "included_gib_month": "0.5", "overage_per_gib_month": "0.023" },
        }));
        let month = month_of("2026-11-10T00:00:00Z");
        let estimate = estimate(
            &pricing,
            month,
            Some(3 * 1_073_741_824 + 1000),
            Some(gib_months(month, 5, 2)),
            true,
        );
        assert_eq!(
            amounts(&estimate),
            [Some("12.5"), Some("0.75"), Some("0.046"), Some("13.296")]
        );
        assert_eq!(estimate.currency.as_str(), "EUR");
        assert_eq!(estimate.pricing_revision, pricing.revision);
        assert!(estimate.provisional);
        let under = super::estimate(
            &pricing,
            month,
            Some(999),
            Some(gib_months(month, 1, 4)),
            false,
        );
        assert_eq!(
            amounts(&under),
            [Some("12.5"), Some("0"), Some("0"), Some("12.5")],
            "usage within its allowances is never a negative charge"
        );
    }

    /// An unpriced category charges a known zero; a priced category whose
    /// usage is unknown has no amount, and then neither does the total.
    ///
    /// # Panics
    /// Panics when an unknown amount is claimed or an unpriced one is not
    /// zero.
    #[test]
    fn unknown_usage_is_never_a_claimed_total_and_unpriced_is_zero() {
        let month = month_of("2026-11-10T00:00:00Z");
        let base = priced(serde_json::json!({ "currency": "USD", "base_fee": "0" }));
        assert_eq!(
            amounts(&estimate(
                &base,
                month,
                None,
                Some(gib_months(month, 7, 1)),
                false
            )),
            [Some("0"), Some("0"), Some("0"), Some("0")]
        );
        let metered = priced(serde_json::json!({
            "currency": "USD",
            "base_fee": "3",
            "bifrost_ingress": {
                "included_bytes": 0,
                "overage": { "amount": "1", "per_bytes": 1 },
            },
            "object_storage": { "included_gib_month": "0", "overage_per_gib_month": "2" },
        }));
        assert_eq!(
            amounts(&estimate(
                &metered,
                month,
                None,
                Some(gib_months(month, 1, 2)),
                false
            )),
            [Some("3"), None, Some("1"), None]
        );
        assert_eq!(
            amounts(&estimate(&metered, month, Some(10), None, false)),
            [Some("3"), Some("10"), None, None],
            "incomplete storage must yield null storage_amount and null total_amount"
        );
    }

    /// Storage-time rates GiB-months of the full calendar month, not the
    /// elapsed part, and repeating charges sum exactly before the total
    /// truncates to 12 fractional digits.
    ///
    /// # Panics
    /// Panics when a month's length or the rendering differs.
    #[test]
    fn storage_rates_whole_months_and_totals_truncate_once() {
        let pricing = priced(serde_json::json!({
            "currency": "USD",
            "base_fee": "0",
            "bifrost_ingress": {
                "included_bytes": 0,
                "overage": { "amount": "2", "per_bytes": 3 },
            },
            "object_storage": { "included_gib_month": "0", "overage_per_gib_month": "1" },
        }));
        let february = month_of("2026-02-14T00:00:00Z");
        let half = gib_months(february, 1, 2);
        assert_eq!(
            estimate(&pricing, february, Some(0), Some(half), true).storage_amount,
            Some(Decimal::new("0.5").expect("decimal")),
            "half of February's byte-time is half a GiB-month"
        );
        assert_eq!(
            amounts(&estimate(
                &pricing,
                february,
                Some(1),
                Some(gib_months(february, 2, 3)),
                false
            )),
            [
                Some("0"),
                Some("0.666666666666"),
                Some("0.666666666666"),
                Some("1.333333333333"),
            ]
        );
    }
}
