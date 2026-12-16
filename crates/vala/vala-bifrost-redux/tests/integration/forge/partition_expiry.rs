//! Tier-2 coverage for background partition expiry.
//!
//! A tenant stores a horizon for one of its tables, the elected leader's
//! production maintenance pass removes the files of complete UTC partitions
//! older than the cutoff from the live snapshot in one metadata-only commit,
//! and every other partition, table and tenant is untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{Int64Array, TimestampMicrosecondArray};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, DurationRound as _, TimeDelta, Utc};
use iceberg::spec::{DataContentType, Literal, Operation, PrimitiveLiteral};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_bifrost_redux::catalog::TenantTableBinding;
use vala_bifrost_redux::forge::{ForgeClock, ForgeObjectStore, ForgeWorker, ForgeWorkerConfig};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_sql::queries::table_expiration;
use vala_sql::row_types::forge_tasks::{
    FORGE_TASK_PAYLOAD_VERSION, ForgeTaskEstimates, ForgeTaskPlan, ForgeTaskStrategy,
    ForgeTaskTableIdentity, NewForgeTask,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{PartitionFieldWire, PartitionTransformWire};
use wyrd_spec::vala::expiration::ExpirationHorizon;

use super::snapshot_expiration::seed_running_task;
use super::support::{
    CountingObjectStore, FixtureLayout, PromotionIntegrationFixture, SupervisedPromotion,
    ingress_schema, set_table_properties, value_fields,
};

/// One live data file's partition: spec id, time transform value, and the
/// identity dimension when the spec carries one.
type LivePartition = (i32, i32, Option<i64>);

/// A dataset layout partitioned by `time` and then by `dimensions`.
fn dataset(time: PartitionTransformWire, dimensions: Vec<PartitionFieldWire>) -> FixtureLayout {
    FixtureLayout {
        namespace: BifrostNamespace::Datasets,
        time,
        dimensions,
    }
}

/// One batch whose every row carries `value`, at the given instants.
///
/// A single value keeps an identity-partitioned batch in one partition, so
/// every batch seals exactly one object.
fn batch(value: i64, times: &[DateTime<Utc>]) -> RecordBatch {
    RecordBatch::try_new(
        ingress_schema(),
        vec![
            Arc::new(Int64Array::from(vec![value; times.len()])),
            Arc::new(
                TimestampMicrosecondArray::from(
                    times
                        .iter()
                        .map(DateTime::timestamp_micros)
                        .collect::<Vec<_>>(),
                )
                .with_timezone("UTC"),
            ),
        ],
    )
    .expect("fixture batch")
}

/// Noon of the day `days` before today, UTC.
fn noon_days_ago(days: i64) -> DateTime<Utc> {
    (Utc::now().date_naive() - TimeDelta::days(days))
        .and_hms_opt(12, 0, 0)
        .expect("noon")
        .and_utc()
}

/// Days since the epoch of the UTC day `days` before today.
fn day_value(days: i64) -> i32 {
    i32::try_from(
        (Utc::now().date_naive() - TimeDelta::days(days))
            .signed_duration_since(chrono::NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch"))
            .num_days(),
    )
    .expect("day fits i32")
}

/// Hours since the epoch of the UTC hour containing `at`.
fn hour_value(at: DateTime<Utc>) -> i32 {
    i32::try_from(at.timestamp().div_euclid(3_600)).expect("hour fits i32")
}

/// Reads every live data file of `binding`'s current snapshot, keyed by its
/// catalog path.
///
/// # Panics
///
/// Panics when the table, manifest list or a manifest cannot be read, or a
/// live file is not a data file.
async fn live_files(
    fixture: &PromotionIntegrationFixture,
    binding: &TenantTableBinding,
) -> BTreeMap<String, LivePartition> {
    let table = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&binding.table_ident())
        .await
        .expect("table load");
    let mut files = BTreeMap::new();
    let Some(snapshot) = table.metadata().current_snapshot() else {
        return files;
    };
    let manifests = table
        .manifest_list_reader(snapshot)
        .load()
        .await
        .expect("manifest list");
    for manifest_file in manifests.entries() {
        let manifest = manifest_file
            .load_manifest(table.file_io())
            .await
            .expect("manifest");
        for entry in manifest.entries().iter().filter(|entry| entry.is_alive()) {
            let file = entry.data_file();
            assert_eq!(file.content_type(), DataContentType::Data, "no delete file");
            let int = |index: usize| match file.partition().fields().get(index) {
                Some(Some(Literal::Primitive(PrimitiveLiteral::Int(value)))) => {
                    Some(i64::from(*value))
                }
                Some(Some(Literal::Primitive(PrimitiveLiteral::Long(value)))) => Some(*value),
                _ => None,
            };
            let time = i32::try_from(int(0).expect("time partition")).expect("time fits i32");
            files.insert(
                file.file_path().to_owned(),
                (file.partition_spec_id(), time, int(1)),
            );
        }
    }
    files
}

/// Reads every live data file's partition in `binding`'s current snapshot.
///
/// # Panics
///
/// Panics as [`live_files`] does.
async fn live_partitions(
    fixture: &PromotionIntegrationFixture,
    binding: &TenantTableBinding,
) -> BTreeSet<LivePartition> {
    live_files(fixture, binding).await.into_values().collect()
}

/// Stores `horizon` as `tenant`'s policy for `binding` through the policy owner.
///
/// # Panics
///
/// Panics when the write fails or the table is not registered.
async fn store_policy(
    fixture: &PromotionIntegrationFixture,
    tenant: DataTenantId,
    binding: &TenantTableBinding,
    horizon: ExpirationHorizon,
) {
    let mut conn = fixture
        .vala
        .tenant_conn(tenant)
        .await
        .expect("tenant connection");
    table_expiration::put(&mut conn, &binding.table_ref.fqn(), Some(horizon))
        .await
        .expect("policy write")
        .expect("registered table");
    conn.commit().await.expect("policy commit");
}

/// Starts the production supervisor with compaction off, so the live files
/// are exactly the promoted Scribe objects, and promotes every sealed file.
///
/// # Panics
///
/// Panics when a fixture dependency or promotion fails.
async fn supervise(
    fixture: &PromotionIntegrationFixture,
    clock: ForgeClock,
) -> SupervisedPromotion {
    set_table_properties(
        &fixture.catalog,
        &fixture.binding,
        &[("wyrd.forge.enable-compaction", "false")],
    )
    .await;
    let store = CountingObjectStore::new(&fixture.storage);
    let mut supervised = SupervisedPromotion::start(
        fixture,
        fixture.catalog.iceberg_catalog(),
        store as Arc<dyn ForgeObjectStore>,
        clock,
    );
    supervised.run_one_success().await;
    supervised
}

/// Reads the head snapshot's operation and summary counters of `binding`.
///
/// # Panics
///
/// Panics when the table has no head.
async fn head(
    fixture: &PromotionIntegrationFixture,
    binding: &TenantTableBinding,
) -> (Operation, std::collections::HashMap<String, String>) {
    let table = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&binding.table_ident())
        .await
        .expect("table load");
    let snapshot = table.metadata().current_snapshot().expect("head");
    (
        snapshot.summary().operation.clone(),
        snapshot.summary().additional_properties.clone(),
    )
}

