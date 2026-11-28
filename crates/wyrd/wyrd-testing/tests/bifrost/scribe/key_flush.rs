//! One tenant/table lives on one shard and flushes on its own triggers.

use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::geometry::{DEFAULT_GENERATION_MAX_AGE, ScribeGeometry};
use wyrd_testing::WyrdTestServer;

use super::support::{
    append_values, endpoint_client, register_table, sorted_values,
    start_scribe_server_with_geometry, tenant_key, unique_table,
};

/// Shards the pod runs before the restart: enough that random batch ids
/// would reach several.
const ROUTED_SHARDS: usize = 4;

/// Requests the busy table sends before the restart, each under a fresh id.
const ROUTED_BATCHES: i64 = 16;

/// Rows in one request before the restart.
const ROUTED_ROWS: i64 = 500;

/// The hot object target after the restart: a busy key reaching it flushes.
const HOT_TARGET_BYTES: u64 = 1024 * 1024;

/// WAL segment and memtable budget after the restart: far above what the
/// case writes, so only a key's own target can flush it.
const LARGE_BYTES: u64 = 256 * 1024 * 1024;

/// Rows in one busy request after the restart: half the hot target of
/// incompressible values.
const BUSY_ROWS: i64 = 65_536;

/// Busy requests after the restart: twice the hot target.
const BUSY_BATCHES: i64 = 4;

/// Rows the first pressure key writes to measure Scribe's memtable bytes
/// per row, which include the columns Scribe adds.
const PROBE_ROWS: i64 = 1_000;

/// Sixteenths of the hot target each pressure key writes before the last
/// one, in write order: the largest is neither first nor last, so only
/// largest-first selection names it. They hold 50/64 of the budget.
const PRESSURE_SIXTEENTHS: [i64; 4] = [12, 14, 11, 13];

/// Sixteenths the last pressure key writes, taking the memtable past 7/8 of
/// its budget (59/64) while every key stays below its own target.
const TRIGGER_SIXTEENTHS: i64 = 9;

/// How long the case waits for the background owners to settle.
const SETTLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// The four-shard geometry the pod starts with.
fn routed_geometry() -> ScribeGeometry {
    ScribeGeometry::default()
        .with_shard_count(ROUTED_SHARDS)
        .expect("four shards is a valid geometry")
}

/// The one-shard geometry the pod restarts with: a 1 MiB hot target and
/// segment and memtable budget far above the case's writes.
fn flush_geometry() -> ScribeGeometry {
    ScribeGeometry::for_memtable_budget(
        LARGE_BYTES,
        LARGE_BYTES,
        DEFAULT_GENERATION_MAX_AGE,
        HOT_TARGET_BYTES,
    )
    .expect("the flush geometry is valid")
}

/// The one-shard geometry for memory pressure: a 1 MiB hot target and the
/// smallest budget startup accepts, four of them.
fn pressure_geometry() -> ScribeGeometry {
    ScribeGeometry::for_memtable_budget(
        LARGE_BYTES,
        4 * HOT_TARGET_BYTES,
        DEFAULT_GENERATION_MAX_AGE,
        HOT_TARGET_BYTES,
    )
    .expect("the pressure geometry is valid")
}

/// The incompressible values of busy request `batch`.
fn busy_values(batch: i64) -> Vec<i64> {
    (0..BUSY_ROWS)
        .map(|row| (batch * BUSY_ROWS + row).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64.cast_signed()))
        .collect()
}

/// The memory buckets `server` holds for the Datasets table `name`: one per
/// shard that owns part of it.
///
/// # Panics
///
/// Panics when the Scribe cannot be inspected.
fn buckets(
    server: &WyrdTestServer,
    name: &str,
) -> Vec<vala_bifrost_redux::scribe::telemetry::ScribeBucketMemorySnapshot> {
    let table = TableRef::new(BifrostNamespace::Datasets, name);
    server
        .scribe_inspection_snapshot()
        .expect("the production Scribe is inspectable")
        .memory_by_bucket
        .into_iter()
        .filter(|bucket| bucket.seal_key.table == table)
        .collect()
}

