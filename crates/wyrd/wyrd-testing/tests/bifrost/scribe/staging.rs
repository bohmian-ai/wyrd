//! Staged custody: accepted rows stage as footer-described runs and publish once.

use std::time::Duration;

use uuid::Uuid;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::file_list_writer::PublicationFenceBarrier;
use vala_bifrost_redux::scribe::geometry::{
    DEFAULT_GENERATION_MAX_AGE, DEFAULT_MEMTABLE_BUDGET_BYTES, DEFAULT_SHARD_COUNT,
    DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES, DEFAULT_WAL_SEGMENT_BYTES, ScribeGeometry,
};
use vala_bifrost_redux::scribe::hot_stage::KEY_STAGED_MEMBER;
use vala_bifrost_redux::scribe::persistence::PersistenceFaults;
use wyrd_testing::WyrdTestServer;

use super::support::{
    append_values, await_persistence_drained, endpoint_client, published_object_count,
    published_rows, register_table, sorted_values, tenant_key, unique_table,
};

/// Lists every file under the staging trees of `data_root`.
///
/// # Panics
///
/// Panics when the data root cannot be read.
fn staged_files(data_root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![data_root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("the data root is readable") {
            let path = entry.expect("a data root entry is readable").path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .components()
                .any(|part| part.as_os_str() == "scribe-stage")
            {
                files.push(path);
            }
        }
    }
    files
}

/// Small members stage as sorted Parquet runs only and publish once after a
/// restart.
///
/// Two below-target requests each freeze and stage on their own, while the
/// production dwell holds publication. Both are acknowledged and staged with
/// nothing published, and the staging tree holds only Parquet runs: a run's
/// footer carries its member facts, so before a claim forms every staged file
/// is a Parquet run.
/// After a restart on the retained root, the unclaimed runs come back as Ready
/// members, publish as one object, and read back every row exactly once.
///
/// # Panics
///
/// Panics when the server cannot start or restart, an append or read fails,
/// anything publishes before the restart, a staged file is not a Parquet run
/// before any claim forms, or the rows do not publish once as one object.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn small_members_stage_as_footer_runs_and_publish_once_after_restart() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder =
        || WyrdTestServer::builder().with_durable_bifrost_data_root(data_root.path().to_path_buf());
    let server = builder()
        .start_bound()
        .await
        .expect("the pod starts on a durable data root");
    let tenant = server.data_tenant_id();
    let name = unique_table("staged_small");
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");

    let members: [Vec<i64>; 2] = [(0..50).collect(), (50..100).collect()];
    for rows in &members {
        append_values(&client, &table, Uuid::now_v7(), rows)
            .await
            .expect("the small request is acknowledged");
        scribe
            .flush_writable_for_test()
            .await
            .expect("every writable bucket freezes");
        await_persistence_drained(&scribe).await;
    }
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        0,
        "dwell holds publication of below-target members"
    );
    let staged = staged_files(data_root.path());
    assert!(!staged.is_empty(), "both members are staged: {staged:?}");
    // Before any claim forms, a run's footer is the member's only durable
    // description: bifrost-design.md allows no per-member record file.
    let not_runs: Vec<_> = staged
        .iter()
        .filter(|path| {
            let bytes = std::fs::read(path).expect("a staged file is readable");
            !(bytes.starts_with(b"PAR1") && bytes.ends_with(b"PAR1"))
        })
        .collect();
    assert!(
        not_runs.is_empty(),
        "before any claim forms, every staged file is a Parquet run: {not_runs:?}"
    );
    drop(scribe);

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    server
        .flush_bifrost()
        .await
        .expect("the restored runs publish");
    assert_eq!(
        published_object_count(&server, tenant, BifrostNamespace::Datasets, &name).await,
        1,
        "the restored runs publish as one object"
    );
    assert_eq!(
        sorted_values(&client, &table).await,
        (0..100).collect::<Vec<i64>>(),
        "every accepted row reads back exactly once"
    );
    server.shutdown().await.expect("the server drains cleanly");
}

/// Staging dwell short enough that the lifecycle tick claims the members
/// itself, which is the publication a restart interrupts.
const DWELL: Duration = Duration::from_secs(2);

/// Upper bound on the tick claiming the members and reaching the barrier.
const CLAIM_DEADLINE: Duration = Duration::from_secs(30);

/// Where the lifecycle tick's publication is when the pod restarts.
#[derive(Clone, Copy, Debug)]
enum Interrupted {
    /// The claim formed and its runs merged; nothing committed.
    BeforeCommit,
    /// The fenced file-list commit landed; the claim never learned it.
    AfterCommit,
}

