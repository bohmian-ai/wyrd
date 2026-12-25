//! Hourly storage-time metering and current capacity.
//!
//! [`StorageReconciler`] is the sole writer of `wyrd.tenant_storage_summary`
//! and `bifrost.system.storage_hourly`, and keeps two measures apart:
//! - Storage time comes only from recorded effects. Each closed UTC hour
//!   that every registered producer covers is integrated from the previous
//!   hour's balance and the effects inside it, then published whole. An hour
//!   nobody can prove is never published as proven, and a listing never
//!   fills it in: after a gap a complete listing sets a new baseline, and
//!   metering resumes at the next hour.
//! - Current capacity (`<tenant_uuid>/{cards,evidence,rum}/...`) is listed
//!   from object storage each pass, so budgets heal within the hour from any
//!   effect whose record was lost.
//!
//! Bifrost physical files (`tenants/<tenant_uuid>/...`) are summed from
//! `vala.file_list` for operational visibility only, never counted toward
//! standalone charges or `object_storage` budgets.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::{
    ArrayRef, AsArray as _, BooleanArray, Decimal128Array, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow::datatypes::{Decimal128Type, Int64Type, Schema, TimestampMicrosecondType};
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::storage::ObjectsTable;
use bifrost_oracle::tables::{DomainTable as _, StorageHourlyTable};
use chrono::{DateTime, DurationRound as _, TimeDelta, Utc};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::principal::PrincipalId;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_spec::DataTenantId;
use wyrd_spec::error::WyrdError;
use wyrd_spec::storage::{ObjectOrigin, ObjectState};
use wyrd_sql::OperatorPool;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::storage::admin::coverage::{self, StorageCoverageRow};
use wyrd_sql::queries::tenant_policies::{
    TenantStorageSummaryRow, budget_measurement_page, insert_tenant_storage_summary,
    list_reconcilable_tenants, upsert_tenant_storage_summary,
};
use wyrd_storage::ObjectAcks;

use crate::state::RegistryState;
use crate::storage::inventory::{ObjectInventory, at_micros, cell, instant, malformed};
use crate::storage::lifetimes::{Balance, Effect, HOUR, ORDER_BOUND, OriginHour, StorageHours};
use wyrd_server_outbox::ScribeWrite;

/// How long after each UTC hour closes its storage is metered, so every
/// producer has covered the boundary.
const CLOSE_DELAY: TimeDelta = TimeDelta::seconds(60);

/// Longest a producer may stay silent before its server counts as lost.
const SILENCE: Duration = Duration::from_secs(600);

/// Most hours one pass integrates; a longer backlog continues next pass.
const MAX_HOURS: i32 = 24 * 7;

/// How far behind the last pass a late fact's arrival is looked for. Scribe
/// stamps an arrival before the row is readable, so the window overlaps.
const ARRIVAL_LAG: TimeDelta = TimeDelta::minutes(10);

/// Longest one Scribe emission waits for acknowledgement.
const SEND_BUDGET: Duration = Duration::from_secs(30);

/// Baseline corrections staged before waiting for their acknowledgements.
const CORRECTION_CHUNK: usize = 256;

/// Namespace UUID for deterministic `bifrost.system.storage_hourly` batch ids.
const STORAGE_HOURLY_NAMESPACE: Uuid = Uuid::from_u128(0x019a_7c2e_4f81_7b00_9c3d_6e2a_1f84_0b52);

/// Deterministic batch id of `tenant`'s publication `revision`, so a retry
/// after a lost acknowledgement is the same delivery.
fn publication_id(tenant: DataTenantId, revision: i64) -> Uuid {
    let mut name = Vec::with_capacity(24);
    name.extend_from_slice(tenant.as_uuid().as_bytes());
    name.extend_from_slice(&revision.to_be_bytes());
    Uuid::new_v5(&STORAGE_HOURLY_NAMESPACE, &name)
}

/// The UTC hour `at` falls in.
fn floor_hour(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(HOUR).unwrap_or(at)
}