/// A busy tenant/table writes to one shard and flushes on its own target,
/// while a quiet table on the same shard stays writable, across a restart
/// that changes the shard count.
///
/// Before the restart, a busy table sends [`ROUTED_BATCHES`] requests under
/// fresh batch ids and a quiet table sends one, on four shards. Each table
/// is held by exactly one shard: one memory bucket, never one per shard
/// its batch ids happen to hash to. The pod then restarts on one shard with
/// a 1 MiB hot target, and replay maps the recorded shards onto it. A
/// retry of a pre-restart busy request under its original batch id is
/// acknowledged and adds nothing. The busy table then writes twice its hot
/// target while the quiet table writes once on the same, only shard: the
/// busy key flushes on its own target and the quiet key stays writable,
/// with nothing of it frozen. Every acknowledged row reads back exactly once.
///
/// # Panics
///
/// Panics when an append, retry or read fails, when a table is held by more
/// than one shard, when the busy key never reaches its own flush, when the
/// quiet key is frozen with it, or when a table reads back anything but its
/// acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn a_busy_table_flushes_alone_on_its_own_shard_across_a_shard_count_change() {
    let server = start_scribe_server_with_geometry(routed_geometry()).await;
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let (busy_name, quiet_name) = (unique_table("key_busy"), unique_table("key_quiet"));
    let busy = register_table(&server, tenant, BifrostNamespace::Datasets, &busy_name).await;
    let quiet = register_table(&server, tenant, BifrostNamespace::Datasets, &quiet_name).await;

    let mut busy_rows = Vec::new();
    let mut retried = None;
    for batch in 0..ROUTED_BATCHES {
        let start = batch * ROUTED_ROWS;
        let values: Vec<i64> = (start..start + ROUTED_ROWS).collect();
        let batch_id = uuid::Uuid::now_v7();
        append_values(&client, &busy, batch_id, &values)
            .await
            .expect("every routed busy request is acknowledged");
        retried.get_or_insert((batch_id, values.clone()));
        busy_rows.extend_from_slice(&values);
    }
    let mut quiet_rows: Vec<i64> = (0..100).collect();
    append_values(&client, &quiet, uuid::Uuid::now_v7(), &quiet_rows)
        .await
        .expect("the routed quiet request is acknowledged");
    for name in [&busy_name, &quiet_name] {
        let held = buckets(&server, name);
        let keys: std::collections::HashSet<_> =
            held.iter().map(|bucket| bucket.seal_key.clone()).collect();
        assert_eq!(
            held.len(),
            keys.len(),
            "one shard must hold each key of {name}, not one bucket per batch-id lane: {held:?}"
        );
    }

    let server =
        Box::pin(server.restart_bound(
            WyrdTestServer::builder().with_scribe_geometry_for_test(flush_geometry()),
        ))
        .await
        .expect("the server restarts on one shard over its retained volume");
    let client = endpoint_client(&server, &key);
    let (retried_id, retried_values) = retried.expect("a busy request was sent");
    append_values(&client, &busy, retried_id, &retried_values)
        .await
        .expect("a retry of a pre-restart request is acknowledged under its original id");

    for batch in 0..BUSY_BATCHES {
        let values = busy_values(batch);
        append_values(&client, &busy, uuid::Uuid::now_v7(), &values)
            .await
            .expect("every busy request is acknowledged");
        busy_rows.extend_from_slice(&values);
    }
    let later: Vec<i64> = (1_000..1_100).collect();
    append_values(&client, &quiet, uuid::Uuid::now_v7(), &later)
        .await
        .expect("the later quiet request is acknowledged");
    quiet_rows.extend_from_slice(&later);

    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    let target = usize::try_from(HOT_TARGET_BYTES).expect("the hot target fits usize");
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    while buckets(&server, &busy_name)
        .iter()
        .map(|bucket| bucket.writable_bytes)
        .sum::<usize>()
        >= target
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the busy key must flush on its own hot target: {:?}",
            buckets(&server, &busy_name)
        );
        scribe.check_age(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let quiet_held = buckets(&server, &quiet_name);
    assert!(
        quiet_held.iter().any(|bucket| bucket.writable_bytes > 0)
            && quiet_held.iter().all(|bucket| bucket.immutable_bytes == 0),
        "a quiet key on the busy key's shard must stay writable and unfrozen: {quiet_held:?}"
    );

    busy_rows.sort_unstable();
    quiet_rows.sort_unstable();
    for (table, rows) in [(&busy, busy_rows), (&quiet, quiet_rows)] {
        assert_eq!(
            sorted_values(&client, table).await,
            rows,
            "{table} reads back exactly its acknowledged rows"
        );
    }
    server.shutdown().await.expect("the server drains cleanly");
}

