//! Staged custody: accepted rows stage as footer-described runs and publish once.

use uuid::Uuid;
use vala_bifrost_redux::namespaces::BifrostNamespace;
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
