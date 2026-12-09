use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::memory::MemoryCategory;
use vala_bifrost_redux::scribe::persistence::PersistenceFaults;
use wyrd_spec::DataTenantId;
use wyrd_testing::WyrdTestServer;

use super::support::{
    append_values, published_rows, register_table, sorted_values, tenant_client, unique_table,
};

/// Failure, retry, and replay never change row identity.
///
/// Three things can make a Scribe pod write a row twice or lose one: a client
/// that resends the same batch, a publication that fails partway, and a
/// publication that actually committed while the caller was told it did not.
/// This owner drives all three against one table and holds the same invariant
/// across every one of them — a strict public read returns exactly the rows the
/// client sent, once each, and the published objects account for exactly those
/// rows.
///
/// The failure injection is at the two real publication seams: the object write
/// (nothing committed) and the response after `COMMIT` (committed, but the
/// caller cannot know it). The second is the harder one: a retry must reconcile
/// the already-identical publication rather than publish the same members
/// again.
///
/// # Panics
///
/// Panics when a public append or read fails, when a failed publication loses
/// rows or publishes anyway, when a retried publication duplicates rows, or
/// when a replayed batch adds rows a second time.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn scribe_failure_retry_replay_remain_atomic() {
    let faults = PersistenceFaults::default();
    let server = WyrdTestServer::builder()
        .with_scribe_persistence_faults_for_test(faults.clone())
        .start_bound()
        .await
        .expect("the Scribe production harness starts with publication faults");
    let tenant = server.data_tenant_id();
    let name = unique_table("retry_replay");
    faults.target_table_for_test(&name);
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let client = tenant_client(&server, tenant).await;

    // A client that resends the identical batch is retrying, not writing more.
    let first_batch = uuid::Uuid::now_v7();
    let first: Vec<i64> = (0..32).collect();
    append_values(&client, &table, first_batch, &first)
        .await
        .expect("the first append is acknowledged");
    append_values(&client, &table, first_batch, &first)
        .await
        .expect("an identical replayed batch is acknowledged");
    assert_eq!(
        sorted_values(&client, &table).await,
        first,
        "a replayed batch must not duplicate its rows at the live source"
    );

    // A publication whose object write fails must leave the rows exactly where
    // they were: readable, unpublished, and still owned by Scribe.
    faults.fail_next_object_write();
    server
        .flush_bifrost()
        .await
        .expect_err("a failed object write fails the publication");
    assert_eq!(
        sorted_values(&client, &table).await,
        first,
        "a failed publication may not lose or duplicate an acknowledged row"
    );
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        0,
        "a publication that failed its object write may not commit a hot object"
    );

    // The retry publishes those same rows exactly once.
    server
        .flush_bifrost()
        .await
        .expect("the retry publishes the retained members");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        first.len() as u64,
        "the retry must publish the retained rows exactly once"
    );
    assert_eq!(
        sorted_values(&client, &table).await,
        first,
        "the published objects must read back exactly the acknowledged rows"
    );

    // Ambiguity: the fenced transaction commits and the caller is told it
    // failed. The rows are already published, so the retry must reconcile the
    // identical publication instead of committing it a second time.
    let second_batch = uuid::Uuid::now_v7();
    let second: Vec<i64> = (100..132).collect();
    append_values(&client, &table, second_batch, &second)
        .await
        .expect("the second append is acknowledged");
    let mut expected: Vec<i64> = first.iter().chain(second.iter()).copied().collect();
    expected.sort_unstable();

    let files_before = published_generations(&server, tenant, &name).await;
    faults.fail_next_post_commit_response();
    let ambiguous = server
        .flush_bifrost()
        .await
        .expect_err("the committed publication's lost response must surface as a failure");
    // The seam under test only exists when the injected fault actually fires:
    // an ordinary successful publication would satisfy every remaining
    // assertion in this block while proving nothing about uncertain commits.
    assert!(
        ambiguous
            .to_string()
            .contains("test client lost the committed publication response"),
        "the armed flush must return the injected unknown-commit outcome, not a \
         different failure: {ambiguous:?}"
    );

    // The transaction did commit. Its rows must already be durable, once each,
    // even though the caller was told the publication failed.
    let committed = server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
        .await
        .expect("published hot files are inspectable after the lost response");
    assert_eq!(
        committed.iter().map(|file| file.row_count).sum::<u64>(),
        expected.len() as u64,
        "the committed-but-unacknowledged publication must be durably visible exactly once"
    );
    assert_eq!(
        committed.len(),
        files_before + 1,
        "one committed publication is exactly one durable published generation"
    );
    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "an ambiguous publication may not change which rows are readable"
    );

    server
        .flush_bifrost()
        .await
        .expect("the retry reconciles the identical publication and succeeds");
    let reconciled = server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
        .await
        .expect("published hot files are inspectable after reconciliation");
    assert_eq!(
        reconciled
            .iter()
            .map(|file| (file.id, file.object_key.clone(), file.file_checksum.clone()))
            .collect::<Vec<_>>(),
        committed
            .iter()
            .map(|file| (file.id, file.object_key.clone(), file.file_checksum.clone()))
            .collect::<Vec<_>>(),
        "reconciliation must retain the committed object identities rather than \
         publishing the same members again"
    );
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        expected.len() as u64,
        "an ambiguous publication and its retry must publish each row exactly once"
    );
    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "reconciliation must leave the public read exactly as the client was acknowledged"
    );
    assert_no_leaked_scribe_ownership(&server, "ambiguous publication reconciliation").await;

    // Replaying the very first batch after it was published adds nothing. The
    // durable batch fence already owns that identity, so the append is either
    // acknowledged as a duplicate or refused; neither may write the rows again.
    let replayed = append_values(&client, &table, first_batch, &first).await;
    server
        .flush_bifrost()
        .await
        .expect("the replayed batch flushes");
    // A refused duplicate may not cost the tenant its lane.
    let third_batch = uuid::Uuid::now_v7();
    let third: Vec<i64> = (200..204).collect();
    append_values(&client, &table, third_batch, &third)
        .await
        .unwrap_or_else(|error| {
            panic!("a new batch is still accepted after replay {replayed:?}: {error:?}")
        });
    expected.extend_from_slice(&third);
    expected.sort_unstable();
    server
        .flush_bifrost()
        .await
        .expect("the following batch publishes");
    assert_eq!(
        sorted_values(&client, &table).await,
        expected,
        "replaying a published batch must not resurrect its rows"
    );
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        expected.len() as u64,
        "replaying a published batch must not publish its rows again"
    );

    server.shutdown().await.expect("the server drains cleanly");
}

