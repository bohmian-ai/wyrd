//! Hourly physical storage metering and reconciliation.
//!
//! [`StorageReconciler`] is the sole writer of `wyrd.tenant_storage_summary`
//! and `bifrost.system.storage_hourly`:
//! - Standalone objects (`<tenant_uuid>/{cards,evidence,rum}/...`) are
//!   reconciled directly against object storage so any create or delete lost
//!   by `RecordedObjectStore`'s in-memory outbox on crash heals within one
//!   hour.
//! - Bifrost physical files (`tenants/<tenant_uuid>/...`) are summed from
//!   `vala.file_list` / catalog metadata for operational visibility only,
//!   never counted toward standalone charges or `object_storage` budgets.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::{
    ArrayRef, BooleanArray, Decimal128Array, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow::datatypes::Schema;
use bifrost_oracle::tables::{DomainTable as _, StorageHourlyTable};
use chrono::{DateTime, DurationRound as _, TimeDelta, Utc};
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::storage::ObjectOrigin;
use wyrd_sql::OperatorPool;
use wyrd_sql::queries::tenant_policies::{
    TenantStorageSummaryRow, budget_measurement_page, insert_tenant_storage_summary,
    list_reconcilable_tenants, upsert_tenant_storage_summary,
};

use crate::state::RegistryState;
use wyrd_server_outbox::ScribeWrite;

/// Cadence of the background storage metering and reconciliation pass.
const INTERVAL: Duration = Duration::from_secs(3_600);

/// Microseconds in one UTC hour.
const HOUR_MICROS: i128 = 3_600_000_000;

/// Longest one `storage_hourly` Scribe emission waits for acknowledgement.
const SEND_BUDGET: Duration = Duration::from_secs(30);

/// Namespace UUID for deterministic `bifrost.system.storage_hourly` batch ids.
const STORAGE_HOURLY_NAMESPACE: Uuid = Uuid::from_u128(0x019a_7c2e_4f81_7b00_9c3d_6e2a_1f84_0b52);

/// Deterministic batch id for `(tenant, hour_start)`.
#[must_use]
pub fn storage_hourly_batch_id(tenant: DataTenantId, hour_start_micros: i64) -> Uuid {
    let mut name = Vec::with_capacity(24);
    name.extend_from_slice(tenant.as_uuid().as_bytes());
    name.extend_from_slice(&hour_start_micros.to_be_bytes());
    Uuid::new_v5(&STORAGE_HOURLY_NAMESPACE, &name)
}

/// Scheduled hourly storage metering and reconciliation worker.
pub struct StorageReconciler {
    /// Server state providing standalone storage, Postgres, and Scribe outbox.
    state: RegistryState,
    /// Cross-tenant operator pool for listing tenants and updating summaries.
    operator: OperatorPool,
}

impl StorageReconciler {
    /// Creates the reconciler for `state` using `operator`.
    #[must_use]
    pub const fn new(state: RegistryState, operator: OperatorPool) -> Self {
        Self { state, operator }
    }

