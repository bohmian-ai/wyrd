//! The authorized tenant usage read shared by HTTP and MCP.
//!
//! A read authorizes `usage:read`, stages the decision on the audit outbox,
//! then sums the caller tenant's recorded hourly deltas through Oracle under
//! the tenant SYSTEM principal granted only the usage table. The SQL binds its
//! range and is bounded by [`UsageQuery::normalized`]. Freshness reads the
//! caller tenant's own custody rows on an RLS-bound connection, so a caller
//! never sees another tenant's totals or queues. Storage is measured apart,
//! from the object inventory: stored bytes now and standalone storage-time
//! over the range. The accounting start and the tenant's state and SYSTEM
//! principal are read concurrently; one read authority granting the usage
//! table and the inventory is then resolved, and the sums and both inventory
//! aggregates start together under it.

use std::collections::BTreeMap;

use arrow::array::{Array as _, AsArray as _, RecordBatch};
use arrow::datatypes::{Int64Type, TimestampMicrosecondType};
use chrono::{DateTime, DurationRound as _, TimeDelta, Utc};
use tokio_util::sync::CancellationToken;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::tables::storage::ObjectsTable;
use vala_bifrost_redux::tables::{DomainTable as _, UsageHourlyTable};
use vala_sql::queries::usage::{UsageBacklog, UsageCustody};
use wyrd_runtime::Permission;
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::{AccountingPeriod, Decimal};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::TenantPolicyRevisionId;
use wyrd_spec::tenant_policy::{IngressUsage, TenantPolicySnapshotV1};
use wyrd_spec::usage::{
    USAGE_HOURLY_TABLE, USAGE_METER_VERSION, UsageBucket, UsageFreshness, UsageGranularity,
    UsageQuery, UsageReport, UsageSource, UsageSourceTotal, UsageStorage, UsageStoragePeriod,
};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;

use crate::audit;
use crate::components::auth::Caller;
use crate::components::storage::inventory::{ObjectInventory, ObjectOrigin};
use crate::query::scheduled::ScheduledQueryCaller;
use crate::state::AppState;
use crate::verification::authority::SystemReadAuthority;
use crate::verification::inputs::TABLE_NOT_FOUND;

/// Audit operation of a usage read.
const READ: &str = "usage.read";

/// Summed bytes, rows, and objects of one bucket and source.
type Sums = (u64, u64, u64);

/// The tenant usage read.
pub(crate) struct UsageReports<'s> {
    /// Server state providing authorization, Oracle, and Postgres.
    state: &'s AppState,
}

impl<'s> UsageReports<'s> {
    /// The usage reads of `state`.
    pub(crate) const fn new(state: &'s AppState) -> Self {
        Self { state }
    }