/// Daily partitions, a retained spec version with an identity dimension and
/// a second tenant's same-named table.
///
/// With no policy a pass removes nothing. With a three-day horizon the pass
/// removes exactly the complete days that ended before the cutoff, under
/// both spec versions, in one `overwrite` snapshot that adds no data file and
/// no delete file. The day the cutoff falls inside stays, as do newer days
/// and every partition of the other tenant's table.
///
/// # Panics
///
/// Panics when a fixture step fails or the live partitions differ.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn daily_expiry_removes_only_complete_partitions_before_the_cutoff() {
    let layout = dataset(PartitionTransformWire::Day, Vec::new());
    let batches = (1..=6)
        .map(|days| batch(days, &[noon_days_ago(days)]))
        .collect::<Vec<_>>();
    let fixture = PromotionIntegrationFixture::start_with_layout(
        layout.clone(),
        "events",
        value_fields(),
        &batches,
    )
    .await;
    let (clock, _control) = ForgeClock::manual(Utc::now());
    let mut supervised = supervise(&fixture, clock).await;

    // A second spec version adds an identity dimension; files sealed after it
    // are partitioned by day and value.
    fixture.commit_identity_partition("value").await;
    fixture
        .seal(&[
            batch(50, &[noon_days_ago(5)]),
            batch(20, &[noon_days_ago(2)]),
        ])
        .await;
    supervised.restart_worker();
    supervised.run_one_success().await;

    let other = fixture.seed_tenant("expiry-other-tenant").await;
    let other_binding = fixture
        .register_and_seal_layout_for(other, &layout, "events", &[batch(9, &[noon_days_ago(6)])])
        .await;
    supervised.restart_worker();
    supervised.run_one_success().await;
    let other_before = live_partitions(&fixture, &other_binding).await;
    assert_eq!(other_before.len(), 1);

    let before = live_partitions(&fixture, &fixture.binding).await;
    assert_eq!(
        before.len(),
        8,
        "six days under spec 0 and two under spec 1: {before:?}"
    );
    supervised.maintain_only().await;
    assert_eq!(
        live_partitions(&fixture, &fixture.binding).await,
        before,
        "a table without a policy is retained"
    );

    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;
    store_policy(
        &fixture,
        other,
        &other_binding,
        ExpirationHorizon::months(1200),
    )
    .await;
    supervised.maintain_only().await;

    // Day `today - d` ends at `today - d + 1` midnight, strictly before the
    // cutoff `now - 3 days` exactly when d >= 4.
    let expected = before
        .iter()
        .copied()
        .filter(|(_, day, _)| *day > day_value(4))
        .collect::<BTreeSet<_>>();
    let after = live_partitions(&fixture, &fixture.binding).await;
    assert_eq!(
        after, expected,
        "only complete days before the cutoff left: {before:?}"
    );
    assert!(
        after.iter().any(|(spec, _, _)| *spec != 0),
        "a newer spec-1 file stays"
    );
    assert!(
        before
            .iter()
            .any(|(spec, day, _)| *spec != 0 && *day <= day_value(4)),
        "a spec-1 file was eligible"
    );
    let (operation, summary) = head(&fixture, &fixture.binding).await;
    assert_eq!(operation, Operation::Overwrite);
    assert_eq!(
        summary.get("added-data-files").map_or("0", String::as_str),
        "0"
    );
    assert_eq!(
        summary
            .get("added-delete-files")
            .map_or("0", String::as_str),
        "0"
    );
    assert_eq!(
        summary.get("deleted-data-files").map(String::as_str),
        Some(
            before
                .len()
                .saturating_sub(expected.len())
                .to_string()
                .as_str()
        )
    );
    assert_eq!(
        live_partitions(&fixture, &other_binding).await,
        other_before,
        "another tenant's same-named table is untouched"
    );
}

