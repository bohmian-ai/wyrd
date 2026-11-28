//! Every shard on one data volume writes one shared WAL stream.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::geometry::{
    DEFAULT_GENERATION_MAX_AGE, DEFAULT_GENERATION_ROTATION_BYTES, ScribeGeometry,
};
use vala_bifrost_redux::scribe::routing::shard_for;
use wyrd_spec::DataTenantId;
use wyrd_testing::WyrdTestServer;

use super::support::{
    append_values, register_table, sorted_values, start_scribe_server_with_geometry, tenant_client,
    unique_table,
};

/// Shards the pod runs: enough for random batch identities to reach several.
const SHARD_COUNT: usize = 4;

/// Concurrent public requests per table.
const BATCHES: i64 = 16;

/// Rows in one public request.
const ROWS_PER_BATCH: i64 = 500;

/// The four-shard geometry every case here runs.
fn geometry() -> ScribeGeometry {
    ScribeGeometry::default()
        .with_shard_count(SHARD_COUNT)
        .expect("four shards is a valid geometry")
}

/// Every `.wal` segment file under `root`.
///
/// # Panics
///
/// Panics when the WAL tree cannot be read.
fn wal_segments(root: &Path) -> Vec<PathBuf> {
    let mut segments = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("the WAL tree is readable") {
            let path = entry.expect("a WAL entry is readable").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "wal") {
                segments.push(path);
            }
        }
    }
    segments
}

/// The directories holding `server`'s WAL segments: one per stream.
///
/// # Panics
///
/// Panics when the server mounts no WAL root.
fn stream_directories(server: &WyrdTestServer) -> BTreeSet<PathBuf> {
    let root = server.scribe_wal_root_for_test().expect("a WAL root");
    wal_segments(root)
        .iter()
        .filter_map(|segment| segment.parent().map(Path::to_path_buf))
        .collect()
}

/// Concurrent writes that land on several shards share one volume WAL stream,
/// and every acknowledged row reads back exactly once after a restart.
///
/// Two tables of two tenants each receive [`BATCHES`] concurrent requests
/// under fresh batch ids, so batch routing spreads both over the shards. Each
/// request is acknowledged only after its group's sync and fence. The WAL on
/// disk is then one stream: every segment lives in the volume's one stream
/// directory, never in a directory per shard, which is what lets one sync
/// cover every shard's waiting group. A restart replays that stream, routing
/// each record back to a shard, and the public read returns exactly the
/// acknowledged rows.
///
/// # Panics
///
/// Panics when an append or read fails, when the router leaves the writes on
/// one shard, when the WAL holds more than one stream directory, or when the
/// restarted server reads back anything but the acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn multi_shard_writes_share_one_volume_wal_and_survive_restart() {
    let server = start_scribe_server_with_geometry(geometry()).await;
    let first = server.data_tenant_id();
    let second = server
        .seed_tenant("scribe-shared-wal-second")
        .await
        .expect("the second tenant is seeded");
    let mut cases = Vec::new();
    for tenant in [first, second] {
        let name = unique_table("shared_wal");
        let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
        cases.push((tenant, table));
    }

    let mut expected = Vec::new();
    let mut sends = tokio::task::JoinSet::new();
    for (tenant, table) in &cases {
        let client = tenant_client(&server, *tenant).await;
        let mut rows = Vec::new();
        for batch in 0..BATCHES {
            let start = batch * ROWS_PER_BATCH;
            let values: Vec<i64> = (start..start + ROWS_PER_BATCH).collect();
            rows.extend_from_slice(&values);
            let (client, table) = (client.clone(), table.clone());
            sends.spawn(async move {
                append_values(&client, &table, uuid::Uuid::now_v7(), &values)
                    .await
                    .expect("every batch is acknowledged");
            });
        }
        expected.push((*tenant, table.clone(), rows));
    }
    while let Some(sent) = sends.join_next().await {
        sent.expect("an append task completes");
    }

    let occupied = server
        .scribe_inspection_snapshot()
        .expect("the production Scribe is inspectable")
        .memory_by_shard
        .iter()
        .filter(|bytes| **bytes > 0)
        .count();
    assert!(
        occupied > 1,
        "batch routing must spread the writes over shards, not {occupied}"
    );
    let streams = stream_directories(&server);
    assert_eq!(
        streams.len(),
        1,
        "every shard must append to the volume's one WAL stream: {streams:?}"
    );

    let server = Box::pin(
        server.restart_bound(WyrdTestServer::builder().with_scribe_geometry_for_test(geometry())),
    )
    .await
    .expect("the server restarts on its retained volume");
    for (tenant, table, mut rows) in expected {
        rows.sort_unstable();
        let client = tenant_client(&server, tenant).await;
        assert_eq!(
            sorted_values(&client, &table).await,
            rows,
            "replay restores exactly the acknowledged rows of {table}"
        );
    }
    server.shutdown().await.expect("the server drains cleanly");
}

