//! Generations sealed on a multi-shard pod publish their objects exactly once.

use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::geometry::ScribeGeometry;

use super::support::{
    append_values, published_rows, register_table, sorted_values,
    start_scribe_server_with_geometry, tenant_client, unique_table,
};

/// Shards the pod runs for this case.
///
/// The default pod runs one shard, so this is the journey that proves
/// publication on a multi-shard pod.
const SHARD_COUNT: usize = 4;

/// Rows appended in one public request.
///
/// Sized so the encoded Arrow IPC envelope stays far below the production
/// ingest request ceiling while the case still reaches its row target in a
/// bounded number of requests.
const ROWS_PER_BATCH: i64 = 6_000;

/// Public requests the case sends.
///
/// `BATCHES * ROWS_PER_BATCH` passes the retired 131,072-row group bound, so a
/// writer still rolling groups at that size would close a second group here.
const BATCHES: i64 = 24;

/// Rows one Parquet row group holds before the writer rolls.
///
/// The shared writer recipe keeps parquet-rs's row ceiling beside its soft
/// 128 MiB encoded target; these tiny rows stay far below that target, so the
/// row ceiling alone decides how few groups a packed object needs.
const ROW_GROUP_ROWS: u64 = parquet::file::properties::DEFAULT_MAX_ROW_GROUP_ROW_COUNT as u64;

/// One publication covers a table's generations exactly once, in packed
/// objects.
///
/// Every batch of the table routes to its key's one shard, where its rows are
/// staged as many runs. A publication assembles those runs into hot objects.
/// Three things have to hold at once: every run's rows reach exactly one
/// published object, every object packs its runs into the fewest row groups
/// its rows allow, and a second publication pass finds nothing left to do.
///
/// The group count is asserted exactly. A claim merges many staged runs, most
/// of them far smaller than a group; writing one group per run would make the
/// footer grow with the number of runs merged instead of with the object's
/// size. The fewest-groups-its-rows-allow form is the one that separates packed
/// groups from per-run groups, and it reads the sealed footer's split offsets
/// rather than trusting the object count.
///
/// The pod runs [`SHARD_COUNT`] shards and the case drives real appends
/// through the production router, so the publication it proves is the one a
/// multi-shard pod performs rather than a single-shard special case.
///
/// # Panics
///
/// Panics when a public append or read fails, when a published object closed
/// with a non-ascending or unpacked set of row groups, when the published
/// objects do not account for exactly the acknowledged rows, or when a second
/// publication pass republishes them.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn scribe_multi_shard_generations_publish_packed_objects_once() {
    let server = start_scribe_server_with_geometry(
        ScribeGeometry::default()
            .with_shard_count(SHARD_COUNT)
            .expect("four shards is a valid geometry"),
    )
    .await;
    let tenant = server.data_tenant_id();
    let name = unique_table("cross_shard");
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let client = tenant_client(&server, tenant).await;

    let mut expected = Vec::new();
    for batch in 0..BATCHES {
        let start = batch * ROWS_PER_BATCH;
        let rows: Vec<i64> = (start..start + ROWS_PER_BATCH).collect();
        append_values(&client, &table, uuid::Uuid::now_v7(), &rows)
            .await
            .expect("every batch is acknowledged");
        expected.extend_from_slice(&rows);
    }
    expected.sort_unstable();

    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "every writable generation must be readable before publication"
    );

    server
        .flush_bifrost()
        .await
        .expect("the generations publish");
    let published = server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
        .await
        .expect("published hot files are inspectable");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        expected.len() as u64,
        "the published objects must account for exactly the acknowledged rows"
    );
    let distinct_objects = published
        .iter()
        .map(|file| file.object_key.as_str())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        distinct_objects.len(),
        published.len(),
        "no two published rows may name the same object"
    );
    let distinct_checksums = published
        .iter()
        .map(|file| file.file_checksum.as_str())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        distinct_checksums.len(),
        published.len(),
        "two published objects with identical bytes would mean one was published twice"
    );
    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "published objects must read back exactly the acknowledged rows"
    );

    for file in &published {
        let offsets = file
            .promotion_record
            .data_file
            .split_offsets
            .as_deref()
            .expect("a Parquet object carries split offsets");
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "row-group offsets must be strictly ascending in {}: {offsets:?}",
            file.object_key
        );
        let rows = file.promotion_record.data_file.record_count;
        assert_eq!(
            offsets.len() as u64,
            rows.div_ceil(ROW_GROUP_ROWS),
            "a published object must hold the fewest groups its {rows} rows allow, \
             not one per input run, in {}: {offsets:?}",
            file.object_key
        );
    }

    // A second pass has nothing left to publish: the same rows, the same
    // objects, and the same durable file-list identities.
    server
        .flush_bifrost()
        .await
        .expect("a second publication pass succeeds");
    let republished = server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
        .await
        .expect("published hot files are inspectable");
    assert_eq!(
        republished.iter().map(|file| file.id).collect::<Vec<_>>(),
        published.iter().map(|file| file.id).collect::<Vec<_>>(),
        "a second publication pass may not republish an already published claim"
    );
    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "a second publication pass may not change what the table reads back"
    );

    server.shutdown().await.expect("the server drains cleanly");
}