/// Hourly partitions with an identity dimension.
///
/// The cutoff falls inside an hour: the hours that ended before it
/// leave, the hour it falls inside stays even though its rows are older than
/// the cutoff, and newer hours stay.
///
/// # Panics
///
/// Panics when a fixture step fails or the live partitions differ.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn hourly_expiry_keeps_the_straddling_hour() {
    // The cutoff is database time, so the straddling hour is the one the
    // cutoff falls in while the pass runs; start clear of the next hour.
    let hour = Utc::now()
        .duration_trunc(TimeDelta::hours(1))
        .expect("hour");
    let until_next = hour + TimeDelta::hours(1) - Utc::now();
    if until_next < TimeDelta::minutes(2) {
        tokio::time::sleep(until_next.to_std().unwrap_or_default() + Duration::from_secs(1)).await;
    }
    let now = Utc::now();
    let cutoff = now - TimeDelta::days(1);
    let straddling = cutoff.duration_trunc(TimeDelta::hours(1)).expect("hour");
    let expired_a = straddling - TimeDelta::minutes(150);
    let expired_b = straddling - TimeDelta::minutes(30);
    let newer = straddling + TimeDelta::minutes(90);
    let layout = dataset(
        PartitionTransformWire::Hour,
        vec![PartitionFieldWire::new(
            "value",
            PartitionTransformWire::Identity,
        )],
    );
    let batches = [
        batch(1, &[expired_a]),
        batch(2, &[expired_b]),
        batch(3, &[straddling]),
        batch(4, &[newer]),
        batch(5, &[now - TimeDelta::hours(2)]),
    ];
    let fixture =
        PromotionIntegrationFixture::start_with_layout(layout, "hourly", value_fields(), &batches)
            .await;
    let (clock, _control) = ForgeClock::manual(now);
    let supervised = supervise(&fixture, clock).await;
    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(1),
    )
    .await;
    supervised.maintain_only().await;

    let live = live_partitions(&fixture, &fixture.binding).await;
    assert_eq!(
        live.iter()
            .map(|(_, hour, value)| (*hour, *value))
            .collect::<BTreeSet<_>>(),
        [
            (hour_value(straddling), Some(3)),
            (hour_value(newer), Some(4)),
            (hour_value(now - TimeDelta::hours(2)), Some(5)),
        ]
        .into_iter()
        .collect::<BTreeSet<_>>(),
    );
}