/// A crash that leaves a key's later generation staged while an earlier one
/// exists only in the WAL loses no row.
///
/// Two staging workers let a key's generations stage together. The first
/// generation is held before it creates anything on the staging volume, and
/// the second encodes and syncs its runs and then waits for it. The pod restarts in that state. After the restart every accepted
/// row of both requests reads back exactly once.
///
/// # Panics
///
/// Panics when the server cannot start or restart, an append or read fails,
/// either generation never reaches its held state, or a row is lost or
/// duplicated.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn a_later_generation_staged_before_an_unstaged_one_loses_no_row_after_restart() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let faults = PersistenceFaults::default();
    let builder = || {
        WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
            .with_scribe_persistence_faults_for_test(faults.clone())
            .with_scribe_persistence_cpu_threads_for_test(2)
    };
    let server = builder()
        .start_bound()
        .await
        .expect("the pod starts on a durable data root");
    let tenant = server.data_tenant_id();
    let name = unique_table("unstaged_predecessor");
    faults.target_table_for_test(name.clone());
    faults.hold_next_stage_for_test();
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");
    append_values(
        &client,
        &table,
        Uuid::now_v7(),
        &(0..50).collect::<Vec<i64>>(),
    )
    .await
    .expect("the first request is acknowledged");
    scribe
        .flush_writable_for_test()
        .await
        .expect("the first generation freezes");
    tokio::time::timeout(CLAIM_DEADLINE, faults.wait_for_held_stage_for_test())
        .await
        .expect("the first generation is held before it stages");
    append_values(
        &client,
        &table,
        Uuid::now_v7(),
        &(50..100).collect::<Vec<i64>>(),
    )
    .await
    .expect("the second request is acknowledged");
    scribe
        .flush_writable_for_test()
        .await
        .expect("the second generation freezes");
    tokio::time::timeout(
        CLAIM_DEADLINE,
        faults.wait_for_predecessor_waits_for_test(1),
    )
    .await
    .expect("the second generation stages and waits for the first");
    drop(scribe);

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    assert_eq!(
        sorted_values(&client, &table).await,
        (0..100).collect::<Vec<i64>>(),
        "every accepted row of both generations reads back exactly once"
    );
    server.shutdown().await.expect("the server drains cleanly");
}

/// Which kind of claim the restart interrupts.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// Two small staged members the lifecycle tick claims after the dwell.
    Staged,
    /// One target-size generation published as its own direct claim.
    Direct,
}