    /// The caller tenant's accepted ingress over `query`'s range.
    ///
    /// Hours before the configured history retention are not served, and the
    /// report is provisional while any of the tenant's summaries await
    /// recording or the range reaches past now.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] without `usage:read`,
    /// `WYRD_SPEC_400_VALIDATION` for an empty, reversed, or over-long range,
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the accounting state
    /// or the usage table cannot be read, and the query's own error when
    /// Oracle fails it.
    pub(crate) async fn read(
        &self,
        caller: &Caller,
        query: UsageQuery,
    ) -> Result<UsageReport, WyrdError> {
        audit::authorize(self.state, caller, &Permission::usage_read(), READ, "usage")?;
        let query = query
            .normalized()
            .map_err(|message| WyrdError::Validation {
                message,
                details: serde_json::json!({ "location": "query" }),
            })?;
        let tenant = caller.data_tenant_id;
        let custody = UsageCustody::new(
            self.state
                .postgres
                .operator_pool()
                .ok_or_else(|| unavailable(&"no operator pool"))?,
        );
        let now = Utc::now();
        let measured_through = query.to.min(now);
        let (accounting_start, (backlog, retained_from, batches, stored, accrued)) = tokio::try_join!(
            async {
                custody
                    .accounting_start()
                    .await
                    .map_err(|error| unavailable(&error))
            },
            async {
                let ((backlog, retained_from), system) =
                    tokio::try_join!(self.tenant_state(tenant), self.system_principal(tenant))?;
                let tables = [
                    TableRef::new(BifrostNamespace::Audit, UsageHourlyTable::NAME),
                    TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME),
                ];
                let read = SystemReadAuthority::resolve(self.state, tenant, system, &tables)
                    .await
                    .map_err(|error| unavailable(&error))?;
                let inventory = ObjectInventory::new(self.state).reading_with(read.clone());
                // Boxed: three concurrent Oracle reads make a future too
                // large to keep inline in every caller's.
                let (batches, stored, accrued) = Box::pin(async {
                    tokio::try_join!(
                        self.rows(
                            read,
                            query.granularity,
                            query.from.max(retained_from),
                            query.to,
                        ),
                        inventory.stored_bytes(tenant, now),
                        inventory.storage_time(tenant, query.from, measured_through),
                    )
                })
                .await?;
                Ok((backlog, retained_from, batches, stored, accrued))
            },
        )?;
        let storage = current_storage(&stored, now);
        let standalone_time: u128 = accrued
            .iter()
            .filter(|(origin, _)| !origin.is_bifrost())
            .map(|(_, time)| time)
            .sum();
        let storage_period = UsageStoragePeriod {
            from: query.from,
            to: query.to,
            measured_through,
            standalone_byte_microseconds: Decimal::new(&standalone_time.to_string())
                .map_err(|error| unavailable(&error))?,
            provisional: measured_through < query.to,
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
        let pending_summaries = u64::try_from(backlog.pending).unwrap_or(0);
        Ok(UsageReport {
            meter_version: USAGE_METER_VERSION,
            accounting_start,
            retained_from,
            granularity: query.granularity,
            from: query.from,
            to: query.to,
            total_bytes: totals.iter().map(|total| total.bytes).sum(),
            buckets,
            totals,
            provisional: pending_summaries > 0 || query.to > now,
            freshness: UsageFreshness {
                last_projected_at: backlog.last_projected_at,
                pending_summaries,
                oldest_pending_at: backlog.oldest_pending_at,
            },
            storage,
            storage_period,
        })
    }