/// Reads `binding`'s head snapshot as the `(id, timestamp_ms)` watermark a
/// seeded attempt carries.
///
/// # Panics
///
/// Panics when the table has no head.
async fn head_watermark(
    fixture: &PromotionIntegrationFixture,
    binding: &TenantTableBinding,
) -> (i64, i64) {
    let table = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&binding.table_ident())
        .await
        .expect("table load");
    let head = table.metadata().current_snapshot().expect("head");
    (head.snapshot_id(), head.timestamp_ms())
}

/// Builds the partition-expiry attempt the leader would record for `inputs`
/// of the fixture table at its current head with the planned `cutoff`.
///
/// # Panics
///
/// Panics when the table has no head or the plan cannot be encoded.
async fn expiry_task(
    fixture: &PromotionIntegrationFixture,
    inputs: &[String],
    cutoff: DateTime<Utc>,
) -> NewForgeTask {
    let plan = ForgeTaskPlan {
        version: FORGE_TASK_PAYLOAD_VERSION,
        inputs: inputs.to_vec(),
        parameters: serde_json::json!({
            "kind": "partition_expiry",
            "cutoff_ms": cutoff.timestamp_millis(),
        }),
    };
    let mut canonical = serde_json::json!({
        "inputs": plan.inputs,
        "parameters": plan.parameters,
        "version": plan.version,
    });
    canonical.sort_all_objects();
    NewForgeTask {
        data_tenant_id: fixture.tenant,
        table_ref: ForgeTaskTableIdentity::new(
            "wyrd-redux",
            fixture.binding.table_ref.namespace.as_str(),
            fixture.binding.table_ref.name.as_str(),
        )
        .expect("table identity"),
        strategy: ForgeTaskStrategy::PartitionExpiry,
        base_snapshot_id: head_watermark(fixture, &fixture.binding).await.0,
        plan_hash: Sha256::digest(serde_json::to_vec(&canonical).expect("plan bytes")).into(),
        plan,
        estimates: ForgeTaskEstimates {
            files: u32::try_from(inputs.len()).expect("input count"),
            bytes: 1,
        },
        ready_at: None,
    }
}

/// Ages `task`'s claim past its expiry, as when its owner stops renewing.
///
/// # Panics
///
/// Panics when the update fails.
async fn lapse_claim(fixture: &PromotionIntegrationFixture, task: Uuid) {
    sqlx::query(
        "UPDATE vala.forge_tasks SET claim_expires_at = now() - interval '1 hour' WHERE task_id = $1",
    )
    .bind(task)
    .execute(fixture.operator_pool.pool())
    .await
    .expect("the claim ages out");
}

/// Reads the state of the partition-expiry attempt `task`.
///
/// # Panics
///
/// Panics when the attempt is not recorded.
async fn task_state(fixture: &PromotionIntegrationFixture, task: Uuid) -> String {
    fixture
        .forge_tasks()
        .await
        .into_iter()
        .find(|row| row.task_id == task)
        .expect("recorded attempt")
        .state
}

