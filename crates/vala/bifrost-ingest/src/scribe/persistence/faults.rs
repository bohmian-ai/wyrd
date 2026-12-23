//! Test-tier persistence fault injection and progress probes.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use crate::scribe::file_list_writer;

/// Test-tier one-shot failures for the concrete persistence seams.
#[derive(Debug, Clone, Default)]
pub struct PersistenceFaults {
    /// One-shot failure of the next object-store write, before it mutates storage.
    object_write: Arc<AtomicBool>,
    /// Object-write attempts left until the armed one fails; zero arms nothing.
    object_write_failure_countdown: Arc<AtomicUsize>,
    /// One-shot failure of the next file-list SQL commit after it is staged.
    sql_commit: Arc<AtomicBool>,
    /// One-shot error returned after the next publication COMMIT succeeds.
    post_commit_client_error: Arc<AtomicBool>,
    /// One-shot failure of a claim's retirement after its commit landed.
    claim_retirement: Arc<AtomicBool>,
    /// Delay, in milliseconds, applied to an object write once the per-write
    /// delays are used up.
    object_write_delay_ms: Arc<AtomicU64>,
    /// Per-write delays, in milliseconds, consumed in order before the fixed delay.
    object_write_delays_ms: Arc<Mutex<Vec<u64>>>,
    /// Object writes currently in flight.
    object_write_active: Arc<AtomicUsize>,
    /// Highest number of object writes observed in flight together.
    max_object_write_active: Arc<AtomicUsize>,
    /// Delay, in milliseconds, applied inside every encode interval.
    encode_delay_ms: Arc<AtomicU64>,
    /// Parquet encode intervals currently entered.
    encode_active: Arc<AtomicUsize>,
    /// Highest number of encode intervals observed entered together.
    max_encode_active: Arc<AtomicUsize>,
    /// Most recent persistence error observed by the fixture.
    pub(super) last_error: Arc<Mutex<Option<String>>>,
    /// Next real writer-v2 publication paused on both sides of fenced SQL visibility.
    publication_barrier:
        Arc<Mutex<Option<crate::scribe::file_list_writer::PublicationFenceBarrier>>>,
    /// Claim-publication progress a test can await instead of polling.
    claim_probe: Arc<watch::Sender<ClaimPublicationProbe>>,
    /// Member-staging progress a test can await instead of polling.
    stage_probe: Arc<watch::Sender<StagePersistenceProbe>>,
    /// Logical table the claim faults and the published-claim probe select;
    /// `None` selects every table.
    target_table: Arc<Mutex<Option<String>>>,
}

/// Member-staging progress observed through [`PersistenceFaults`].
#[derive(Debug, Clone, Copy, Default)]
struct StagePersistenceProbe {
    /// Whether the next selected generation stops before it stages.
    hold_next: bool,
    /// Generations stopped before staging; they never resume.
    held: usize,
    /// Generations whose runs are durable and that wait for their predecessor.
    awaiting_predecessor: usize,
}

/// Claim-publication progress observed through [`PersistenceFaults`].
///
/// Every field only moves forward except `held`, which counts the claim
/// publications currently stopped at the object-write hold.
#[derive(Debug, Clone, Copy, Default)]
struct ClaimPublicationProbe {
    /// Whether claim object writes stop at the hold until released.
    hold: bool,
    /// Claim publications currently waiting at the hold.
    held: usize,
    /// Times an awaiting publisher waited for a claim another publication
    /// drives, including one holding every claim slot.
    claim_slot_waits: usize,
    /// Claims whose publication committed and settled.
    published_claims: usize,
}

impl PersistenceFaults {
    /// Scopes the claim faults and the published-claim probe to one table.
    ///
    /// Every audited call stages an `audit_log` row on the same pod, so its
    /// claim can become due on the tick that publishes the test's table. A
    /// scoped one-shot fault then fires only on the named table's claim, and
    /// [`Self::wait_for_published_claims_for_test`] counts only its claims.
    pub fn target_table_for_test(&self, table_name: impl Into<String>) {
        if let Ok(mut target) = self.target_table.lock() {
            *target = Some(table_name.into());
        }
    }

    /// Returns whether a claim for `table_name` is selected by the fault scope.
    fn targets(&self, table_name: &str) -> bool {
        self.target_table.lock().map_or(true, |target| {
            target.as_deref().is_none_or(|target| target == table_name)
        })
    }

    /// Stops every claim publication at its object write until
    /// [`Self::release_object_writes_for_test`].
    ///
    /// A held publication has already taken its claim slot and durably owns
    /// its members, so a test can arrange real contention for the slots.
    pub fn hold_object_writes_for_test(&self) {
        self.claim_probe.send_modify(|probe| probe.hold = true);
    }

    /// Lets every held claim publication, and every later one, continue.
    pub fn release_object_writes_for_test(&self) {
        self.claim_probe.send_modify(|probe| probe.hold = false);
    }