/// One published hour: each origin's measure, and whether it is proven.
type PublishedHour = (BTreeMap<ObjectOrigin, OriginHour>, bool);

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
    /// [`CLOSE_DELAY`] after each UTC hour closes, until `shutdown`.
    pub async fn run(self, shutdown: CancellationToken) {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = self.measure_unmeasured_budgets() => {}
        }
        loop {
            let now = Utc::now();
            let next = floor_hour(now - CLOSE_DELAY) + HOUR + CLOSE_DELAY;
            let pass = async {
                tokio::time::sleep((next - now).to_std().unwrap_or_default()).await;
                self.tick().await
            };
            if shutdown.run_until_cancelled(pass).await.is_none() {
                return;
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
        let summary = self.measure(tenant).await?;
        insert_tenant_storage_summary(&self.operator, &summary)
            .await
            .map_err(|error| error.to_string())
    }

    /// Meters every closed, covered hour of every active non-system tenant
    /// and refreshes its capacity, returning how many tenants succeeded.
    ///
    /// Producers silent past [`SILENCE`] are declared lost first, so their
    /// gap is recorded before any hour beyond it is considered. Every API
    /// replica runs the pass; the coverage row's revision lets only one of
    /// them publish a given hour.
    pub async fn tick(&self) -> usize {
        match coverage::expire_storage_producers(&self.operator, SILENCE).await {
            Ok(0) => {}
            Ok(tenants) => tracing::warn!(tenants, "a storage producer was lost"),
            Err(error) => {
                tracing::warn!(%error, "storage reconciler could not expire producers");
                return 0;
            }
        }
        let tenants = match list_reconcilable_tenants(&self.operator).await {
            Ok(tenants) => tenants,
            Err(error) => {
                tracing::warn!(%error, "storage reconciler could not list tenants");
                return 0;
            }
        };
        let mut succeeded = 0;
        for tenant in tenants {
            match self.reconcile_tenant(tenant).await {
                Ok(()) => succeeded += 1,
                Err(error) => {
                    tracing::warn!(%tenant, %error, "storage reconciliation failed for tenant");
                }
            }
        }
        succeeded
    }

    /// Meters `tenant`'s due hours, then lists its current capacity and
    /// upserts `wyrd.tenant_storage_summary` with both.
    ///
    /// Capacity is refreshed even when metering fails, since budgets depend
    /// only on it. A pass that loses to a newer one changes neither.
    ///
    /// # Errors
    /// Returns a diagnostic string when metering, storage listing, or SQL
    /// fails.
    pub async fn reconcile_tenant(&self, tenant: DataTenantId) -> Result<(), String> {
        let metered = self.meter(tenant).await;
        let summary = self.measure(tenant).await?;
        upsert_tenant_storage_summary(&self.operator, &summary)
            .await
            .map_err(|error| error.to_string())?;
        metered
    }

    /// `tenant`'s stored bytes as listed now, stamped with PostgreSQL's clock
    /// from before the listing, so a summary is never newer than what it
    /// counted and two servers' summaries compare on one clock.
    ///
    /// # Errors
    /// Returns a diagnostic string when storage listing or SQL fails.
    async fn measure(&self, tenant: DataTenantId) -> Result<TenantStorageSummaryRow, String> {
        let measured_at = self.coverage(tenant).await?.read_at;
        let by_origin = self
            .state
            .storage
            .list_tenant_standalone_usage(tenant)
            .await
            .map_err(|error| error.to_string())?;
        let standalone: u64 = by_origin.values().map(|(bytes, _)| *bytes).sum();
        let (bifrost, _) = self.bifrost_file_bytes(tenant).await?;
        let column = |bytes: u64| i64::try_from(bytes).unwrap_or(i64::MAX);
        Ok(TenantStorageSummaryRow {
            data_tenant_id: tenant.as_uuid(),
            standalone_bytes: column(standalone),
            bifrost_bytes: column(bifrost),
            stored_bytes: column(standalone.saturating_add(bifrost)),
            measured_at,
        })
    }

    /// `tenant`'s coverage row.
    ///
    /// # Errors
    /// Returns a diagnostic string when SQL fails.
    async fn coverage(&self, tenant: DataTenantId) -> Result<StorageCoverageRow, String> {
        coverage::storage_coverage(&self.operator, tenant.as_uuid())
            .await
            .map_err(|error| error.to_string())
    }

    /// Publishes every hour of `tenant` that became provable, then starts a
    /// new baseline when its coverage has ended.
    ///
    /// Hours advance to the last whole hour every producer covers and no gap
    /// cuts short. A fact that arrived late reopens the hours from its own
    /// on; they are integrated again and republished only when they differ.
    /// Once a gap ends the interval, the closed hours past it are published
    /// as unproven, so a slower reducer's older revision cannot fill them.
    ///
    /// # Errors
    /// Returns a diagnostic string when a read, the publication, or SQL
    /// fails; the hours stay due.
    async fn meter(&self, tenant: DataTenantId) -> Result<(), String> {
        let row = self.coverage(tenant).await?;
        let Some(frontier) = row.frontier else {
            return Err("no storage producer is registered".to_owned());
        };
        let reads = StorageReads::resolve(&self.state, tenant).await?;
        let mut standing = Standing {
            revision: row.revision,
            gap: row.uncertain_from,
        };
        let limit = floor_hour(row.uncertain_from.map_or(frontier, |gap| gap.min(frontier)));
        if let (Some(covered_from), Some(verified), Some(seen)) = (
            row.covered_from,
            row.verified_through,
            row.facts_seen_through,
        ) {
            // The hour before the baseline is included, because its later
            // part decides the opening balance.
            let late = reads
                .inventory()
                .earliest_late_effect(tenant, seen - ARRIVAL_LAG, covered_from - HOUR, verified)
                .await
                .map_err(|error| error.to_string())?;
            let from = late
                .map_or(verified, |late| floor_hour(late).min(verified))
                .min(limit)
                .max(covered_from);
            let until = limit.max(from).min(from + HOUR * MAX_HOURS);
            let gap = row.uncertain_from.is_some_and(|gap| gap <= frontier);
            let end = if limit > until {
                until
            } else if gap {
                floor_hour(frontier).max(verified)
            } else {
                until.max(verified)
            };
            if end > from {
                let due = DueHours {
                    covered_from,
                    from,
                    until,
                    end,
                };
                let Some(committed) = self.publish_hours(tenant, &reads, &row, due).await? else {
                    return Ok(());
                };
                standing = committed;
            }
            if limit > until || !gap {
                return Ok(());
            }
        }
        self.begin_baseline(tenant, &reads, standing).await
    }

    /// Integrates `tenant`'s `due` hours and publishes them as one revision,
    /// starting at the first that differs from what is published. Returns what
    /// its result stands at, or `None` when a newer revision took over.
    ///
    /// The revision is claimed before the rows are sent and committed after
    /// Scribe accepts them, so a stale reducer moves nothing forward and an
    /// interrupted one is replaced whole by the next revision. An hour that
    /// was withdrawn is therefore sent again even when it reads the same,
    /// because the revision that withdrew it may still be on its way.
    ///
    /// # Errors
    /// Returns a diagnostic string when a read, the publication, or SQL
    /// fails.
    async fn publish_hours(
        &self,
        tenant: DataTenantId,
        reads: &StorageReads<'_>,
        row: &StorageCoverageRow,
        mut due: DueHours,
    ) -> Result<Option<Standing>, String> {
        let hours = loop {
            let hours = reads
                .integrate(tenant, &due)
                .await
                .map_err(|error| format!("integrate storage hours: {error}"))?;
            match hours.ambiguous_from {
                // The conflict reaches into hours published before its second
                // effect was recorded, so those are withdrawn too.
                Some(at) if at < due.from && due.from > due.covered_from => {
                    due.from = floor_hour(at).max(due.covered_from);
                }
                _ => break hours,
            }
        };
        let proven_until = hours
            .ambiguous_from
            .map_or(due.until, |at| floor_hour(at).min(due.until))
            .max(due.from);
        if let Some(at) = hours.ambiguous_from {
            tracing::warn!(%tenant, %at, "storage effects have no provable order");
        }
        let published = reads
            .published(tenant, due.from, due.end)
            .await
            .map_err(|error| error.to_string())?;
        let mut integrated = hours.hours.into_iter();
        let mut start = due.from;
        let mut measured = Vec::new();
        while start < due.end {
            let hour = match integrated.next() {
                Some(hour) if start < proven_until => (hour, true),
                _ => (BTreeMap::new(), false),
            };
            let settled = row
                .verified_through
                .is_some_and(|verified| start < verified)
                || !hour.1;
            if !(measured.is_empty() && settled && published.get(&start) == Some(&hour)) {
                measured.push((start, hour));
            }
            start += HOUR;
        }
        let mut revision = row.revision;
        if let Some((first, _)) = measured.first() {
            let claimed = coverage::claim_storage_revision(
                &self.operator,
                tenant.as_uuid(),
                row.revision,
                *first,
            )
            .await
            .map_err(|error| error.to_string())?;
            let Some(claimed) = claimed else {
                return Ok(None);
            };
            revision = claimed;
            let bifrost = self.bifrost_file_bytes(tenant).await?;
            let rows = encode_storage_hourly(&measured, bifrost, revision)?;
            self.emit_storage_hourly(tenant, publication_id(tenant, revision), rows)
                .await?;
        }
        let committed = coverage::commit_storage_hours(
            &self.operator,
            tenant.as_uuid(),
            revision,
            proven_until,
            row.read_at,
            hours.ambiguous_from,
        )
        .await
        .map_err(|error| error.to_string())?;
        let gap = row.uncertain_from.into_iter().chain(hours.ambiguous_from);
        Ok(committed.then_some(Standing {
            revision,
            gap: gap.min(),
        }))
    }

    /// Starts a new proven interval for `tenant` at the next hour.
    ///
    /// A complete listing taken now corrects the inventory: a listed object
    /// it lacks, or lists at another size, is recorded as observed now, and
    /// one it still holds is recorded deleted now. An object whose last
    /// effects have no provable order is recorded as listed either way, which
    /// settles it. Objects with an effect since the listing began are left to
    /// that effect, and a file whose upload never completed is not storage.
    /// Nothing before the new interval is ever charged, so an observation's
    /// true start is irrelevant.
    ///
    /// Only the coverage row the caller's hours are `standing` at may start the
    /// interval. Another reducer's leaves the gap to it, and one a producer has
    /// widened since still holds hours no revision withdrew, so the next pass
    /// withdraws them first.
    ///
    /// # Errors
    /// Returns a diagnostic string when the listing, the inventory, or SQL
    /// fails, an object may still be stored on a backend this server cannot
    /// list, or a correction is not acknowledged; the gap stays open.
    async fn begin_baseline(
        &self,
        tenant: DataTenantId,
        reads: &StorageReads<'_>,
        standing: Standing,
    ) -> Result<(), String> {
        let row = self.coverage(tenant).await?;
        let found = Standing {
            revision: row.revision,
            gap: row.uncertain_from,
        };
        if found != standing {
            return Ok(());
        }
        let observed_at = row.read_at;
        // ponytail: holds every object of the tenant in memory; merge two
        // ordered streams once a tenant's object count makes that matter.
        let mut listed = self
            .state
            .storage
            .list_tenant_standalone_objects(tenant)
            .await
            .map_err(|error| error.to_string())?;
        let mut known = reads
            .inventory()
            .latest_effects(tenant, observed_at + HOUR, observed_at + HOUR, None)
            .await
            .map_err(|error| error.to_string())?;
        let mut corrections = Vec::new();
        Effect::sort(&mut known);
        for object in known.chunk_by(|a, b| a.object() == b.object()) {
            let Some(last) = object.last() else {
                continue;
            };
            let unordered = Effect::first_unordered(object, object.len() - 1).is_some();
            if last.backend != self.state.storage.backend() {
                if unordered || last.state == ObjectState::Completed {
                    return Err(format!("objects remain on the {} backend", last.backend));
                }
                continue;
            }
            let found = listed.remove(&last.path).map(|(_, size)| size);
            // Another server's clock may trail the listing's start.
            if last.recorded_at >= observed_at - TimeDelta::seconds(5) {
                continue;
            }
            let recorded = (last.state == ObjectState::Completed)
                .then(|| u64::try_from(last.size_bytes).unwrap_or(0));
            if unordered || found != recorded {
                corrections.push((last.path.clone(), found));
            }
        }
        let unrecorded: Vec<String> = listed.keys().cloned().collect();
        for chunk in unrecorded.chunks(CORRECTION_CHUNK) {
            let unfinished =
                coverage::unfinished_upload_paths(&self.operator, tenant.as_uuid(), chunk)
                    .await
                    .map_err(|error| error.to_string())?;
            for path in unfinished {
                listed.remove(&path);
            }
        }
        corrections.extend(
            listed
                .into_iter()
                .map(|(path, (_, size))| (path, Some(size))),
        );
        if !corrections.is_empty() {
            tracing::info!(%tenant, corrections = corrections.len(), "storage baseline corrected the inventory");
        }
        for chunk in corrections.chunks(CORRECTION_CHUNK) {
            let mut acks = ObjectAcks::default();
            for (path, size) in chunk {
                let state = size.map_or(ObjectState::Deleted, |_| ObjectState::Completed);
                acks.push(
                    self.state
                        .storage
                        .record_observed(path, state, size.unwrap_or(0), observed_at)
                        .map_err(|error| error.to_string())?,
                );
            }
            acks.wait(SEND_BUDGET)
                .await
                .map_err(|error| error.to_string())?;
        }
        let begun = coverage::begin_storage_coverage(
            &self.operator,
            tenant.as_uuid(),
            &row,
            floor_hour(observed_at) + HOUR,
        )
        .await
        .map_err(|error| error.to_string())?;
        if !begun {
            tracing::info!(%tenant, "a newer storage gap superseded this baseline");
        }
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

    /// Sends `rows` to `bifrost.system.storage_hourly` through the process
    /// Scribe outbox and waits until Scribe accepts them.
    ///
    /// A send whose acknowledgement does not arrive in time is repeated once
    /// under the same `delivery`, which Scribe absorbs if the first landed.
    ///
    /// # Errors
    /// Returns a diagnostic string when the outbox is full, Scribe refuses
    /// the rows, or neither send is acknowledged; the outcome is then unknown
    /// and the next revision replaces the rows.
    async fn emit_storage_hourly(
        &self,
        tenant: DataTenantId,
        delivery: Uuid,
        rows: RecordBatch,
    ) -> Result<(), String> {
        let outbox = self.state.bifrost.scribe_outbox();
        for _ in 0..2 {
            let deadline = Instant::now() + SEND_BUDGET;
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
                    delivery,
                    rows: rows.clone(),
                    acked: Mutex::new(Some(sender)),
                },
            );
            match tokio::time::timeout_at(deadline, acked).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(_)) => return Err("Scribe refused the storage hours".to_owned()),
                Err(_) => {}
            }
        }
        Err("storage hours were not acknowledged".to_owned())
    }
}