/// Custody roots hold, then the existing owners reclaim.
///
/// An unresolved Forge attempt on the table admits no expiry. Once it is
/// gone, expiry removes the expired promoted file from the live snapshot,
/// but the replaced snapshot's retention window still protects a reader of
/// the earlier cut, so the object stays. An unpromoted Scribe file in an
/// expired partition is never touched: it is not in the live snapshot and
/// keeps its hot-tier root. Past the window, snapshot expiry and cleanup
/// delete exactly the expired object and settle its `vala.file_list` row,
/// and every live and hot object remains.
///
/// # Panics
///
/// Panics when a fixture step fails or a root is bypassed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn expiry_respects_custody_roots_then_hands_off_to_reclamation() {
    let mut fixture = PromotionIntegrationFixture::start_with_layout(
        dataset(PartitionTransformWire::Day, Vec::new()),
        "custody",
        value_fields(),
        &[batch(5, &[noon_days_ago(5)]), batch(1, &[noon_days_ago(1)])],
    )
    .await;
    fixture.config.snapshot_retention = Duration::from_hours(6);
    let (clock, _control) = ForgeClock::manual(Utc::now());
    let supervised = supervise(&fixture, clock).await;
    let before = fixture.live_data_paths().await;
    assert_eq!(before.len(), 2);

    fixture.seal(&[batch(6, &[noon_days_ago(6)])]).await;
    let hot = fixture
        .file_rows()
        .await
        .into_iter()
        .find(|row| !row.compacted)
        .expect("an unpromoted hot row");
    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;

    let watermark = head_watermark(&fixture, &fixture.binding).await;
    let attempt = seed_running_task(
        &fixture,
        fixture.tenant,
        Uuid::now_v7(),
        Uuid::now_v7(),
        watermark,
        "ab",
    )
    .await;
    supervised.maintain_only().await;
    assert_eq!(
        fixture.live_data_paths().await,
        before,
        "an unresolved attempt holds the table"
    );
    let superuser = fixture.database.superuser_pool().expect("superuser pool");
    sqlx::query("DELETE FROM vala.forge_tasks WHERE task_id = $1")
        .bind(attempt)
        .execute(&superuser)
        .await
        .expect("seeded attempt resolves");

    supervised.maintain_only().await;
    let live = fixture.live_data_paths().await;
    let expired = before.difference(&live).cloned().collect::<Vec<_>>();
    assert_eq!(expired.len(), 1, "the day-5 file leaves the live snapshot");
    let expired = &expired[0];
    assert!(
        fixture.object_exists(expired).await,
        "the retention window protects a reader of the replaced snapshot"
    );

    fixture.age_supersessions(Duration::from_hours(7)).await;
    supervised.maintain_only().await;
    assert!(
        !fixture.object_exists(expired).await,
        "cleanup reclaims the expired object"
    );
    for path in &live {
        assert!(fixture.object_exists(path).await, "a live object stays");
    }
    let rows = fixture.file_rows().await;
    assert!(
        rows.iter().all(|row| &row.file_path != expired),
        "the reclaimed file's row settles"
    );
    assert!(
        rows.iter()
            .any(|row| row.id == hot.id && !row.compacted && row.committed_snapshot_id.is_none()),
        "the unpromoted hot row keeps its custody"
    );
    assert!(
        fixture.object_exists(&hot.file_path).await,
        "the hot object stays"
    );
}

/// The worker re-reads the policy under its claim before committing.
///
/// A recorded plan that names every live file with a cutoff of now is
/// executed by a production worker. With no policy in force it removes
/// nothing; with a three-day policy it removes only the file that policy
/// expires, though the plan named a newer one too.
///
/// # Panics
///
/// Panics when a fixture step fails or the commit ignores the current policy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn expiry_revalidates_the_policy_before_its_commit() {
    let fixture = PromotionIntegrationFixture::start_with_layout(
        dataset(PartitionTransformWire::Day, Vec::new()),
        "revalidate",
        value_fields(),
        &[batch(5, &[noon_days_ago(5)]), batch(1, &[noon_days_ago(1)])],
    )
    .await;
    let (clock, _control) = ForgeClock::manual(Utc::now());
    let supervised = supervise(&fixture, clock).await;
    let worker = ForgeWorker::new(
        supervised.forge(),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("worker");
    let before = live_files(&fixture, &fixture.binding).await;
    assert_eq!(before.len(), 2);
    let inputs = before.keys().cloned().collect::<Vec<_>>();
    let task = async |cutoff: DateTime<Utc>| expiry_task(&fixture, &inputs, cutoff).await;
    let now = Utc::now();
    let stop = CancellationToken::new();

    assert!(
        worker
            .execute_accepted(Uuid::now_v7(), &task(now).await, &stop)
            .await
            .expect("attempt")
    );
    assert_eq!(
        live_files(&fixture, &fixture.binding).await,
        before,
        "no policy in force: nothing is removed"
    );

    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;
    let wider = task(now + TimeDelta::milliseconds(1)).await;
    assert!(
        worker
            .execute_accepted(Uuid::now_v7(), &wider, &stop)
            .await
            .expect("attempt")
    );
    assert_eq!(
        live_files(&fixture, &fixture.binding)
            .await
            .into_values()
            .map(|(_, day, _)| day)
            .collect::<Vec<_>>(),
        vec![day_value(1)],
        "only the file the current policy expires is removed"
    );
    let strategies = fixture
        .forge_tasks()
        .await
        .into_iter()
        .filter(|task| task.strategy == "partition_expiry")
        .map(|task| task.state)
        .collect::<Vec<_>>();
    assert_eq!(
        strategies,
        vec!["succeeded".to_owned(), "succeeded".to_owned()]
    );
}