    /// Waits until at least `count` claim publications are stopped at the hold.
    pub async fn wait_for_held_object_writes_for_test(&self, count: usize) {
        let mut probe = self.claim_probe.subscribe();
        // The sender lives in `self`, so the channel cannot close while waiting.
        let _ = probe.wait_for(|probe| probe.held >= count).await;
    }

    /// Waits until a second publisher contends for the claim slots: either
    /// more than `budget` claim publications are held at once, or one waited
    /// for a claim another publication drives.
    pub async fn wait_for_claim_contention_for_test(&self, budget: usize) {
        let mut probe = self.claim_probe.subscribe();
        let _ = probe
            .wait_for(|probe| probe.held > budget || probe.claim_slot_waits > 0)
            .await;
    }

    /// Waits until at least `count` claims have committed and settled.
    pub async fn wait_for_published_claims_for_test(&self, count: usize) {
        let mut probe = self.claim_probe.subscribe();
        let _ = probe
            .wait_for(|probe| probe.published_claims >= count)
            .await;
    }

    /// Stops one claim publication at the hold while it is set.
    pub(super) async fn pass_object_write_hold(&self) {
        let mut probe = self.claim_probe.subscribe();
        if !probe.borrow_and_update().hold {
            return;
        }
        self.claim_probe.send_modify(|probe| probe.held += 1);
        let _ = probe.wait_for(|probe| !probe.hold).await;
        self.claim_probe.send_modify(|probe| probe.held -= 1);
    }

    /// Stops the next generation of the selected table before it creates its
    /// member directory, for good: the hold never releases, so the generation
    /// leaves nothing on the volume and only the WAL holds its rows, as when
    /// the process dies with the generation still queued.
    pub fn hold_next_stage_for_test(&self) {
        self.stage_probe.send_modify(|probe| probe.hold_next = true);
    }

    /// Waits until a generation is stopped by [`Self::hold_next_stage_for_test`].
    pub async fn wait_for_held_stage_for_test(&self) {
        let mut probe = self.stage_probe.subscribe();
        let _ = probe.wait_for(|probe| probe.held > 0).await;
    }

    /// Waits until at least `count` generations of selected tables have
    /// durable runs and wait for their predecessor to register.
    pub async fn wait_for_predecessor_waits_for_test(&self, count: usize) {
        let mut probe = self.stage_probe.subscribe();
        let _ = probe
            .wait_for(|probe| probe.awaiting_predecessor >= count)
            .await;
    }

    /// Stops a selected generation for good while the one-shot hold is armed.
    pub(super) async fn pass_stage_hold(&self, table_name: &str) {
        if !self.targets(table_name) {
            return;
        }
        let mut taken = false;
        self.stage_probe.send_if_modified(|probe| {
            taken = std::mem::take(&mut probe.hold_next);
            probe.held += usize::from(taken);
            taken
        });
        if taken {
            std::future::pending::<()>().await;
        }
    }

    /// Records a selected generation waiting for its predecessor to register.
    pub(super) fn note_predecessor_wait(&self, table_name: &str) {
        if self.targets(table_name) {
            self.stage_probe
                .send_modify(|probe| probe.awaiting_predecessor += 1);
        }
    }

    /// Records that a publisher waited for a claim another publication drives.
    pub(super) fn note_claim_slot_wait(&self) {
        self.claim_probe
            .send_modify(|probe| probe.claim_slot_waits += 1);
    }

    /// Records one committed and settled claim publication for a selected table.
    pub(super) fn note_claim_published(&self, table_name: &str) {
        if !self.targets(table_name) {
            return;
        }
        self.claim_probe
            .send_modify(|probe| probe.published_claims += 1);
    }

    /// Installs a two-phase barrier for the next actual writer-v2 publication.
    ///
    /// The selected publication pauses only after its durable local manifest
    /// exists, then again after its file-list transaction commits but before
    /// any local immutable cleanup or retirement can run.
    pub fn pause_next_publication(
        &self,
        barrier: crate::scribe::file_list_writer::PublicationFenceBarrier,
    ) {
        if let Ok(mut selected) = self.publication_barrier.lock() {
            *selected = Some(barrier);
        }
    }

    /// Fail the next object-store write before it mutates storage.
    pub fn fail_next_object_write(&self) {
        self.object_write.store(true, Ordering::Release);
    }

    /// Fails the one-based candidate object-write attempt selected by a test.
    pub fn fail_object_write_attempt_for_test(&self, attempt: usize) {
        self.object_write_failure_countdown
            .store(attempt, Ordering::Release);
    }

    /// Fail the next SQL commit after the file-list transaction is staged.
    pub fn fail_next_sql_commit(&self) {
        self.sql_commit.store(true, Ordering::Release);
    }

    /// Return an error after the next publication COMMIT actually succeeds.
    pub fn fail_next_post_commit_response(&self) {
        self.post_commit_client_error.store(true, Ordering::Release);
    }

    /// Fails the next claim publication after its fenced commit landed and
    /// its claim record names that commit, before any member is removed.
    pub fn fail_next_claim_retirement(&self) {
        self.claim_retirement.store(true, Ordering::Release);
    }