/// A publication interrupted by a restart, before or after its fenced commit,
/// resumes from the claim's durable record and publishes every row once.
///
/// A staged claim is two small members the lifecycle tick claims after the
/// dwell; a direct claim is one target-size request. Either pauses at the
/// publication barrier, and the pod then restarts on its retained root. Before
/// the commit, the restarted pod resumes the claim and publishes it as one
/// object. After the commit, the publication is uncertain to the claim, and the
/// restarted pod reconciles it against `file_list`: the committed objects are
/// kept as they were, not published again.
///
/// # Panics
///
/// Panics when the server cannot start or restart, an append or read fails,
/// the tick never reaches the barrier, or a row is lost, duplicated, or
/// published under a second identity.
async fn interrupted_publication_resumes_once_after_restart(
    shape: Shape,
    interrupted: Interrupted,
) {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let geometry = match shape {
        Shape::Staged => ScribeGeometry::new(
            DEFAULT_SHARD_COUNT,
            DEFAULT_WAL_SEGMENT_BYTES,
            DEFAULT_MEMTABLE_BUDGET_BYTES,
            DWELL,
            None,
            None,
            DEFAULT_STAGING_TARGET_FILE_SIZE_BYTES,
        ),
        Shape::Direct => ScribeGeometry::for_memtable_budget(
            DIRECT_LARGE_BYTES,
            DIRECT_LARGE_BYTES,
            DEFAULT_GENERATION_MAX_AGE,
            DIRECT_TARGET_BYTES,
        ),
    }
    .expect("the geometry is valid");
    let faults = PersistenceFaults::default();
    let builder = || {
        WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
            .with_scribe_geometry_for_test(geometry)
            .with_scribe_persistence_faults_for_test(faults.clone())
    };
    let server = builder()
        .start_bound()
        .await
        .expect("the pod starts on a durable data root");
    let tenant = server.data_tenant_id();
    let name = unique_table("interrupted_claim");
    let barrier = PublicationFenceBarrier::for_table(&name);
    faults.pause_next_publication(barrier.clone());
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let mut expected: Vec<i64> = match shape {
        Shape::Staged => {
            let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");
            for rows in [(0..50).collect::<Vec<i64>>(), (50..100).collect()] {
                append_values(&client, &table, Uuid::now_v7(), &rows)
                    .await
                    .expect("the small request is acknowledged");
                scribe
                    .flush_writable_for_test()
                    .await
                    .expect("every writable bucket freezes");
                await_persistence_drained(&scribe).await;
            }
            (0..100).collect()
        }
        Shape::Direct => {
            let values: Vec<i64> = (0..DIRECT_ROWS)
                .map(|row| row.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64.cast_signed()))
                .collect();
            append_values(&client, &table, Uuid::now_v7(), &values)
                .await
                .expect("the target-size request is acknowledged");
            values
        }
    };
    expected.sort_unstable();

    tokio::time::timeout(CLAIM_DEADLINE, barrier.wait_before_publication())
        .await
        .expect("the claim reaches its commit");
    let committed = match interrupted {
        Interrupted::BeforeCommit => Vec::new(),
        Interrupted::AfterCommit => {
            barrier.release_before_publication();
            tokio::time::timeout(CLAIM_DEADLINE, barrier.wait_after_publication())
                .await
                .expect("the fenced commit lands");
            server
                .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
                .await
                .expect("published hot files are inspectable")
        }
    };
    let identity = |files: &[wyrd_testing::server::PublishedHotFileInspection]| {
        files
            .iter()
            .map(|file| (file.id, file.object_key.clone(), file.file_checksum.clone()))
            .collect::<Vec<_>>()
    };

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    server
        .flush_bifrost()
        .await
        .expect("the interrupted claim finishes");
    let published = server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
        .await
        .expect("published hot files are inspectable");
    assert_eq!(
        published.iter().map(|file| file.row_count).sum::<u64>(),
        expected.len() as u64,
        "every accepted row publishes exactly once ({shape:?}, {interrupted:?})"
    );
    if matches!(shape, Shape::Staged) {
        assert_eq!(published.len(), 1, "the claim publishes as one object");
    }
    if matches!(interrupted, Interrupted::AfterCommit) {
        assert_eq!(
            identity(&published),
            identity(&committed),
            "the uncertain publication is reconciled, not published again"
        );
    }
    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "every accepted row reads back exactly once"
    );
    server.shutdown().await.expect("the server drains cleanly");
}

/// A claim the restart interrupts before its commit resumes as itself.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn a_claim_interrupted_before_its_commit_publishes_once_after_restart() {
    interrupted_publication_resumes_once_after_restart(Shape::Staged, Interrupted::BeforeCommit)
        .await;
}

/// A publication whose commit landed but whose claim never recorded it is
/// reconciled after the restart rather than published again.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn an_uncertain_publication_is_reconciled_once_after_restart() {
    interrupted_publication_resumes_once_after_restart(Shape::Staged, Interrupted::AfterCommit)
        .await;
}

/// A direct claim the restart interrupts before its commit publishes its rows
/// once, from its durable publication manifest, and replay does not restore
/// them a second time.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn a_direct_claim_interrupted_before_its_commit_publishes_once_after_restart() {
    interrupted_publication_resumes_once_after_restart(Shape::Direct, Interrupted::BeforeCommit)
        .await;
}

/// A direct claim whose commit landed but was never recorded is reconciled
/// after the restart, not published again.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn an_uncertain_direct_publication_is_reconciled_once_after_restart() {
    interrupted_publication_resumes_once_after_restart(Shape::Direct, Interrupted::AfterCommit)
        .await;
}

/// Hot object target for the direct case: one request of [`DIRECT_ROWS`]
/// incompressible values, with the columns the server stamps on every row,
/// passes it.
const DIRECT_TARGET_BYTES: u64 = 1024 * 1024;

/// WAL segment and memtable budget for the direct case: far above what it
/// writes, so only the key's own target freezes it.
const DIRECT_LARGE_BYTES: u64 = 256 * 1024 * 1024;

/// Rows in the direct-case request.
const DIRECT_ROWS: i64 = 65_536;

/// Rows the one-object direct case writes: more than one 102,400-row encoder
/// candidate, so a key encoded candidate by candidate would publish several
/// objects.
const ONE_OBJECT_ROWS: i64 = 2 * DIRECT_ROWS;

/// Rows of the one-object case's first request, which stays under
/// [`ONE_OBJECT_TARGET_BYTES`] so the key freezes only on the second.
const ONE_OBJECT_FIRST_ROWS: usize = 32_768;