/// Discovery is durable, not driven by commits the leader happened to see.
///
/// A policy is stored on a quiet table and the leader that promoted it
/// resigns before any maintenance. A successor with empty volatile
/// maintenance sets, and no write since, still finds the table, removes its
/// expired file and, because the table rejoins its maintenance sets, expires
/// the replaced snapshot and reclaims the object. A file Scribe promotes
/// later into an expired partition is removed by the next pass.
///
/// # Panics
///
/// Panics when a fixture step fails or discovery misses the table.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn expiry_discovers_quiet_tables_after_leader_turnover_and_late_promotion() {
    let fixture = PromotionIntegrationFixture::start_with_layout(
        dataset(PartitionTransformWire::Day, Vec::new()),
        "quiet",
        value_fields(),
        &[batch(5, &[noon_days_ago(5)]), batch(1, &[noon_days_ago(1)])],
    )
    .await;
    let (clock, _control) = ForgeClock::manual(Utc::now());
    let first = supervise(&fixture, clock.clone()).await;
    let before = fixture.live_data_paths().await;
    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;
    first.shutdown().await;

    let store = CountingObjectStore::new(&fixture.storage);
    let mut successor = SupervisedPromotion::start(
        &fixture,
        fixture.catalog.iceberg_catalog(),
        store as Arc<dyn ForgeObjectStore>,
        clock,
    );
    successor.schedule_only().await;
    successor.maintain_only().await;
    successor.maintain_only().await;
    let live = fixture.live_data_paths().await;
    let expired = before.difference(&live).cloned().collect::<Vec<_>>();
    assert_eq!(expired.len(), 1, "the successor expires the quiet table");
    assert!(
        !fixture.object_exists(&expired[0]).await,
        "the expired table rejoined maintenance and its object was reclaimed"
    );

    fixture.seal(&[batch(6, &[noon_days_ago(6)])]).await;
    successor.run_one_success().await;
    assert_eq!(
        live_partitions(&fixture, &fixture.binding).await.len(),
        2,
        "the late file is promoted"
    );
    successor.maintain_only().await;
    assert_eq!(
        live_partitions(&fixture, &fixture.binding)
            .await
            .into_iter()
            .map(|(_, day, _)| day)
            .collect::<Vec<_>>(),
        vec![day_value(1)],
        "the next pass removes the late-promoted expired file"
    );
}

