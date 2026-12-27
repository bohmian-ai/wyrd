//! Which exact File an accepted publication call stays bound to.

use std::sync::Arc;

use vala_verify::{PublicationAcceptance, PublicationBudget, PublicationCall};
use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::hosted::publications::Publications;
use wyrd_server_verification::hosted::workspace::Workspace;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{Producer, PublicationKind};

use super::{KEPT, Leased, call, put, rule};

/// A reclaimed call accepted with one File refuses every other File, even one
/// uploaded by the same tenant with the same bytes and digest.
///
/// The first claim uploads `report` and `copy` from identical bytes, so each
/// accepted entry holds its own File. After the reclaim, `copy`'s completed
/// descriptor is presented for the call that published `report`, first as
/// the exact descriptor and then as its `/work` path. Both are refused, the
/// accepted publications and revision stay as they were, and the original
/// call still answers its receipt, by descriptor and, with its scratch gone,
/// by path.
///
/// # Panics
/// Panics when the uploads share a descriptor, a substitute replays, the
/// accepted publications or revision change, or the original call loses its
/// receipt.
#[tokio::test(flavor = "multi_thread")]
async fn a_reclaimed_call_refuses_a_same_digest_file() {
    let work = tokio_util::task::TaskTracker::new();
    let leased = Leased::start().await;
    let limits = HostedLimits::default();
    let caller = leased.publisher([]);
    let step = TaskId::new("draft").expect("task");
    let producer = Producer::plain(&step, 1);
    let original_call = call("p1", &producer, "report");
    let workspace = Arc::new(Workspace::materialize(Vec::new(), limits, None).expect("workspace"));
    put(&workspace, "report.md", KEPT);
    put(&workspace, "copy.md", KEPT);
    let first = Publications::new(
        leased.server.state().verification_state(),
        &caller,
        &*leased.run,
        limits,
    );
    for (call, path) in [
        (&original_call, "/work/report.md"),
        (&call("p2", &producer, "copy"), "/work/copy.md"),
    ] {
        first
            .path(call, &workspace, path, &work)
            .await
            .expect("the file publishes");
    }
    leased.settled().await;

    let current = leased.reclaim().await;
    let accepted = current.publications(&step);
    let [original, substitute] = accepted.as_slice() else {
        panic!("both files are accepted: {accepted:?}");
    };
    let ([kept], [other]) = (original.objects.as_slice(), substitute.objects.as_slice()) else {
        panic!("each publication holds one File: {accepted:?}");
    };
    assert_eq!(
        (&other.sha256, other.size_bytes),
        (&kept.sha256, kept.size_bytes),
        "the uploads hold the same bytes"
    );
    assert_ne!(
        other.storage_path, kept.storage_path,
        "each upload is its own File"
    );
    let (revision, _) = leased.revision().await;

    let present = |objects| {
        current.accept_publication(
            PublicationCall {
                publication: &original.publication,
                call_id: &original.call_id,
                arguments: &original.arguments,
                objects,
                retained_bytes: original.retained_bytes,
            },
            PublicationBudget {
                max_count: limits.publications_max,
                max_bytes: limits.files_max_bytes,
            },
        )
    };
    assert_eq!(
        present(&substitute.objects),
        PublicationAcceptance::Conflict,
        "a same-digest upload is another File"
    );
    let reclaimed = Publications::new(
        leased.server.state().verification_state(),
        &caller,
        &*current,
        limits,
    );
    let refused = reclaimed
        .path(&original_call, &workspace, "/work/copy.md", &work)
        .await
        .expect_err("the call cannot take the other File by path");
    assert_eq!(rule(&refused), "publication_name");

    assert_eq!(
        present(&original.objects),
        PublicationAcceptance::Replayed(PublicationKind::File),
        "the original File replays"
    );
    std::fs::remove_file(workspace.work_dir().join("report.md")).expect("scratch is removed");
    assert_eq!(
        reclaimed
            .path(&original_call, &workspace, "/work/report.md", &work)
            .await
            .expect("the original call replays without scratch"),
        PublicationKind::File
    );
    leased.settled().await;
    let (after, state) = leased.revision().await;
    assert_eq!(after, revision, "no attempt accepts a revision");
    assert_eq!(
        state.publications, accepted,
        "the accepted Files are unchanged"
    );
    leased
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}