/// The coverage one pass settled: the revision its hours stand at, and the gap
/// they are withdrawn from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Standing {
    /// The latest revision claimed.
    revision: i64,
    /// First instant that cannot be proven.
    gap: Option<DateTime<Utc>>,
}

/// The hours one publication covers: integrated up to `until`, then stated as
/// unproven up to `end`.
struct DueHours {
    /// Start of the proven interval, whose opening balance comes from the
    /// inventory rather than an hour before.
    covered_from: DateTime<Utc>,
    /// Start of the first hour.
    from: DateTime<Utc>,
    /// Exclusive end of the hours that can be proven, at least `from`.
    until: DateTime<Utc>,
    /// Exclusive end of the last hour, at least `until`.
    end: DateTime<Utc>,
}

/// One tenant's reads of its inventory and published hours, under one SYSTEM
/// authority granted both tables.
struct StorageReads<'s> {
    /// The server whose query plane the reads use.
    state: &'s RegistryState,
    /// The resolved authority.
    authority: SystemReadAuthority,
}

impl<'s> StorageReads<'s> {
    /// Resolves `tenant`'s SYSTEM authority over both tables.
    ///
    /// # Errors
    /// Returns a diagnostic string when the principal or a table cannot be
    /// read.
    async fn resolve(state: &'s RegistryState, tenant: DataTenantId) -> Result<Self, String> {
        let mut conn = state
            .registry_tenant_conn(tenant)
            .await
            .map_err(|error| error.to_string())?;
        let system = system_principal_id(&mut conn)
            .await
            .map_err(|error| error.to_string())?
            .map(PrincipalId::new);
        conn.commit().await.map_err(|error| error.to_string())?;
        let tables = [
            TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME),
            TableRef::new(BifrostNamespace::Audit, StorageHourlyTable::NAME),
        ];
        let authority =
            SystemReadAuthority::resolve(&state.bifrost, &state.postgres, tenant, system, &tables)
                .await
                .map_err(|error| error.to_string())?;
        Ok(Self { state, authority })
    }

    /// The object inventory under this authority.
    fn inventory(&self) -> ObjectInventory<'s> {
        ObjectInventory::new(self.state).reading_with(self.authority.for_statement())
    }

    /// Integrates `due`'s provable hours from their opening balance: the
    /// inventory's at a baseline, else the closing balance of the hour before.
    ///
    /// # Errors
    /// Returns a diagnostic string when a read fails, the hour before is not
    /// published as proven, or the effects do not fit the balance.
    async fn integrate(
        &self,
        tenant: DataTenantId,
        due: &DueHours,
    ) -> Result<StorageHours, String> {
        let count = usize::try_from((due.until - due.from).num_hours()).unwrap_or(0);
        if count == 0 {
            return StorageHours::integrate(due.from, 0, None, Vec::new());
        }
        let opens = due.from == due.covered_from;
        let inventory = self.inventory();
        let mut effects = inventory
            .effects(tenant, due.from, due.until)
            .await
            .map_err(|error| error.to_string())?;
        let changed: Vec<String> = effects
            .iter()
            .map(|effect| effect.path.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        // An effect confirmed before these hours may have been applied after
        // one of theirs that was already issued.
        let issued = effects.iter().map(|effect| effect.began_at).min();
        let since = issued.map_or(due.from, |issued| issued - ORDER_BOUND);
        let paths = (!opens).then_some(changed.as_slice());
        let held = inventory
            .latest_effects(tenant, due.from, since, paths)
            .await
            .map_err(|error| error.to_string())?;
        effects.extend(held);
        let opening = if opens {
            None
        } else {
            let before = due.from - HOUR;
            let (hour, proven) = self
                .published(tenant, before, due.from)
                .await
                .map_err(|error| error.to_string())?
                .remove(&before)
                .ok_or("the hour before is not published")?;
            if !proven {
                return Err("the hour before is not proven".to_owned());
            }
            let closing = hour.into_iter();
            Some(
                closing
                    .map(|(origin, hour)| (origin, hour.closing))
                    .collect(),
            )
        };
        StorageHours::integrate(due.from, count, opening, effects)
    }

    /// The standalone measures of `tenant`'s hours in `[from, to)` as last
    /// published. An hour [`StorageHourlyTable::latest_hours_sql`] does not
    /// call whole is absent, so it is published again.
    ///
    /// # Errors
    /// Returns the query's own error, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a row is malformed.
    async fn published(
        &self,
        tenant: DataTenantId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<BTreeMap<DateTime<Utc>, PublishedHour>, WyrdError> {
        if from >= to {
            return Ok(BTreeMap::new());
        }
        let sql = format!(
            "{} SELECT hour_start, reconciled, origins, end_of_hour_bytes, object_counts, \
             byte_microseconds FROM hours",
            StorageHourlyTable::latest_hours_sql()
        );
        let batches = self
            .inventory()
            .query(tenant, sql, vec![instant(from), instant(to)])
            .await?;
        let mut hours = BTreeMap::new();
        for batch in &batches {
            let list = |name: &'static str| {
                batch
                    .column_by_name(name)
                    .and_then(|column| column.as_list_opt::<i32>())
                    .ok_or_else(|| malformed(name))
            };
            let (origins, bytes) = (list("origins")?, list("end_of_hour_bytes")?);
            let (objects, time) = (list("object_counts")?, list("byte_microseconds")?);
            let reconciled = batch
                .column_by_name("reconciled")
                .and_then(|column| column.as_boolean_opt())
                .ok_or_else(|| malformed("reconciled"))?;
            for row in 0..batch.num_rows() {
                let start = at_micros(cell::<TimestampMicrosecondType>(batch, "hour_start", row)?)?;
                let (origins, time) = (origins.value(row), time.value(row));
                let (bytes, objects) = (bytes.value(row), objects.value(row));
                let count = |list: &'static str, values: &ArrayRef| {
                    values
                        .as_primitive_opt::<Int64Type>()
                        .map(|values| values.values().clone())
                        .ok_or_else(|| malformed(list))
                };
                let time = time
                    .as_primitive_opt::<Decimal128Type>()
                    .ok_or_else(|| malformed("byte_microseconds"))?;
                let mut measures = origins
                    .as_string_opt::<i32>()
                    .ok_or_else(|| malformed("origins"))?
                    .iter()
                    .zip(count("end_of_hour_bytes", &bytes)?.iter())
                    .zip(count("object_counts", &objects)?.iter())
                    .zip(time.values())
                    .map(|(((origin, &bytes), &objects), &byte_microseconds)| {
                        let origin = origin
                            .and_then(ObjectOrigin::parse)
                            .ok_or_else(|| malformed("origin"))?;
                        let measure = OriginHour {
                            closing: Balance { bytes, objects },
                            byte_microseconds,
                        };
                        Ok((origin, measure))
                    })
                    .collect::<Result<BTreeMap<_, _>, WyrdError>>()?;
                measures
                    .retain(|origin, hour| !origin.is_bifrost() && *hour != OriginHour::default());
                hours.insert(start, (measures, reconciled.value(row)));
            }
        }
        Ok(hours)
    }
}