/// An attempt that loses its claim while prepared submits nothing.
///
/// The attempt selects the expired day-5 file and builds its removal, then
/// holds before submission while its claim lapses. Released, it submits no
/// overwrite and the head is unchanged. The tenant then lengthens its
/// horizon, and a successor that takes the attempt over revalidates against
/// the horizon now in force, so the newly retained file stays live. A second
/// attempt whose commit is accepted but whose worker is cancelled before
/// settlement reports unknown acceptance, and the successor that takes it
/// over finds the removal already applied and submits nothing more.
///
/// # Panics
///
/// Panics when a fixture step fails or a fenced-out attempt commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn expiry_submits_nothing_after_losing_its_claim() {
    let fixture = PromotionIntegrationFixture::start_with_layout(
        dataset(PartitionTransformWire::Day, Vec::new()),
        "fenced",
        value_fields(),
        &[batch(5, &[noon_days_ago(5)]), batch(1, &[noon_days_ago(1)])],
    )
    .await;
    let (clock, _control) = ForgeClock::manual(Utc::now());
    let supervised = supervise(&fixture, clock).await;
    let forge = supervised.forge();
    let controls = forge.expiry_controls_for_test();
    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;
    let before = live_files(&fixture, &fixture.binding).await;
    let expired = before
        .iter()
        .filter(|(_, (_, day, _))| *day == day_value(5))
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    assert_eq!(expired.len(), 1);
    let head_before = head_watermark(&fixture, &fixture.binding).await;

    let stale = ForgeWorker::new(
        Arc::clone(&forge),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("worker");
    let task_id = Uuid::now_v7();
    let task = expiry_task(&fixture, &expired, Utc::now() - TimeDelta::days(3)).await;
    controls.arm_partition_expiry_submission();
    let held = tokio::spawn(async move {
        stale
            .execute_accepted(task_id, &task, &CancellationToken::new())
            .await
    });
    controls.wait_partition_expiry_submission().await;
    lapse_claim(&fixture, task_id).await;
    controls.release_partition_expiry_submission();
    let outcome = held.await.expect("stale attempt joins");
    assert_eq!(
        head_watermark(&fixture, &fixture.binding).await,
        head_before,
        "the fenced-out attempt submits no overwrite: {outcome:?}"
    );
    assert_eq!(live_files(&fixture, &fixture.binding).await, before);

    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(30),
    )
    .await;
    lapse_claim(&fixture, task_id).await;
    fixture.clear_task_backoff().await;
    let successor = ForgeWorker::new(
        Arc::clone(&forge),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("successor");
    let stop = CancellationToken::new();
    assert!(
        successor
            .execute_one_for_test(&stop)
            .await
            .expect("the successor settles the attempt"),
        "the successor takes the attempt over"
    );
    assert_eq!(task_state(&fixture, task_id).await, "succeeded");
    assert_eq!(
        live_files(&fixture, &fixture.binding).await,
        before,
        "the lengthened horizon retains the planned input"
    );
    assert_eq!(
        head_watermark(&fixture, &fixture.binding).await,
        head_before
    );

    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;
    let accepted = ForgeWorker::new(
        Arc::clone(&forge),
        ForgeWorkerConfig::default(),
        Uuid::now_v7(),
    )
    .expect("worker");
    let task_id = Uuid::now_v7();
    let task = expiry_task(&fixture, &expired, Utc::now() - TimeDelta::days(3)).await;
    let cancelled = CancellationToken::new();
    controls.arm_partition_expiry_accepted();
    let held = tokio::spawn({
        let cancelled = cancelled.clone();
        async move { accepted.execute_accepted(task_id, &task, &cancelled).await }
    });
    controls.wait_partition_expiry_accepted().await;
    cancelled.cancel();
    let outcome = held.await.expect("accepted attempt joins");
    let removed_head = head_watermark(&fixture, &fixture.binding).await;
    assert_ne!(
        removed_head, head_before,
        "the accepted commit landed: {outcome:?}"
    );
    assert_ne!(
        task_state(&fixture, task_id).await,
        "succeeded",
        "unknown acceptance is not settled as success by the cancelled worker"
    );
    lapse_claim(&fixture, task_id).await;
    fixture.clear_task_backoff().await;
    assert!(
        successor
            .execute_one_for_test(&stop)
            .await
            .expect("the successor settles the attempt"),
        "the successor takes the accepted attempt over"
    );
    assert_eq!(task_state(&fixture, task_id).await, "succeeded");
    assert_eq!(
        head_watermark(&fixture, &fixture.binding).await,
        removed_head,
        "the successor submits nothing more"
    );
    assert_eq!(
        live_files(&fixture, &fixture.binding)
            .await
            .into_values()
            .map(|(_, day, _)| day)
            .collect::<Vec<_>>(),
        vec![day_value(1)]
    );
    supervised.shutdown().await;
}

/// The cutoff follows database time, not the Forge process clock.
///
/// With a three-day horizon, the day-3 partition ends after the cutoff and
/// the day-5 partition before it. The Forge clock alone moves two days
/// ahead, far enough that a cutoff taken from it would expire day 3. The
/// pass still removes only day 5.
///
/// # Panics
///
/// Panics when a fixture step fails or the process clock moves the cutoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn expiry_cutoff_follows_database_time_not_the_forge_clock() {
    let fixture = PromotionIntegrationFixture::start_with_layout(
        dataset(PartitionTransformWire::Day, Vec::new()),
        "skewed",
        value_fields(),
        &[batch(5, &[noon_days_ago(5)]), batch(3, &[noon_days_ago(3)])],
    )
    .await;
    let (clock, control) = ForgeClock::manual(Utc::now());
    let supervised = supervise(&fixture, clock).await;
    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;
    control
        .advance(TimeDelta::hours(48))
        .expect("the process clock moves ahead");
    supervised.maintain_only().await;
    assert_eq!(
        live_files(&fixture, &fixture.binding)
            .await
            .into_values()
            .map(|(_, day, _)| day)
            .collect::<Vec<_>>(),
        vec![day_value(3)],
        "database time expires day 5 and retains day 3"
    );
    supervised.shutdown().await;
}