/// Shards in the WAL-cap case: one takes the busy table, the other the quiet ones.
const CAP_SHARDS: usize = 2;

/// The shard every busy request routes to.
const BUSY_SHARD: usize = 0;

/// The shard every quiet request routes to.
const QUIET_SHARD: usize = 1;

/// Encoded bytes one WAL segment holds before it rolls in the cap case.
///
/// It is also each shard's own rotation size, so it is large enough that the
/// quiet shard's share of the pod's audit rows never rotates it.
const CAP_SEGMENT_BYTES: u64 = 1024 * 1024;

/// Retained WAL bytes the cap case's volume allows: four segments.
const CAP_RETAINED_BYTES: u64 = 4 * CAP_SEGMENT_BYTES;

/// Rows in one busy request: half a segment of incompressible values.
const BUSY_ROWS: i64 = 65_536;

/// Busy requests: about three times the cap of WAL.
const BUSY_BATCHES: i64 = 24;

/// How long the case waits for the background owners to settle.
const SETTLE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// The two-shard geometry with a four-segment retained WAL cap.
///
/// Every other control is the production default: the memtable limit and
/// age stay far out of reach, so only the cap can flush a quiet key.
fn cap_geometry() -> ScribeGeometry {
    ScribeGeometry::for_uniform_shard_rotation(
        CAP_SEGMENT_BYTES,
        usize::try_from(DEFAULT_GENERATION_ROTATION_BYTES).expect("the default fits usize"),
        DEFAULT_GENERATION_MAX_AGE,
    )
    .and_then(|geometry| geometry.with_shard_count(CAP_SHARDS))
    .and_then(|geometry| geometry.with_wal_retained_bytes(CAP_RETAINED_BYTES))
    .expect("the cap geometry is valid")
}

/// A fresh batch id the batch router sends to `shard` for `tenant`'s `name`.
fn batch_on(tenant: DataTenantId, name: &str, shard: usize) -> uuid::Uuid {
    let table = TableRef::new(BifrostNamespace::Datasets, name);
    loop {
        let batch_id = uuid::Uuid::now_v7();
        if shard_for(tenant, &table, batch_id, CAP_SHARDS) == shard {
            return batch_id;
        }
    }
}

/// Encoded bytes of every WAL segment under `root`.
///
/// # Panics
///
/// Panics when a segment's metadata cannot be read.
fn wal_bytes(root: &Path) -> u64 {
    wal_segments(root)
        .iter()
        .map(|segment| {
            std::fs::metadata(segment)
                .expect("a WAL segment is readable")
                .len()
        })
        .sum()
}

/// Writable Arrow bytes `server` holds for the Datasets table `name`.
///
/// # Panics
///
/// Panics when the Scribe cannot be inspected.
fn writable_bytes(server: &WyrdTestServer, name: &str) -> usize {
    let table = TableRef::new(BifrostNamespace::Datasets, name);
    server
        .scribe_inspection_snapshot()
        .expect("the production Scribe is inspectable")
        .memory_by_bucket
        .iter()
        .filter(|bucket| bucket.seal_key.table == table)
        .map(|bucket| bucket.writable_bytes)
        .sum()
}