/// Hot object target for the one-object case: above the first request's
/// retained bytes with the stamped columns (about 7.6 MB) and below both
/// requests' (about 30 MB).
const ONE_OBJECT_TARGET_BYTES: u64 = 16 * 1024 * 1024;

/// Lists the staged runs whose footer facts name `table_name`.
///
/// # Panics
///
/// Panics when a staged run's footer cannot be read.
fn runs_naming(data_root: &std::path::Path, table_name: &str) -> Vec<std::path::PathBuf> {
    use parquet::file::reader::{FileReader as _, SerializedFileReader};
    staged_files(data_root)
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "parquet")
        })
        .filter(|path| {
            let file = std::fs::File::open(path).expect("a staged run opens");
            let reader = SerializedFileReader::new(file).expect("a staged run has a footer");
            reader
                .metadata()
                .file_metadata()
                .key_value_metadata()
                .into_iter()
                .flatten()
                .filter(|entry| entry.key == KEY_STAGED_MEMBER)
                .any(|entry| {
                    entry
                        .value
                        .as_deref()
                        .is_some_and(|facts| facts.contains(table_name))
                })
        })
        .collect()
}

/// A key frozen at the hot object target publishes as one object of its own
/// claim, with no local run, and its rows stay readable once each across a
/// restart.
///
/// Two requests fill the key past its 16 MiB target, so it freezes on size
/// holding two stored batches whose rows span two encoder candidates. The
/// publication pauses at its fenced commit, where its rows still hold
/// immutable memory and so count against the memtable budget; at that moment no staged run names
/// the table, because a target-size key is encoded straight from its frozen
/// rows into the one object it publishes. After the commit the rows read back
/// once, and again after a restart.
///
/// # Panics
///
/// Panics when the server cannot start or restart, an append or read fails,
/// the publication never reaches its commit, a staged run names the table,
/// the claim publishes more than one object, or a row is lost or duplicated.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn a_target_size_key_publishes_without_a_local_run() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let geometry = ScribeGeometry::for_memtable_budget(
        DIRECT_LARGE_BYTES,
        DIRECT_LARGE_BYTES,
        DEFAULT_GENERATION_MAX_AGE,
        ONE_OBJECT_TARGET_BYTES,
    )
    .expect("the direct geometry is valid");
    let faults = PersistenceFaults::default();
    let builder = || {
        WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
            .with_scribe_geometry_for_test(geometry)
            .with_scribe_persistence_faults_for_test(faults.clone())
    };
    let server = builder()
        .start_bound()
        .await
        .expect("the pod starts on a durable data root");
    let tenant = server.data_tenant_id();
    let name = unique_table("direct_claim");
    let barrier = PublicationFenceBarrier::for_table(&name);
    faults.pause_next_publication(barrier.clone());
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);

    let mut expected: Vec<i64> = (0..ONE_OBJECT_ROWS)
        .map(|row| row.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64.cast_signed()))
        .collect();
    let (first, second) = expected.split_at(ONE_OBJECT_FIRST_ROWS);
    for request in [first, second] {
        append_values(&client, &table, Uuid::now_v7(), request)
            .await
            .expect("the request is acknowledged");
    }
    expected.sort_unstable();
    tokio::time::timeout(CLAIM_DEADLINE, barrier.wait_before_publication())
        .await
        .expect("the target-size key reaches its fenced commit");
    let runs = runs_naming(data_root.path(), &name);
    assert!(
        runs.is_empty(),
        "a target-size key publishes without a local run: {runs:?}"
    );
    barrier.release_before_publication();
    tokio::time::timeout(CLAIM_DEADLINE, barrier.wait_after_publication())
        .await
        .expect("the fenced commit lands");
    barrier.release_after_publication();
    server.flush_bifrost().await.expect("the claim settles");
    let objects = server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
        .await
        .expect("published hot files are inspectable");
    assert_eq!(
        objects.len(),
        1,
        "a direct claim publishes exactly one object"
    );
    assert_eq!(
        objects[0].row_count,
        expected.len() as u64,
        "the direct claim publishes every row once"
    );
    assert_eq!(sorted_values(&client, &table).await, expected);

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    server
        .flush_bifrost()
        .await
        .expect("nothing is left to publish");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        expected.len() as u64,
        "the restart publishes nothing again"
    );
    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "every accepted row reads back exactly once after the restart"
    );
    server.shutdown().await.expect("the server drains cleanly");
}