/// Writable keys past 7/8 of the pod memtable budget flush largest first,
/// and only as many as bring it back under.
///
/// On one shard with a 1 MiB hot target and a 4 MiB budget, four tables
/// write between 11 and 14 sixteenths of the target each, the largest
/// second, holding 50/64 of the budget: nothing freezes. A fifth table
/// writes 9 sixteenths, taking the memtable to 59/64 with every key still
/// below its own target. The 14-sixteenth key, neither the oldest nor the
/// newest, freezes; the other four stay writable with nothing frozen. Every
/// acknowledged row reads back exactly once.
///
/// # Panics
///
/// Panics when an append or read fails, when a key freezes below 7/8 of the
/// budget, when the largest key never freezes, when any other key freezes
/// with it, or when a table reads back anything but its acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn memory_pressure_freezes_the_largest_keys_first() {
    let server = start_scribe_server_with_geometry(pressure_geometry()).await;
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let sixteenths = PRESSURE_SIXTEENTHS
        .iter()
        .copied()
        .chain([TRIGGER_SIXTEENTHS])
        .collect::<Vec<_>>();
    let mut tables: Vec<(String, String, Vec<i64>)> = Vec::new();
    let mut sixteenth_rows = None;
    for (ordinal, size) in sixteenths.iter().enumerate() {
        let name = unique_table(&format!("pressure_{ordinal}"));
        let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
        let mut values = busy_values(i64::try_from(ordinal).expect("ordinal fits i64"));
        let mut written = 0;
        if sixteenth_rows.is_none() {
            let probe = values[..usize::try_from(PROBE_ROWS).expect("fits usize")].to_vec();
            append_values(&client, &table, uuid::Uuid::now_v7(), &probe)
                .await
                .expect("the probe request is acknowledged");
            let bytes = buckets(&server, &name)
                .iter()
                .map(|bucket| bucket.writable_bytes)
                .sum::<usize>();
            let per_row = u64::try_from(bytes)
                .expect("fits u64")
                .div_ceil(PROBE_ROWS.cast_unsigned());
            written = probe.len();
            sixteenth_rows =
                Some(i64::try_from(HOT_TARGET_BYTES / 16 / per_row).expect("fits i64"));
        }
        let unit = sixteenth_rows.expect("the probe measured one sixteenth");
        values.truncate(usize::try_from(size * unit).expect("rows fit usize"));
        let rest = values[written..].to_vec();
        if ordinal + 1 == sixteenths.len() {
            let held = tables
                .iter()
                .flat_map(|(name, _, _)| buckets(&server, name))
                .collect::<Vec<_>>();
            let writable = held
                .iter()
                .map(|bucket| bucket.writable_bytes)
                .sum::<usize>();
            assert!(
                held.iter().all(|bucket| bucket.immutable_bytes == 0)
                    && writable < usize::try_from(7 * HOT_TARGET_BYTES / 2).expect("fits usize"),
                "below 7/8 of the budget nothing freezes: {held:?}"
            );
        }
        append_values(&client, &table, uuid::Uuid::now_v7(), &rest)
            .await
            .expect("every pressure request is acknowledged");
        tables.push((name, table, values));
    }
    let target = usize::try_from(HOT_TARGET_BYTES).expect("the hot target fits usize");
    for (name, _, _) in &tables {
        let held = buckets(&server, name);
        assert!(
            held.iter()
                .map(|bucket| bucket.writable_bytes)
                .sum::<usize>()
                < target,
            "every pressure key stays below its own target: {held:?}"
        );
    }

    let largest = &tables[1].0;
    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    while buckets(&server, largest)
        .iter()
        .any(|bucket| bucket.writable_bytes > 0)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the largest key must freeze past 7/8 of the budget: {:?}",
            buckets(&server, largest)
        );
        scribe.check_age(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    scribe.check_age(std::time::Instant::now());
    for (name, _, _) in tables.iter().filter(|(name, _, _)| name != largest) {
        let held = buckets(&server, name);
        assert!(
            held.iter().any(|bucket| bucket.writable_bytes > 0)
                && held.iter().all(|bucket| bucket.immutable_bytes == 0),
            "a smaller key stays writable once the largest frees enough: {held:?}"
        );
    }

    for (_, table, values) in &tables {
        let mut expected = values.clone();
        expected.sort_unstable();
        assert_eq!(
            sorted_values(&client, table).await,
            expected,
            "{table} reads back exactly its acknowledged rows"
        );
    }
    server.shutdown().await.expect("the server drains cleanly");
}