/// Exceeding the retained WAL cap flushes only the keys pinning the oldest
/// segment; every other key stays writable and the WAL shrinks back under
/// the cap.
///
/// A quiet table writes one request into the volume's first segment on one
/// shard. A busy table on the other shard then writes about three caps of
/// WAL. The busy shard rotates its own generations, but the quiet key still
/// pins the first segment, so nothing behind it can be deleted and the
/// volume grows past its cap. A second quiet table writes after the busy
/// burst, on the quiet key's own shard, into a recent segment.
///
/// The cap then flushes the first quiet key, and only it: the later quiet key
/// shares its shard but pins no old segment, so it stays writable. Once the
/// flushed key is in durable custody the old segments retire and the WAL is
/// back under the cap. Every acknowledged row reads back exactly once.
///
/// # Panics
///
/// Panics when an append or read fails, when the pinning key is still
/// writable or the later key is flushed, when the WAL stays above its cap,
/// or when any table reads back anything but its acknowledged rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn the_wal_cap_flushes_only_keys_pinning_the_oldest_segment() {
    let server = start_scribe_server_with_geometry(cap_geometry()).await;
    let tenant = server.data_tenant_id();
    let client = tenant_client(&server, tenant).await;
    let root = server
        .scribe_wal_root_for_test()
        .expect("a WAL root")
        .to_path_buf();
    let mut tables = Vec::new();
    for prefix in ["wal_cap_pinned", "wal_cap_busy", "wal_cap_later"] {
        let name = unique_table(prefix);
        let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
        tables.push((name, table));
    }
    let [
        (pinned_name, pinned),
        (busy_name, busy),
        (later_name, later),
    ] = <[(String, String); 3]>::try_from(tables).expect("three tables");

    let pinned_rows: Vec<i64> = (0..100).collect();
    append_values(
        &client,
        &pinned,
        batch_on(tenant, &pinned_name, QUIET_SHARD),
        &pinned_rows,
    )
    .await
    .expect("the pinning request is acknowledged");

    let mut busy_rows = Vec::new();
    for batch in 0..BUSY_BATCHES {
        let values: Vec<i64> = (0..BUSY_ROWS)
            .map(|row| {
                (batch * BUSY_ROWS + row).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64.cast_signed())
            })
            .collect();
        append_values(
            &client,
            &busy,
            batch_on(tenant, &busy_name, BUSY_SHARD),
            &values,
        )
        .await
        .expect("every busy request is acknowledged");
        busy_rows.extend_from_slice(&values);
    }

    let later_rows: Vec<i64> = (1_000..1_100).collect();
    append_values(
        &client,
        &later,
        batch_on(tenant, &later_name, QUIET_SHARD),
        &later_rows,
    )
    .await
    .expect("the later quiet request is acknowledged");

    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
    while writable_bytes(&server, &pinned_name) > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cap must flush the key pinning the oldest segment; the WAL holds {} bytes \
             against a {CAP_RETAINED_BYTES}-byte cap",
            wal_bytes(&root)
        );
        scribe.check_age(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        writable_bytes(&server, &later_name) > 0,
        "a quiet key that pins no old segment must stay writable"
    );

    while wal_bytes(&root) > CAP_RETAINED_BYTES {
        assert!(
            tokio::time::Instant::now() < deadline,
            "once the pinning key is in custody the WAL must shrink under its cap, not stay at {}",
            wal_bytes(&root)
        );
        scribe.check_age(std::time::Instant::now());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        writable_bytes(&server, &later_name) > 0,
        "shrinking the WAL must not flush a key that pins no old segment"
    );

    busy_rows.sort_unstable();
    for (table, rows) in [
        (&pinned, pinned_rows),
        (&busy, busy_rows),
        (&later, later_rows),
    ] {
        assert_eq!(
            sorted_values(&client, table).await,
            rows,
            "{table} reads back exactly its acknowledged rows"
        );
    }
    server.shutdown().await.expect("the server drains cleanly");
}
