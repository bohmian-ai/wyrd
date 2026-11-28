//! Every shard on one data volume writes one shared WAL stream.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::geometry::ScribeGeometry;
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