    /// `tenant`'s measurement for the background budget refresh, stamped
    /// with `policy_revision`: the current UTC day's and month's accepted
    /// ingress when `ingress`, and current stored bytes when `storage`.
    ///
    /// It runs the report's own ingress sum, once at daily granularity over
    /// the month, and its current-inventory aggregate, concurrently under the
    /// same tenant SYSTEM read authority, so a budget and the report measure
    /// alike. A slot not asked for stays unmeasured, never zero. The month is
    /// never clipped by history retention, since the usage table retains at
    /// least [`wyrd_spec::usage::DEFAULT_USAGE_RETENTION_MONTHS`] months.
    /// Both ingress slots are provisional: a current period may still grow.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the SYSTEM
    /// principal, the read authority, or a sum cannot be read, and the
    /// query's own error when Oracle fails it.
    pub(crate) async fn measure(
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
        let mut tables = Vec::with_capacity(2);
        if ingress {
            tables.push(TableRef::new(
                BifrostNamespace::Audit,
                UsageHourlyTable::NAME,
            ));
        }
        if storage {
            tables.push(TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME));
        }
        if tables.is_empty() {
            return Ok(snapshot);
        }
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
        let system = self.system_principal(tenant).await?;
        let read = SystemReadAuthority::resolve(self.state, tenant, system, &tables)
            .await
            .map_err(|error| unavailable(&error))?;
        let inventory = ObjectInventory::new(self.state).reading_with(read.clone());
        let (batches, stored) = Box::pin(async {
            tokio::try_join!(
                async {
                    if ingress {
                        self.rows(read, UsageGranularity::Day, month.0, month.1)
                            .await
                            .map(Some)
                    } else {
                        Ok(None)
                    }
                },
                async {
                    if storage {
                        inventory.stored_bytes(tenant, now).await.map(Some)
                    } else {
                        Ok(None)
                    }
                },
            )
        })
        .await?;
        if let Some(batches) = batches {
            let sums = fold(&batches)?;
            let slot = |(from, to): (DateTime<Utc>, DateTime<Utc>), bytes| IngressUsage {
                from,
                to,
                bytes,
                measured_at: now,
                provisional: true,
            };
            snapshot.ingress_day = Some(slot(
                day,
                sums.iter()
                    .filter(|((start, _), _)| *start == day.0)
                    .map(|(_, (bytes, _, _))| bytes)
                    .sum(),
            ));
            snapshot.ingress_month =
                Some(slot(month, sums.values().map(|(bytes, _, _)| bytes).sum()));
        }
        snapshot.storage = stored.map(|stored| current_storage(&stored, now));
        Ok(snapshot)
    }

    /// `tenant`'s SYSTEM principal, read once per report so the sums and
    /// the inventory aggregates all run under it.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when it cannot be
    /// read, and the registry connection's error.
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

    /// `tenant`'s recording backlog and the first hour its history still
    /// serves, read in one statement on its own RLS-bound connection.
    ///
    /// The history bound is the start of the UTC day holding the cutoff Forge
    /// enforces for the tenant's usage table, its stored horizon or else the
    /// 13-month default, derived by `PostgreSQL` exactly as Forge derives it.
    /// Forge removes only whole daily partitions that end before the cutoff,
    /// so every hour from that day on is still retained, and a read never
    /// reports an expired hour as zero.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when either cannot
    /// be read.
    async fn tenant_state(
        &self,
        tenant: DataTenantId,
    ) -> Result<(UsageBacklog, DateTime<Utc>), WyrdError> {
        let mut conn = self
            .state
            .postgres
            .vala()
            .tenant_conn(tenant)
            .await
            .map_err(|error| unavailable(&error))?;
        let (backlog, cutoff) = UsageCustody::tenant_state(
            &mut conn,
            tenant,
            USAGE_HOURLY_TABLE,
            UsageHourlyTable::EXPIRATION,
        )
        .await
        .map_err(|error| unavailable(&error))?;
        conn.commit().await.map_err(|error| unavailable(&error))?;
        Ok((backlog, cutoff.map_or(DateTime::<Utc>::MIN_UTC, day_start)))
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
        let mut batches = Vec::new();
        if from >= to {
            return Ok(batches);
        }
        let query = ScheduledQueryCaller::new(
            self.state.clone(),
            read.into_context(),
            CancellationToken::new(),
        );
        let instant = |at: DateTime<Utc>| {
            QueryParam::String(at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
        };
        let unit = match granularity {
            UsageGranularity::Hour => "hour",
            UsageGranularity::Day => "day",
        };
        let budget = self.state.settings.limits.timeout / 2;
        let run = query.run_with(
            BifrostQueryRequest {
                sql: format!(
                    "SELECT date_trunc('{unit}', hour_start) AS bucket, source, \
                     sum(bytes_delta) AS bytes, sum(rows_delta) AS row_count, \
                     sum(object_count_delta) AS objects \
                     FROM (SELECT DISTINCT delivery_id, hour_start, source, bytes_delta, \
                     rows_delta, object_count_delta FROM {USAGE_HOURLY_TABLE} \
                     WHERE meter_version = {USAGE_METER_VERSION} \
                     AND hour_start >= $1 AND hour_start < $2) AS delivered \
                     GROUP BY 1, source"
                ),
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

/// The unavailable-read error, logged with its cause.
fn unavailable(error: &dyn std::fmt::Display) -> WyrdError {
    tracing::warn!(%error, "tenant usage cannot be read");
    WyrdError::from(BifrostError::QueryVisibilityUnavailable)
}

/// Current storage from the inventory's stored bytes by origin, measured at
/// `now`: every object, and standalone objects apart from Bifrost files.
/// Always provisional, since object effects reach the inventory eventually.
fn current_storage(stored: &BTreeMap<ObjectOrigin, u64>, now: DateTime<Utc>) -> UsageStorage {
    UsageStorage {
        stored_bytes: stored.values().sum(),
        standalone_bytes: stored
            .iter()
            .filter(|(origin, _)| !origin.is_bifrost())
            .map(|(_, bytes)| bytes)
            .sum(),
        measured_at: now,
        provisional: true,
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
}