/// Counts the generations one logical table has durably published.
///
/// A file-list commit is lineage, not audit: Scribe publication evaluates no
/// principal permission, so the only truthful record that a generation became
/// visible is the published file row it committed. Counting those rows is how a
/// case distinguishes "the retry reconciled the identical publication" from
/// "the retry published a second time under a new identity".
///
/// # Panics
/// Panics when the published hot-file rows cannot be read.
async fn published_generations(server: &WyrdTestServer, tenant: DataTenantId, name: &str) -> usize {
    server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), name)
        .await
        .expect("published hot files are inspectable")
        .len()
}

/// Asserts a settled Scribe retains no staged, claim, or scratch ownership.
///
/// After a publication settles — whether it committed cleanly or reconciled an
/// uncertain one — every generation the pod reserved must be released. Bytes
/// still charged to the generation ledger are a leak that no row-count
/// assertion can see, because the rows themselves are correct either way.
///
/// The reads just before this check stage audit decisions that the outbox
/// inserts into `audit_log` through this Scribe, and each committed object
/// stages its `storage.objects` row there. The check settles the audit, then
/// requires every active and immutable byte the ledger charges to be held by an
/// engine-owned bucket, so any byte the publication left behind still fails it.
///
/// # Panics
///
/// Panics when the outbox does not settle, when the Scribe cannot be
/// inspected, or when any active or immutable generation byte is not held by an
/// engine-owned bucket.
async fn assert_no_leaked_scribe_ownership(server: &WyrdTestServer, boundary: &str) {
    server
        .await_audit_retained()
        .await
        .expect("staged audit decisions settle");
    let snapshot = server
        .scribe_inspection_snapshot()
        .expect("the production Scribe exposes its observation snapshot");
    let audit = snapshot
        .memory_by_bucket
        .iter()
        .filter(|bucket| super::support::engine_owned(&bucket.seal_key.table));
    let (writable, immutable) = audit.fold((0, 0), |(writable, immutable), bucket| {
        (
            writable + bucket.writable_bytes,
            immutable + bucket.immutable_bytes,
        )
    });
    let memory = &snapshot.memory_by_category;
    for (category, audit_bytes) in [
        (MemoryCategory::Active, writable),
        (MemoryCategory::Immutable, immutable),
    ] {
        assert_eq!(
            memory[category as usize], audit_bytes,
            "{boundary} must retain no {category:?} generation bytes beyond engine-owned tables: \
             {memory:?} buckets {:?}",
            snapshot.memory_by_bucket
        );
    }
}
