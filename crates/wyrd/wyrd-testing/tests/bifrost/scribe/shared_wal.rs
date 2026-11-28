//! Every shard on one data volume writes one shared WAL stream.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::geometry::{
    DEFAULT_GENERATION_MAX_AGE, DEFAULT_MEMTABLE_BUDGET_BYTES,
    DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES, ScribeGeometry,
};
use vala_bifrost_redux::scribe::routing::shard_for;
use wyrd_spec::DataTenantId;
use wyrd_testing::WyrdTestServer;

use wyrd_testing::bifrost::{BifrostClusterSpec, WyrdTestCluster};

use super::support::{
    append_values, await_persistence_drained, endpoint_client, register_table, sorted_values,
    start_scribe_server_with_geometry, tenant_client, tenant_key, unique_table,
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
/// Two tables of two tenants, named so their keys route to two different
/// shards, each receive [`BATCHES`] concurrent requests under fresh batch
/// ids. Each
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
    for (shard, tenant) in [first, second].into_iter().enumerate() {
        let name = name_on(tenant, "shared_wal", shard, SHARD_COUNT);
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
        "the two keys must write to their two shards, not {occupied}"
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

/// The two-shard geometry with [`CAP_SEGMENT_BYTES`] segments.
///
/// Every other control is the production default: the memtable budget, dwell
/// and derived WAL cap stay far out of reach, so a quiet key stays writable.
fn two_shard_geometry() -> ScribeGeometry {
    ScribeGeometry::for_memtable_budget(
        CAP_SEGMENT_BYTES,
        DEFAULT_MEMTABLE_BUDGET_BYTES,
        DEFAULT_GENERATION_MAX_AGE,
        DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
    )
    .and_then(|geometry| geometry.with_shard_count(CAP_SHARDS))
    .expect("the two-shard geometry is valid")
}

/// The two-shard geometry with a four-segment retained WAL cap, so only the
/// cap can flush a quiet key.
fn cap_geometry() -> ScribeGeometry {
    two_shard_geometry()
        .with_wal_retained_bytes(CAP_RETAINED_BYTES)
        .expect("the cap geometry is valid")
}

/// The incompressible values of busy request `batch`: half a segment each.
fn busy_values(batch: i64) -> Vec<i64> {
    (0..BUSY_ROWS)
        .map(|row| (batch * BUSY_ROWS + row).wrapping_mul(0x9E37_79B9_7F4A_7C15_u64.cast_signed()))
        .collect()
}

/// A fresh Datasets table name, starting with `prefix`, whose `tenant` key
/// routes to `shard` of `shard_count`: every batch of a key lands on one
/// shard.
fn name_on(tenant: DataTenantId, prefix: &str, shard: usize, shard_count: usize) -> String {
    loop {
        let name = unique_table(prefix);
        let table = TableRef::new(BifrostNamespace::Datasets, &name);
        if shard_for(tenant, &table, shard_count) == shard {
            return name;
        }
    }
}

/// Encoded bytes of every WAL segment under `root`; a segment retired
/// between the listing and its read counts as none.
///
/// # Panics
///
/// Panics when a listed segment's metadata cannot be read for any reason
/// but its retirement.
fn wal_bytes(root: &Path) -> u64 {
    wal_segments(root)
        .iter()
        .map(|segment| match std::fs::metadata(segment) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => panic!("a WAL segment is readable: {error}"),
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
    for (prefix, shard) in [
        ("wal_cap_pinned", QUIET_SHARD),
        ("wal_cap_busy", BUSY_SHARD),
        ("wal_cap_later", QUIET_SHARD),
    ] {
        let name = name_on(tenant, prefix, shard, CAP_SHARDS);
        let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
        tables.push((name, table));
    }
    let [(pinned_name, pinned), (_, busy), (later_name, later)] =
        <[(String, String); 3]>::try_from(tables).expect("three tables");

    let pinned_rows: Vec<i64> = (0..100).collect();
    append_values(&client, &pinned, uuid::Uuid::now_v7(), &pinned_rows)
        .await
        .expect("the pinning request is acknowledged");

    let mut busy_rows = Vec::new();
    for batch in 0..BUSY_BATCHES {
        let values = busy_values(batch);
        append_values(&client, &busy, uuid::Uuid::now_v7(), &values)
            .await
            .expect("every busy request is acknowledged");
        busy_rows.extend_from_slice(&values);
    }

    let later_rows: Vec<i64> = (1_000..1_100).collect();
    append_values(&client, &later, uuid::Uuid::now_v7(), &later_rows)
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

/// A segment stays on disk while any key still holds an unflushed record in
/// it, and an abrupt restart at that boundary reads every acknowledged row
/// exactly once, including retries of requests whose responses were lost.
///
/// A quiet table on one shard writes one request into the volume's first
/// segment. A busy table on the other shard then writes many segments and
/// rotates its generations into durable staged custody, which makes its
/// records retirement-eligible; its newest generation stays writable, accepted
/// but not yet in custody. Retirement still keeps every segment from the
/// first one on, because the quiet key's earliest unflushed position is
/// there. The pod then stops without a drain, so the replacement replays the
/// retained WAL beside the restored staged runs. Each table reads back once,
/// and resending a quiet and a busy request under their original batch ids,
/// as a client that lost the responses would, adds nothing.
///
/// # Panics
///
/// Panics when the cluster cannot start, stop or restart the pod, when an
/// append, retry or read fails, when a segment the quiet key pins is deleted,
/// or when a table reads back anything but its acknowledged rows once.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn retirement_waits_for_the_oldest_unflushed_key_across_an_abrupt_restart() {
    let mut cluster = WyrdTestCluster::start_spec(
        BifrostClusterSpec::one_mixed().with_scribe_geometry_for_test(two_shard_geometry()),
    )
    .await
    .expect("the one-pod mixed cluster starts");
    let tenant = cluster.data_tenant_id();
    let (quiet_name, busy_name) = (
        name_on(tenant, "retire_quiet", QUIET_SHARD, CAP_SHARDS),
        name_on(tenant, "retire_busy", BUSY_SHARD, CAP_SHARDS),
    );
    let quiet_batch = uuid::Uuid::now_v7();
    let quiet_rows: Vec<i64> = (0..100).collect();
    let busy_batches: Vec<uuid::Uuid> = (0..BUSY_BATCHES).map(|_| uuid::Uuid::now_v7()).collect();
    let mut busy_rows = Vec::new();

    let (node, key, quiet, busy, pinned) = {
        let server = cluster.server(0).expect("the mixed pod is running");
        let quiet = register_table(server, tenant, BifrostNamespace::Datasets, &quiet_name).await;
        let busy = register_table(server, tenant, BifrostNamespace::Datasets, &busy_name).await;
        // One credential across the restart: a batch's identity includes its
        // writer, so a retry is the same batch only from the same principal.
        let key = tenant_key(server, tenant).await;
        let client = endpoint_client(server, &key);
        let root = server.scribe_wal_root_for_test().expect("a WAL root");
        append_values(&client, &quiet, quiet_batch, &quiet_rows)
            .await
            .expect("the quiet request is acknowledged");
        let pinned = wal_segments(root);
        for (batch, batch_id) in (0..).zip(&busy_batches) {
            let values = busy_values(batch);
            append_values(&client, &busy, *batch_id, &values)
                .await
                .expect("every busy request is acknowledged");
            busy_rows.extend_from_slice(&values);
        }

        let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");
        await_persistence_drained(&scribe).await;
        let written = wal_segments(root);
        scribe
            .retire_committed_for_test()
            .await
            .expect("the busy key's durable generations retire");
        assert!(
            writable_bytes(server, &quiet_name) > 0,
            "nothing may flush the quiet key in this case"
        );
        // The quiet key's earliest unflushed position is in the first
        // segment, so nothing from there on may retire.
        let retained = wal_segments(root);
        for segment in &written {
            assert!(
                retained.contains(segment),
                "{segment:?} is at or after the quiet key's unflushed record in {pinned:?} and \
                 must not retire"
            );
        }
        (server.node_id(), key, quiet, busy, pinned)
    };

    let roots = cluster
        .terminate_node_abruptly_for_test(node)
        .await
        .expect("the pod is terminated without a drain");
    cluster
        .restart_terminated_node_at_new_address(node, roots)
        .await
        .expect("a replacement pod restarts on the retained roots");
    let server = cluster.server(0).expect("the replacement pod is running");
    let client = endpoint_client(server, &key);
    busy_rows.sort_unstable();
    for (table, rows) in [(&quiet, &quiet_rows), (&busy, &busy_rows)] {
        assert_eq!(
            &sorted_values(&client, table).await,
            rows,
            "{table} reads back exactly its acknowledged rows after the abrupt restart"
        );
    }

    append_values(&client, &quiet, quiet_batch, &quiet_rows)
        .await
        .expect("a lost-response retry of the replayed quiet request is acknowledged");
    append_values(&client, &busy, busy_batches[0], &busy_values(0))
        .await
        .expect("a lost-response retry of a staged busy request is acknowledged");
    for (table, rows) in [(&quiet, &quiet_rows), (&busy, &busy_rows)] {
        assert_eq!(
            &sorted_values(&client, table).await,
            rows,
            "a retried accepted request adds no row to {table}"
        );
    }

    // Once the quiet key is in custody the same pass retires what it pinned.
    assert!(!pinned.is_empty(), "the quiet request wrote a segment");
    let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");
    scribe
        .flush_writable_for_test()
        .await
        .expect("every writable bucket freezes");
    await_persistence_drained(&scribe).await;
    scribe
        .retire_committed_for_test()
        .await
        .expect("the quiet key's durable generation retires");
    let retained = wal_segments(server.scribe_wal_root_for_test().expect("a WAL root"));
    assert!(
        pinned.iter().all(|segment| !retained.contains(segment)),
        "segments the flushed quiet key pinned must retire: {pinned:?} in {retained:?}"
    );
}