/// A quiet table emptied by expiry is reclaimed after a leader change.
///
/// Every live file of the table is expired by one leader while a reader
/// window protects the replaced snapshot, and the leader resigns. No write
/// reaches the table again. The successor, finding nothing left to remove,
/// still keeps the table in maintenance: inside the window every object
/// stays; past it the replaced snapshots are expired, the removed objects
/// deleted and their `vala.file_list` rows settled, while an unpromoted hot
/// file and another tenant's objects remain.
///
/// # Panics
///
/// Panics when a fixture step fails or reclamation is skipped or too wide.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres, Iceberg, and object storage"]
async fn emptied_quiet_table_is_reclaimed_after_leader_change() {
    let layout = dataset(PartitionTransformWire::Day, Vec::new());
    let mut fixture = PromotionIntegrationFixture::start_with_layout(
        layout.clone(),
        "emptied",
        value_fields(),
        &[batch(5, &[noon_days_ago(5)]), batch(6, &[noon_days_ago(6)])],
    )
    .await;
    fixture.config.snapshot_retention = Duration::from_hours(6);
    let (clock, _control) = ForgeClock::manual(Utc::now());
    let mut first = supervise(&fixture, clock.clone()).await;
    let other = fixture.seed_tenant("emptied-other-tenant").await;
    let other_binding = fixture
        .register_and_seal_layout_for(other, &layout, "emptied", &[batch(9, &[noon_days_ago(6)])])
        .await;
    first.restart_worker();
    first.run_one_success().await;
    let other_paths = live_files(&fixture, &other_binding)
        .await
        .into_keys()
        .collect::<Vec<_>>();
    assert_eq!(other_paths.len(), 1);
    let removed = fixture.live_data_paths().await;
    assert_eq!(removed.len(), 2);
    store_policy(
        &fixture,
        fixture.tenant,
        &fixture.binding,
        ExpirationHorizon::days(3),
    )
    .await;
    first.maintain_only().await;
    assert!(
        fixture.live_data_paths().await.is_empty(),
        "every file is expired"
    );
    first.shutdown().await;

    let store = CountingObjectStore::new(&fixture.storage);
    let successor = SupervisedPromotion::start(
        &fixture,
        fixture.catalog.iceberg_catalog(),
        store as Arc<dyn ForgeObjectStore>,
        clock,
    );
    successor.schedule_only().await;
    fixture.seal(&[batch(7, &[noon_days_ago(7)])]).await;
    let hot = fixture
        .file_rows()
        .await
        .into_iter()
        .find(|row| !row.compacted)
        .expect("an unpromoted hot row");
    successor.maintain_only().await;
    for path in &removed {
        assert!(
            fixture.object_exists(path).await,
            "the reader window protects the replaced snapshot"
        );
    }

    fixture.age_supersessions(Duration::from_hours(7)).await;
    successor.maintain_only().await;
    let table = fixture
        .catalog
        .iceberg_catalog()
        .load_table(&fixture.binding.table_ident())
        .await
        .expect("table load");
    assert_eq!(
        table.metadata().snapshots().count(),
        1,
        "only the emptied head remains"
    );
    for path in &removed {
        assert!(
            !fixture.object_exists(path).await,
            "the removed object is reclaimed"
        );
    }
    let rows = fixture.file_rows().await;
    assert!(
        rows.iter().all(|row| !removed.contains(&row.file_path)),
        "the reclaimed files' rows settle"
    );
    assert!(
        rows.iter()
            .any(|row| row.id == hot.id && !row.compacted && row.committed_snapshot_id.is_none()),
        "the unpromoted hot row keeps its custody"
    );
    assert!(
        fixture.object_exists(&hot.file_path).await,
        "the hot object stays"
    );
    for path in &other_paths {
        assert!(
            fixture.object_exists(path).await,
            "the other tenant's object stays"
        );
    }
    successor.shutdown().await;
}
