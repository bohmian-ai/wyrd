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

/// WAL segment and whole-shard rotation size after the restart: far above
/// what the case writes, so only a key's own target can flush it.
const LARGE_BYTES: u64 = 256 * 1024 * 1024;

/// Rows in one busy request after the restart: half the hot target of
/// incompressible values.
const BUSY_ROWS: i64 = 65_536;

/// Busy requests after the restart: twice the hot target.
const BUSY_BATCHES: i64 = 4;

/// How long the case waits for the background owners to settle.
const SETTLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// The four-shard geometry the pod starts with.
fn routed_geometry() -> ScribeGeometry {
    ScribeGeometry::default()
        .with_shard_count(ROUTED_SHARDS)
        .expect("four shards is a valid geometry")
}

/// The one-shard geometry the pod restarts with: a 1 MiB hot target and
/// rotation, segment and memtable limits far above the case's writes.
fn flush_geometry() -> ScribeGeometry {
    ScribeGeometry::for_uniform_shard_rotation(
        LARGE_BYTES,
        usize::try_from(LARGE_BYTES).expect("the rotation size fits usize"),
        DEFAULT_GENERATION_MAX_AGE,
    )
    .and_then(|geometry| geometry.with_staging_target_file_size_bytes(HOT_TARGET_BYTES))
    .expect("the flush geometry is valid")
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