    /// Runs [`Self::measure_unmeasured_budgets`] once, then [`Self::tick`]
    /// every [`INTERVAL`], until `shutdown`.
    pub async fn run(self, shutdown: CancellationToken) {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + INTERVAL, INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = self.measure_unmeasured_budgets() => {}
        }
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = ticks.tick() => {}
            }
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = self.tick() => {}
            }
        }
    }

    /// Records current capacity for each budgeted tenant that has no storage
    /// summary, so its `object_storage` budget is enforced from startup rather
    /// than from the first hourly tick.
    ///
    /// Emits no `storage_hourly` history and never replaces a summary. A
    /// tenant that fails is logged and left to the hourly tick.
    async fn measure_unmeasured_budgets(&self) {
        let mut after = None;
        loop {
            let page = match budget_measurement_page(&self.operator, after).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(%error, "storage reconciler could not list unmeasured budgets");
                    return;
                }
            };
            for tenant in page.unmeasured {
                if let Err(error) = self.measure_capacity(tenant).await {
                    tracing::warn!(%tenant, %error, "startup capacity measurement failed for tenant");
                }
            }
            if page.next.is_none() {
                return;
            }
            after = page.next;
        }
    }

    /// Measures `tenant`'s stored bytes now and inserts its first summary, with
    /// no reconciled hour because no history was reconciled.
    ///
    /// # Errors
    /// Returns a diagnostic string when storage listing or SQL fails.
    async fn measure_capacity(&self, tenant: DataTenantId) -> Result<(), String> {
        let now = Utc::now();
        let by_origin = self
            .state
            .storage
            .list_tenant_standalone_usage(tenant)
            .await
            .map_err(|error| error.to_string())?;
        let standalone_bytes = by_origin.values().map(|(bytes, _)| *bytes).sum();
        let (bifrost_bytes, _) = self.bifrost_file_bytes(tenant).await?;
        let summary = summary_row(tenant, standalone_bytes, bifrost_bytes, now, None);
        insert_tenant_storage_summary(&self.operator, &summary)
            .await
            .map_err(|error| error.to_string())
    }

    /// Reconciles every active non-system tenant for the most recently
    /// completed UTC hour (`[current_hour - 1h, current_hour)`), returning how
    /// many tenants succeeded.
    pub async fn tick(&self) -> usize {
        let tenants = match list_reconcilable_tenants(&self.operator).await {
            Ok(tenants) => tenants,
            Err(error) => {
                tracing::warn!(%error, "storage reconciler could not list tenants");
                return 0;
            }
        };
        let now = Utc::now();
        let current_hour = now.duration_trunc(TimeDelta::hours(1)).unwrap_or(now);
        let completed_hour = current_hour - TimeDelta::hours(1);
        let mut succeeded = 0;
        for tenant in tenants {
            match self.reconcile_tenant(tenant, completed_hour, now).await {
                Ok(()) => succeeded += 1,
                Err(error) => {
                    tracing::warn!(%tenant, %error, "storage reconciliation failed for tenant");
                }
            }
        }
        succeeded
    }

    /// Reconciles one `tenant` at `hour_start` (measured at `now`):
    /// lists standalone objects under `<tenant>/`, sums operational Bifrost
    /// file bytes from `vala.file_list`, emits `bifrost.system.storage_hourly`,
    /// and upserts `wyrd.tenant_storage_summary`.
    ///
    /// # Errors
    /// Returns a diagnostic string when storage listing, SQL, or Scribe fails.
    pub async fn reconcile_tenant(
        &self,
        tenant: DataTenantId,
        hour_start: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let mut by_origin: BTreeMap<ObjectOrigin, (u64, u64)> = self
            .state
            .storage
            .list_tenant_standalone_usage(tenant)
            .await
            .map_err(|error| error.to_string())?;

        let standalone_bytes: u64 = by_origin.values().map(|(bytes, _)| *bytes).sum();

        // Operational Bifrost physical bytes from vala.file_list (never billed
        // or counted toward object_storage capacity budgets).
        let (bifrost_bytes, bifrost_count) = self.bifrost_file_bytes(tenant).await?;
        if bifrost_bytes > 0 || bifrost_count > 0 {
            by_origin.insert(ObjectOrigin::BifrostData, (bifrost_bytes, bifrost_count));
        }

        let hour_end = hour_start + TimeDelta::hours(1);
        let completed = hour_end <= now;
        let reconciled_through = if completed { hour_end } else { hour_start };

        // Emit a complete replacement snapshot across all origins for
        // `hour_start` into `bifrost.system.storage_hourly`. Each pass uses a
        // fresh UUIDv7 batch id so multiple passes within the same hour (e.g.
        // after a pod restart or storage mutation) never hit Scribe's
        // BatchConflict; emitting every origin ensures disappeared origins
        // overwrite their prior charge with zero. Only completed intervals
        // (`hour_end <= now`) are marked `reconciled = true` and advance
        // `reconciled_through` to `hour_end`.
        let rows = encode_storage_hourly(hour_start, &by_origin, completed)?;
        let delivery_id = Uuid::now_v7();
        self.emit_storage_hourly(tenant, delivery_id, rows).await?;

        let summary = summary_row(
            tenant,
            standalone_bytes,
            bifrost_bytes,
            now,
            Some(reconciled_through),
        );
        upsert_tenant_storage_summary(&self.operator, &summary)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Operational Bifrost physical bytes and file count for `tenant` from
    /// `vala.file_list`.
    async fn bifrost_file_bytes(&self, tenant: DataTenantId) -> Result<(u64, u64), String> {
        let Some(vala_op) = self.state.postgres.operator_pool() else {
            return Ok((0, 0));
        };
        let (bytes, count): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(file_size), 0)::bigint, count(*)::bigint
               FROM vala.file_list
              WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(vala_op.pool())
        .await
        .map_err(|error| format!("read Bifrost file_list bytes: {error}"))?;
        Ok((
            u64::try_from(bytes).unwrap_or(0),
            u64::try_from(count).unwrap_or(0),
        ))
    }

    /// Emits `rows` into `bifrost.system.storage_hourly` through the process
    /// Scribe outbox and awaits Scribe's group-commit acknowledgement.
    async fn emit_storage_hourly(
        &self,
        tenant: DataTenantId,
        delivery_id: Uuid,
        rows: RecordBatch,
    ) -> Result<(), String> {
        let deadline = Instant::now() + SEND_BUDGET;
        let outbox = self.state.bifrost.scribe_outbox();
        let slot = outbox
            .reserve_until(1, deadline.into_std())
            .await
            .map_err(|full| {
                format!(
                    "storage_hourly outbox full ({}/{} {})",
                    full.admitted, full.limit, full.unit
                )
            })?;
        let (sender, acked) = oneshot::channel();
        slot.stage(
            tenant,
            ScribeWrite::StorageHourly {
                delivery: delivery_id,
                rows,
                acked: Mutex::new(Some(sender)),
            },
        );
        match tokio::time::timeout_at(deadline, acked).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err("storage_hourly acknowledgement channel dropped".to_owned()),
            Err(_) => Err("storage_hourly timed out awaiting Scribe acknowledgement".to_owned()),
        }
    }
}