/// Encodes `hours` as one complete publication of `revision`: a row for
/// every [`ObjectOrigin::ALL`] variant of each hour, zeros included, so an
/// origin that emptied replaces its earlier charge and an idle hour still
/// records its coverage. `bifrost` is the Bifrost file size and count sampled
/// now, which accrues no byte time.
///
/// # Errors
/// Returns a diagnostic string when a value does not fit its column.
fn encode_storage_hourly(
    hours: &[(DateTime<Utc>, PublishedHour)],
    bifrost: (u64, u64),
    revision: i64,
) -> Result<RecordBatch, String> {
    let sampled = OriginHour {
        closing: Balance {
            bytes: i64::try_from(bifrost.0).unwrap_or(i64::MAX),
            objects: i64::try_from(bifrost.1).unwrap_or(i64::MAX),
        },
        byte_microseconds: 0,
    };
    let rows: Vec<(i64, ObjectOrigin, OriginHour, bool)> = hours
        .iter()
        .flat_map(|(start, (measures, proven))| {
            ObjectOrigin::ALL.into_iter().map(move |origin| {
                let measure = if origin == ObjectOrigin::BifrostData {
                    sampled
                } else {
                    measures.get(&origin).copied().unwrap_or_default()
                };
                (start.timestamp_micros(), origin, measure, *proven)
            })
        })
        .collect();
    let int64 = |value: fn(&OriginHour) -> i64| -> ArrayRef {
        Arc::new(Int64Array::from_iter_values(
            rows.iter().map(|row| value(&row.2)),
        ))
    };
    let columns: Vec<ArrayRef> = vec![
        Arc::new(
            TimestampMicrosecondArray::from_iter_values(rows.iter().map(|row| row.0))
                .with_timezone(wyrd_spec::vala::api::UTC_TIME_ZONE),
        ),
        Arc::new(StringArray::from_iter_values(
            rows.iter().map(|row| row.1.as_str()),
        )),
        int64(|hour| hour.closing.bytes),
        Arc::new(
            Decimal128Array::from_iter_values(rows.iter().map(|row| row.2.byte_microseconds))
                .with_precision_and_scale(38, 0)
                .map_err(|error| error.to_string())?,
        ),
        int64(|hour| hour.closing.objects),
        Arc::new(BooleanArray::from_iter(rows.iter().map(|row| Some(row.3)))),
        Arc::new(Int64Array::from_iter_values(rows.iter().map(|_| revision))),
    ];
    RecordBatch::try_new(
        Arc::new(Schema::new(StorageHourlyTable::arrow_fields())),
        columns,
    )
    .map_err(|error| error.to_string())
}
