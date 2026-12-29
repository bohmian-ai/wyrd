//! Counters, faults, and pauses that let tests observe and order the
//! catalog's reads and edits.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

/// Catalog pins observed by production code paths during serialized tests.
///
/// Classification and execution each used to pin the catalog, costing every
/// query two round trips for one file list. This counter lets a test assert
/// that a locally led query pins exactly once per table.
pub(super) static TEST_SEALED_PIN_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Resets and returns the observed catalog-pin count for a serialized test.
pub fn reset_sealed_pin_count_for_test() -> usize {
    TEST_SEALED_PIN_COUNT.swap(0, Ordering::SeqCst)
}

/// Returns catalog pins observed since the last reset in a serialized test.
#[must_use]
pub fn sealed_pin_count_for_test() -> usize {
    TEST_SEALED_PIN_COUNT.load(Ordering::SeqCst)
}

/// Cut-read statements observed in serialized tests.
///
/// A successful query reads its whole cut in one statement and a metadata
/// `NotFound` race in exactly two, so the count is the observable that proves
/// neither per-table nor unbounded reads.
pub(super) static TEST_CUT_READS: AtomicUsize = AtomicUsize::new(0);

/// Cut metadata documents read from object storage, past the node's
/// metadata cache, in serialized tests.
pub(super) static TEST_METADATA_READS: AtomicUsize = AtomicUsize::new(0);

/// Resets and returns the cut metadata documents read from object storage.
pub fn reset_metadata_reads_for_test() -> usize {
    TEST_METADATA_READS.swap(0, Ordering::SeqCst)
}

/// Metadata reads still to be failed as object-store `NotFound`.
pub(super) static TEST_METADATA_NOT_FOUND_FAULTS: AtomicUsize = AtomicUsize::new(0);

/// Resets and returns the observed cut-read count.
pub fn reset_cut_reads_for_test() -> usize {
    TEST_CUT_READS.swap(0, Ordering::SeqCst)
}

/// One armed pause: whoever takes it signals the first notify, then waits on
/// the second.
pub(super) type TestPause = Mutex<Option<(Arc<Notify>, Arc<Notify>)>>;

/// Takes and honors the pause armed in `pause`, if any.
///
/// # Panics
/// Panics only if a thread panicked while holding the pause lock.
pub(super) async fn pause_for_test(pause: &TestPause) {
    let armed = pause
        .lock()
        .expect("a test pause lock is never poisoned")
        .take();
    if let Some((reached, release)) = armed {
        reached.notify_one();
        release.notified().await;
    }
}

/// The pause the next listening cut miss takes before it joins or opens a
/// read.
#[cfg(all(test, feature = "test-support"))]
pub(super) static TEST_ELECTION_PAUSE: TestPause = Mutex::new(None);

/// The pause the next shared cut read takes between its result and its cache
/// fill.
#[cfg(all(test, feature = "test-support"))]
pub(super) static TEST_READ_PAUSE: TestPause = Mutex::new(None);

/// Makes the next `count` cut metadata reads fail the way a removed
/// document does: by reading a location that does not exist.
///
/// Stands in for a catalog move whose superseded document was deleted between
/// cut read and the metadata read, which a test cannot place at that exact
/// point from outside the query.
pub fn inject_metadata_not_found_for_test(count: usize) {
    TEST_METADATA_NOT_FOUND_FAULTS.store(count, Ordering::SeqCst);
}

/// The pause armed by [`pause_next_alter_after_publication_for_test`]: the
/// alteration signals the first notify once its native publication is staged
/// in its tenant transaction, then waits on the second.
pub(super) static TEST_ALTER_PAUSE: TestPause = Mutex::new(None);

/// Pauses the next [`alter_table`](super::BifrostCatalog::alter_table) right after its native
/// publication is staged in its tenant transaction, before the control row,
/// notification, response, and commit.
///
/// The alteration notifies `published` and then waits for `release`, so a
/// test can place a competing edit, or drop the edit, at exactly that point.
///
/// # Panics
/// Panics only if a thread panicked while holding the pause lock.
pub fn pause_next_alter_after_publication_for_test(published: Arc<Notify>, release: Arc<Notify>) {
    *TEST_ALTER_PAUSE
        .lock()
        .expect("the alteration pause lock is never poisoned") = Some((published, release));
}