/// `tenant`'s summary of bytes measured at `measured_at`, saturating at the
/// column's range.
fn summary_row(
    tenant: DataTenantId,
    standalone_bytes: u64,
    bifrost_bytes: u64,
    measured_at: DateTime<Utc>,
    reconciled_through: Option<DateTime<Utc>>,
) -> TenantStorageSummaryRow {
    let column = |bytes: u64| i64::try_from(bytes).unwrap_or(i64::MAX);
    TenantStorageSummaryRow {
        data_tenant_id: tenant.as_uuid(),
        standalone_bytes: column(standalone_bytes),
        bifrost_bytes: column(bifrost_bytes),
        stored_bytes: column(standalone_bytes.saturating_add(bifrost_bytes)),
        measured_at,
        reconciled_through,
    }
}

/// Encodes one reconciled hour into `bifrost.system.storage_hourly` rows.
///
/// Emits a complete replacement across every [`ObjectOrigin::ALL`] variant
/// (zero for any absent origin) so a subsequent pass after deletions replaces
/// disappeared origins' prior charges and empty tenants still record
/// reconciled-hour coverage.
fn encode_storage_hourly(
    hour_start: DateTime<Utc>,
    by_origin: &BTreeMap<ObjectOrigin, (u64, u64)>,
    reconciled: bool,
) -> Result<RecordBatch, String> {
    let entries: Vec<(ObjectOrigin, u64, u64)> = ObjectOrigin::ALL
        .into_iter()
        .map(|origin| {
            let (bytes, count) = by_origin.get(&origin).copied().unwrap_or((0, 0));
            (origin, bytes, count)
        })
        .collect();
    let hour_micros = hour_start.timestamp_micros();
    let byte_micros: Vec<i128> = entries
        .iter()
        .map(|(_, bytes, _)| i128::from(*bytes).saturating_mul(HOUR_MICROS))
        .collect();
    let columns: Vec<ArrayRef> = vec![
        Arc::new(
            TimestampMicrosecondArray::from_iter_values(entries.iter().map(|_| hour_micros))
                .with_timezone(wyrd_spec::vala::api::UTC_TIME_ZONE),
        ),
        Arc::new(StringArray::from_iter_values(
            entries.iter().map(|(origin, _, _)| origin.as_str()),
        )),
        Arc::new(Int64Array::from_iter_values(
            entries
                .iter()
                .map(|(_, bytes, _)| i64::try_from(*bytes).unwrap_or(i64::MAX)),
        )),
        Arc::new(
            Decimal128Array::from_iter_values(byte_micros)
                .with_precision_and_scale(38, 0)
                .map_err(|error| error.to_string())?,
        ),
        Arc::new(Int64Array::from_iter_values(
            entries
                .iter()
                .map(|(_, _, count)| i64::try_from(*count).unwrap_or(i64::MAX)),
        )),
        Arc::new(BooleanArray::from_iter(
            entries.iter().map(|_| Some(reconciled)),
        )),
    ];
    RecordBatch::try_new(
        Arc::new(Schema::new(StorageHourlyTable::arrow_fields())),
        columns,
    )
    .map_err(|error| error.to_string())
}