    /// Returns whether the claim-retirement failure is still armed, which
    /// means no publication has reached it yet.
    #[must_use]
    pub fn claim_retirement_failure_armed_for_test(&self) -> bool {
        self.claim_retirement.load(Ordering::Acquire)
    }

    /// Delay object writes and expose their maximum overlap for concurrency tests.
    pub fn set_object_write_delay_for_test(&self, delay: Duration) {
        self.object_write_delay_ms.store(
            delay.as_millis().try_into().unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    /// Set deterministic per-write delays consumed in order by object writes.
    pub fn set_object_write_delays_for_test(&self, delays: &[Duration]) {
        if let Ok(mut configured) = self.object_write_delays_ms.lock() {
            *configured = delays
                .iter()
                .map(|delay| delay.as_millis().try_into().unwrap_or(u64::MAX))
                .collect();
        }
    }

    /// Return the maximum number of object writes active at once.
    #[must_use]
    pub fn max_concurrent_object_writes_for_test(&self) -> usize {
        self.max_object_write_active.load(Ordering::Acquire)
    }

    /// Delays entered encode intervals so tests can prove real overlap.
    pub fn set_encode_delay_for_test(&self, delay: Duration) {
        self.encode_delay_ms.store(
            delay.as_millis().try_into().unwrap_or(u64::MAX),
            Ordering::Release,
        );
    }

    /// Returns the maximum number of Parquet encode intervals active together.
    #[must_use]
    pub fn max_concurrent_encodes_for_test(&self) -> usize {
        self.max_encode_active.load(Ordering::Acquire)
    }

    /// Enters the instrumented interval that owns an actual encode submission.
    pub(super) async fn begin_encode(&self) -> EncodeGuard {
        let active = self.encode_active.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_encode_active.fetch_max(active, Ordering::AcqRel);
        let delay = self.encode_delay_ms.load(Ordering::Acquire);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        EncodeGuard {
            active: Arc::clone(&self.encode_active),
        }
    }

    /// Return the most recent persistence error observed by a test fixture.
    #[must_use]
    pub fn last_error_for_test(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|value| value.clone())
    }

    /// Takes the one publication barrier assigned to the next reconciler call.
    pub(super) fn take_publication_barrier(
        &self,
        rows: &[file_list_writer::FileListArtifactInsert],
    ) -> Option<crate::scribe::file_list_writer::PublicationFenceBarrier> {
        let mut selected = self.publication_barrier.lock().ok()?;
        selected
            .as_ref()
            .is_some_and(|barrier| barrier.matches(rows))
            .then(|| selected.take())
            .flatten()
    }

    pub(super) async fn begin_object_write(&self) -> ObjectWriteGuard {
        let active = self.object_write_active.fetch_add(1, Ordering::AcqRel) + 1;
        let mut observed = self.max_object_write_active.load(Ordering::Acquire);
        while active > observed {
            match self.max_object_write_active.compare_exchange(
                observed,
                active,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => observed = current,
            }
        }
        let delay_ms = self
            .object_write_delays_ms
            .lock()
            .ok()
            .and_then(|mut delays| {
                let delay = delays.first().copied()?;
                delays.remove(0);
                Some(delay)
            })
            .unwrap_or_else(|| self.object_write_delay_ms.load(Ordering::Acquire));
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        ObjectWriteGuard {
            active: Arc::clone(&self.object_write_active),
        }
    }

    /// Consumes an armed object-write failure for a claim of a selected table.
    pub(super) fn take_object_write(&self, table_name: &str) -> bool {
        if !self.targets(table_name) {
            return false;
        }
        if self.object_write.swap(false, Ordering::AcqRel) {
            return true;
        }
        self.object_write_failure_countdown
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                if remaining > 0 {
                    Some(remaining - 1)
                } else {
                    None
                }
            })
            .is_ok_and(|remaining| remaining == 1)
    }

    pub(super) fn take_sql_commit(&self) -> bool {
        self.sql_commit.swap(false, Ordering::AcqRel)
    }

    /// Consumes an armed post-COMMIT response failure for a selected table.
    pub(super) fn take_post_commit_client_error(&self, table_name: &str) -> bool {
        self.targets(table_name) && self.post_commit_client_error.swap(false, Ordering::AcqRel)
    }

    /// Consumes the armed claim-retirement failure for a selected table.
    pub(super) fn take_claim_retirement(&self, table_name: &str) -> bool {
        self.targets(table_name) && self.claim_retirement.swap(false, Ordering::AcqRel)
    }
}

pub(super) struct ObjectWriteGuard {
    active: Arc<AtomicUsize>,
}

/// Test observation guard spanning one actual Parquet encode submission.
pub(super) struct EncodeGuard {
    /// Shared live encode count decremented at interval exit.
    active: Arc<AtomicUsize>,
}

impl Drop for EncodeGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for ObjectWriteGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}
