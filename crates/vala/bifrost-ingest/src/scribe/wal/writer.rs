//! Multi-shard WAL writer, segment rollover, recycling pool, and retention/retirement tracking.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(any(test, feature = "test-support"))]
use std::time::Instant;

#[cfg(any(test, feature = "test-support"))]
use bytes::Bytes;
use uuid::Uuid;

use crate::contracts::ScribeError;
#[cfg(any(test, feature = "test-support"))]
use crate::scribe::seal_key::SealKey;
use crate::stream_identity::StreamIdentity;
#[cfg(any(test, feature = "test-support"))]
use crate::tables::identity::ContentHasher;

#[cfg(test)]
use super::WAL_FAIL_RETAIN;
#[cfg(any(test, feature = "test-support"))]
use super::format::WalCommitIdentity;
#[cfg(test)]
use super::format::decode_append_frame;
use super::format::{
    FREE_SEGMENTS_PER_SHARD, PreparedWalAppend, SEGMENT_HEADER_SIZE, SegmentHeader, VOLUME_LANE,
    WalAppendResult, append_prepared_borrowed,
};
use super::reader::collect_segment_paths;
#[cfg(any(test, feature = "test-support"))]
use super::record_wal_fsync;
#[cfg(any(test, feature = "test-support"))]
use super::segment::WalFaults;
use super::segment::{WalSegment, WalSegmentRef};
use super::{WalConfig, WalLsn, wal_io_error};

/// WAL writer — owns one fixed set of shard streams with automatic rollover.
#[derive(Debug)]
pub struct WalWriter {
    base_dir: PathBuf,
    node_id: [u8; 16],
    writer_epoch: i64,
    shard_id: u8,
    next_lsn: Arc<AtomicU64>,
    segment_bytes: u64,
    states: Arc<Vec<Mutex<WalState>>>,
    /// Test-only sync fault injections shared across handles.
    #[cfg(any(test, feature = "test-support"))]
    faults: Arc<WalFaults>,
    /// Which shards still need each segment; deletion waits for all of them.
    retirement_refs: Arc<Mutex<SegmentOwners>>,
    /// Released segments whose deletion has not yet succeeded.
    ///
    /// A path lands here when it was still the current segment or its removal
    /// failed; every later deletion pass retries it, so releasing the last
    /// reference never loses the only record that the file must be removed.
    deferred_deletes: Arc<Mutex<BTreeSet<PathBuf>>>,
    /// Released-segment prefixes by shard directory, loaded from each shard
    /// manifest on first release. Each directory has its own lock, held
    /// across its manifest write, so shards advance their frontiers in
    /// parallel.
    frontiers: Arc<ShardEntries<ShardFrontier>>,
    /// Signalled after a persisted frontier advances, so receipt cleanup can
    /// delete the receipts it now covers without waiting for its cadence.
    frontier_advanced: Arc<tokio::sync::Notify>,
    /// Retired segment files of this stream kept for reuse, by shard directory.
    ///
    /// They exist only while this writer lives: construction deletes every
    /// leftover one, since no replay reads them. Each directory has its own
    /// pool, never locked across a rename or sync.
    free_segments: Arc<ShardEntries<FreeSegments>>,
    /// Scribe-local fault raised when the WAL no longer matches what the
    /// writer reported; shared by every handle and never reset in process.
    fault: tokio_util::sync::CancellationToken,
}

/// One shard directory's contiguous prefix of released closed segments.
///
/// A segment joins `released` once its last owner let it go while it was no
/// longer current; `safe` then advances only through consecutive sequences,
/// so an earlier segment still held blocks every later one.
#[derive(Debug, Default)]
struct ShardFrontier {
    /// Whether `safe` has been read from the shard manifest.
    loaded: bool,
    /// Highest persisted sequence of the prefix, `None` before the first.
    safe: Option<u64>,
    /// Released sequences above `safe`, waiting for the gap below them.
    released: BTreeSet<u64>,
}

/// Per-shard-directory state behind its own lock, found through a map lock
/// that is held only for the lookup and never across IO.
type ShardEntries<T> = Mutex<HashMap<PathBuf, Arc<Mutex<T>>>>;

/// Returns one shard directory's entry, creating it empty.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when the entry map lock is poisoned.
fn shard_entry<T: Default>(
    entries: &ShardEntries<T>,
    directory: &Path,
) -> Result<Arc<Mutex<T>>, ScribeError> {
    let mut entries = entries.lock().map_err(|_| ScribeError::Internal {
        detail: "WAL shard entry lock poisoned".to_owned(),
    })?;
    Ok(Arc::clone(
        entries.entry(directory.to_path_buf()).or_default(),
    ))
}

/// One shard directory's retired segment files kept for reuse.
#[derive(Debug, Default)]
struct FreeSegments {
    /// Renamed, synced files ready for the next segment.
    files: Vec<PathBuf>,
    /// Retirements counted against the cap while they rename outside the lock.
    reserved: usize,
}

/// The owners that keep one volume's shared segments on disk.
///
/// Every shard appends to the one volume lane, so a segment can hold several
/// shards' records. A segment may be deleted only once no shard holds a
/// reference and no shard still has unretained records in it.
#[derive(Debug, Default)]
pub(super) struct SegmentOwners {
    /// Retained references by segment, counted per owning shard, so one
    /// shard's release never consumes another shard's reference.
    references: HashMap<PathBuf, HashMap<u8, usize>>,
    /// Shards with records in a segment they have not yet retired, with
    /// each shard's newest LSN there.
    ///
    /// An append registers its shard here under the lane lock, before any
    /// generation retains the segment. The shard's own retirement clears it
    /// only when the retirement covers that newest LSN: a retirement queued
    /// before a later append must not release the later append's records.
    appended: HashMap<PathBuf, BTreeMap<u8, WalLsn>>,
    /// Bytes of every segment this writer appended to or retained, kept
    /// until the file is deleted: the volume's retained WAL.
    live: HashMap<PathBuf, u64>,
}

/// What the volume's WAL holds on disk, for the retained WAL cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetainedWal {
    /// Bytes of every segment not yet deleted.
    pub(crate) bytes: u64,
    /// The oldest segment on disk, when some shard still needs it; deleting
    /// it is what lets every later released segment go.
    pub(crate) oldest_owned: Option<PathBuf>,
}

/// The order segments were written in: writer epoch, then sequence.
///
/// A segment is `<epoch>/<lane>/<sequence>.wal`. A path that does not parse
/// sorts first, so an unexpected file is treated as the oldest.
pub(super) fn segment_order(path: &Path) -> (i64, u64) {
    let sequence = path
        .file_stem()
        .and_then(|stem| stem.to_str()?.parse().ok());
    let epoch = path
        .parent()
        .and_then(Path::parent)
        .and_then(|epoch| epoch.file_name()?.to_str()?.parse().ok());
    match (epoch, sequence) {
        (Some(epoch), Some(sequence)) => (epoch, sequence),
        _ => (i64::MIN, 0),
    }
}

impl SegmentOwners {
    /// Whether any shard still needs `path`.
    pub(super) fn owned(&self, path: &Path) -> bool {
        self.references.contains_key(path) || self.appended.contains_key(path)
    }

    /// Adds one reference to `path` held by `shard`.
    ///
    /// A segment this writer never appended to, such as one an earlier
    /// writer left for replay, enters the retained bytes at its file size.
    pub(super) fn retain(&mut self, path: &Path, shard: u8) {
        if !self.live.contains_key(path) {
            let bytes = std::fs::metadata(path).map_or(0, |metadata| metadata.len());
            self.live.insert(path.to_path_buf(), bytes);
        }
        let count = self
            .references
            .entry(path.to_path_buf())
            .or_default()
            .entry(shard)
            .or_default();
        *count = count.saturating_add(1);
    }

    /// Drops one of `shard`'s references to `path`, or nothing when it holds none.
    pub(super) fn release(&mut self, path: &Path, shard: u8) {
        let Some(owners) = self.references.get_mut(path) else {
            return;
        };
        if let Some(count) = owners.get_mut(&shard) {
            if *count > 1 {
                *count -= 1;
            } else {
                owners.remove(&shard);
            }
        }
        if owners.is_empty() {
            self.references.remove(path);
        }
    }

    /// Records that `shard` has appended `bytes` of records, plus any new
    /// segment header, to `path`, the newest at `lsn`.
    pub(super) fn appended(&mut self, path: &Path, shard: u8, bytes: u64, lsn: WalLsn) {
        let live = self.live.entry(path.to_path_buf()).or_default();
        *live = live.saturating_add(bytes);
        let newest = self
            .appended
            .entry(path.to_path_buf())
            .or_default()
            .entry(shard)
            .or_insert(lsn);
        *newest = (*newest).max(lsn);
    }

    /// Forgets the bytes of `path` once its file is deleted.
    pub(super) fn deleted(&mut self, path: &Path) {
        self.live.remove(path);
    }

    /// The volume's retained WAL bytes and its oldest segment, when a shard
    /// still needs it.
    ///
    /// While the oldest segment on disk is released and only awaits deletion,
    /// no key pins it and flushing any key would free nothing, so none is
    /// named.
    pub(super) fn retained(&self) -> RetainedWal {
        let oldest = self
            .live
            .keys()
            .chain(self.references.keys())
            .chain(self.appended.keys())
            .min_by_key(|path| segment_order(path));
        RetainedWal {
            bytes: self.live.values().copied().fold(0, u64::saturating_add),
            oldest_owned: oldest.filter(|path| self.owned(path)).cloned(),
        }
    }

    /// Records that `shard` is done with the records it appended to `path`
    /// below `below`; a newer append keeps its claim.
    pub(super) fn retired(&mut self, path: &Path, shard: u8, below: WalLsn) {
        if let Some(shards) = self.appended.get_mut(path) {
            if shards.get(&shard).is_some_and(|newest| *newest < below) {
                shards.remove(&shard);
            }
            if shards.is_empty() {
                self.appended.remove(path);
            }
        }
    }
}

#[derive(Debug, Default)]
struct WalState {
    current_segment: Option<Arc<WalSegment>>,
    seg_seq: u64,
    current_segment_size: u64,
    current_segment_records: u64,
}

/// A WAL handle bound to one fixed shard owner.
#[derive(Debug, Clone)]
pub struct WalHandle {
    writer: Arc<WalWriter>,
    shard_id: u8,
}

impl WalHandle {
    fn for_shard(writer: Arc<WalWriter>, shard_id: u8) -> Self {
        Self { writer, shard_id }
    }

    /// Appends one prepared record through this handle's fixed shard identity.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the record lacks required
    /// self-describing identity, or propagates any writer append/capacity/IO
    /// failure.
    pub(crate) fn append_prepared(
        &self,
        mut append: PreparedWalAppend,
    ) -> Result<WalAppendResult, ScribeError> {
        if append.seal_key.is_none() && append.commit_identity.is_none() {
            return Err(ScribeError::Internal {
                detail: "shard WAL append is missing its self-describing seal key".to_owned(),
            });
        }
        append.shard_id = Some(self.shard_id);
        self.writer.append_prepared(append)
    }

    /// Reports the shared volume's retained WAL; see [`WalWriter::retained`].
    ///
    /// # Errors
    ///
    /// As [`WalWriter::retained`].
    pub(crate) fn retained(&self) -> Result<RetainedWal, ScribeError> {
        self.writer.retained()
    }

    /// Fsyncs and closes the volume's current segment once this shard has
    /// records in it, so a test can hold several closed segments.
    ///
    /// The returned segment is detached from the append stream but remains on
    /// disk until every shard holding records in it lets go; the next append
    /// starts a new segment. A shard with no records in the segment returns
    /// `None`.
    ///
    /// # Errors
    ///
    /// Returns the lane state-lock or segment-fsync error. The stream is left
    /// open when fsync fails.
    #[cfg(test)]
    pub(crate) fn close_segment_for_test(&self) -> Result<Option<WalSegmentRef>, ScribeError> {
        let mut state = self.writer.states[usize::from(VOLUME_LANE)]
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL state lock poisoned (close segment)".to_owned(),
            })?;
        let Some(segment) = state.current_segment.as_ref() else {
            return Ok(None);
        };
        if state.current_segment_records == 0 {
            return Ok(None);
        }
        segment.trim(state.current_segment_size)?;
        segment.sync_data()?;
        let reference = segment.reference();
        state.current_segment = None;
        state.current_segment_size = 0;
        state.current_segment_records = 0;
        Ok(Some(reference))
    }

    pub(crate) fn sync_segments(&self, segments: &[Arc<WalSegment>]) -> Result<(), ScribeError> {
        self.writer.sync_segments_with_fault(segments)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn take_post_sync_failure_for_test(&self) -> bool {
        self.writer.take_post_sync_failure_for_test()
    }

    /// Publish `held`, the slices of a group the post-sync fault retained
    /// after its completed sync, to [`WalWriter::post_sync_held_for_test`].
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn hold_post_sync_for_test(
        &self,
        held: Vec<crate::scribe::preprocess::AppendSliceId>,
    ) {
        self.writer.faults.post_sync_held.send_replace(held);
    }

    /// Releases this handle's retained references to closed WAL segments.
    ///
    /// # Errors
    ///
    /// Returns the retirement-reference lock or segment-deletion error from
    /// the shared writer.
    pub(crate) fn retire_segments(&self, segments: &[WalSegmentRef]) -> Result<(), ScribeError> {
        self.writer.retire_segments(self.shard_id, segments)
    }

    /// Releases this handle's references as [`Self::retire_segments`] does,
    /// but each segment's append claim only for appends below its bound.
    ///
    /// # Errors
    ///
    /// As [`Self::retire_segments`].
    pub(crate) fn retire_segments_below(
        &self,
        segments: &[(WalSegmentRef, WalLsn)],
    ) -> Result<(), ScribeError> {
        self.writer.retire_segments_below(self.shard_id, segments)
    }

    /// The LSN the volume's next append receives; every later append's LSN
    /// is at least this.
    pub(crate) fn next_lsn(&self) -> WalLsn {
        WalLsn::new(self.writer.next_lsn.load(Ordering::Acquire))
    }

    /// Retains closed WAL segments for one pending immutable generation.
    ///
    /// # Errors
    ///
    /// Returns the retirement-reference lock error, or the injected retention
    /// failure used by focused tests.
    pub(crate) fn retain_segments(&self, segments: &[WalSegmentRef]) -> Result<(), ScribeError> {
        self.writer.retain_segments(self.shard_id, segments)
    }

    /// Releases a reader pin, deleting the closed file only at a proven safe boundary.
    ///
    /// # Errors
    ///
    /// Returns the retirement-reference lock or durable deletion error from
    /// the shared writer.
    pub(super) fn release_replay_pin(
        &self,
        segment: &WalSegmentRef,
        delete_if_unreferenced: bool,
    ) -> Result<(), ScribeError> {
        self.writer
            .release_replay_pin(self.shard_id, segment, delete_if_unreferenced)
    }
}

impl WalWriter {
    /// Restores segment state after one prepared-record write fails.
    ///
    /// # Errors
    ///
    /// Returns the rollback or failed-segment removal error when physical state
    /// cannot be restored to its pre-append boundary; the writer is then
    /// faulted because the WAL no longer matches what it reported.
    fn rollback_prepared_append(
        &self,
        state: &mut WalState,
        segment: &Arc<WalSegment>,
        prior_file_len: u64,
        new_segment_bytes: u64,
    ) -> Result<(), ScribeError> {
        if let Err(error) = segment.rollback_failed_append(prior_file_len) {
            self.mark_faulted(&error);
            return Err(error);
        }
        if new_segment_bytes == 0 {
            return Ok(());
        }
        state.current_segment = None;
        state.current_segment_size = 0;
        state.current_segment_records = 0;
        if let Err(error) = remove_failed_segment(segment.path()) {
            self.mark_faulted(&error);
            return Err(error);
        }
        Ok(())
    }

    /// Faults this Scribe's WAL after an integrity or ambiguous-mutation error.
    ///
    /// The fault is role-local: it refuses every later append before any
    /// acknowledgment, stops segment retirement so WAL files stay for replay,
    /// and signals the owning role to withdraw readiness. It never touches
    /// process health, and only a restart's replay clears it.
    fn mark_faulted(&self, error: &ScribeError) {
        if !self.fault.is_cancelled() {
            tracing::error!(%error, "Scribe WAL faulted; Scribe is unready until restart replay");
            metrics::counter!("bifrost_scribe_wal_fault_total").increment(1);
        }
        self.fault.cancel();
    }

    /// Reports whether this WAL has faulted and refuses further mutation.
    #[must_use]
    pub fn is_faulted(&self) -> bool {
        self.fault.is_cancelled()
    }

    /// Returns the signal cancelled when this WAL faults.
    #[must_use]
    pub fn fault_signal(&self) -> tokio_util::sync::CancellationToken {
        self.fault.clone()
    }

    /// Create a new pod-local WAL writer.
    ///
    /// Segment sizing is explicit and validated before the writer is returned.
    ///
    /// The WAL is not capacity-governed: a full device refuses the append as
    /// [`ScribeError::WalDiskFull`] through the write's own IO error.
    ///
    /// # Errors
    ///
    /// Returns a [`ScribeError`] when `config` is invalid, or when the existing
    /// stream under `base_dir` cannot be listed or read to recover its counters.
    pub fn new(
        base_dir: impl AsRef<Path>,
        node_id: [u8; 16],
        writer_epoch: i64,
        config: WalConfig,
    ) -> Result<Self, ScribeError> {
        Self::new_with_shard_id(base_dir, node_id, writer_epoch, 0, config)
    }

    /// Create one fixed-shard WAL stream.
    pub fn new_with_shard_id(
        base_dir: impl AsRef<Path>,
        node_id: [u8; 16],
        writer_epoch: i64,
        shard_id: u8,
        config: WalConfig,
    ) -> Result<Self, ScribeError> {
        let config = WalConfig::new(config.segment_bytes)?;
        let base_dir = base_dir.as_ref().to_path_buf();
        let writer = Self {
            base_dir,
            node_id,
            writer_epoch,
            shard_id,
            next_lsn: Arc::new(AtomicU64::new(0)),
            segment_bytes: config.segment_bytes,
            states: Arc::new(
                (0..=u8::MAX)
                    .map(|_| Mutex::new(WalState::default()))
                    .collect(),
            ),
            #[cfg(any(test, feature = "test-support"))]
            faults: Arc::default(),
            retirement_refs: Arc::default(),
            deferred_deletes: Arc::new(Mutex::new(BTreeSet::new())),
            frontiers: Arc::new(Mutex::new(HashMap::new())),
            frontier_advanced: Arc::new(tokio::sync::Notify::new()),
            free_segments: Arc::new(Mutex::new(HashMap::new())),
            fault: tokio_util::sync::CancellationToken::new(),
        };
        remove_free_segments(
            &writer
                .base_dir
                .join(Uuid::from_bytes(node_id).simple().to_string()),
        )?;
        writer.initialize_existing_stream()?;
        Ok(writer)
    }

    /// The one directory holding this `(node_id, writer_epoch)` stream's
    /// shard segments; every segment this writer creates lives beneath it.
    fn stream_dir(&self) -> PathBuf {
        self.base_dir
            .join(Uuid::from_bytes(self.node_id).simple().to_string())
            .join(self.writer_epoch.to_string())
    }

    /// Directory holding one lane's segments of this stream; this writer
    /// appends only to [`VOLUME_LANE`]'s.
    fn shard_dir(&self, shard_id: usize) -> PathBuf {
        self.stream_dir().join(format!("shard-{shard_id:02}"))
    }

    /// Recover the next segment and LSN counters for the current stream.
    ///
    /// A restarted writer must never recreate an existing decimal segment
    /// filename or reuse an LSN in the same `(node_id, writer_epoch)` stream.
    /// Only that stream's own directory is read: older epochs remain
    /// replayable but are excluded from the live writer counters, so their
    /// integrity is judged by replay, whose failure is role-local, and never
    /// by writer construction.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the stream directory cannot be listed or
    /// one of its segments cannot be opened or read.
    fn initialize_existing_stream(&self) -> Result<(), ScribeError> {
        let mut paths = Vec::new();
        let stream_dir = self.stream_dir();
        if stream_dir.exists() {
            collect_segment_paths(&stream_dir, &mut paths)?;
        }
        let mut next_lsn = 0_u64;
        for path in paths {
            let segment = WalSegment::open(&path)?;
            let header = segment.header();
            if header.node_id != self.node_id || header.writer_epoch != self.writer_epoch {
                continue;
            }
            let shard = usize::from(header.shard_id);
            let mut state = self.states[shard]
                .lock()
                .map_err(|_| ScribeError::Internal {
                    detail: "WAL state lock poisoned during stream recovery".to_owned(),
                })?;
            state.seg_seq = state.seg_seq.max(header.seg_seq.saturating_add(1));
            drop(state);
            for record in segment.read_records()? {
                next_lsn = next_lsn.max(record.lsn.as_u64().saturating_add(1));
            }
        }
        self.next_lsn.store(next_lsn, Ordering::Release);
        Ok(())
    }

    /// Signal raised after any shard's persisted safe frontier advances.
    ///
    /// Wakes are coalesced: several advances before the waiter runs wake it
    /// once.
    pub(crate) fn frontier_advanced(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.frontier_advanced)
    }

    /// Return the pod-local WAL root used for replay and diagnostics.
    #[must_use]
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Makes every append fail as a full device, or restores normal appends.
    ///
    /// The refusal happens before any WAL mutation, exactly where a real
    /// `ENOSPC` from creating a segment would surface.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_device_full_for_test(&self, full: bool) {
        self.faults.storage_full.store(full, Ordering::Release);
    }

    /// Inject one WAL `sync_data` failure after the record write and before
    /// the durable acknowledgment boundary.
    #[cfg(any(test, feature = "test-support"))]
    pub fn trip_sync_failure_for_test(&self) {
        self.faults.sync_failure.store(true, Ordering::Release);
    }

    /// Inject one failure after WAL sync and before memtable insertion.
    #[cfg(any(test, feature = "test-support"))]
    pub fn trip_post_sync_failure_for_test(&self) {
        self.faults.post_sync_failure.store(true, Ordering::Release);
    }

    /// Watch the slices the post-sync fault left retained after their
    /// completed sync, unanswered.
    ///
    /// The value is published by the shard owner once it holds the group, so
    /// a slice seen here is durable and its admission has no response yet.
    #[cfg(test)]
    pub(crate) fn post_sync_held_for_test(
        &self,
    ) -> tokio::sync::watch::Receiver<Vec<crate::scribe::preprocess::AppendSliceId>> {
        self.faults.post_sync_held.subscribe()
    }

    /// Return the single WAL handle owned by one fixed shard task.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when `shard_id` does not fit the WAL
    /// segment header's one-byte shard id.
    pub(crate) fn handle_for_shard(&self, shard_id: usize) -> Result<WalHandle, ScribeError> {
        let shard_id = u8::try_from(shard_id).map_err(|_| ScribeError::Internal {
            detail: format!("invalid WAL shard index: {shard_id}"),
        })?;
        Ok(WalHandle::for_shard(
            Arc::new(self.clone_for_handle()),
            shard_id,
        ))
    }

    fn clone_for_handle(&self) -> Self {
        Self {
            base_dir: self.base_dir.clone(),
            node_id: self.node_id,
            writer_epoch: self.writer_epoch,
            shard_id: self.shard_id,
            next_lsn: Arc::clone(&self.next_lsn),
            segment_bytes: self.segment_bytes,
            states: Arc::clone(&self.states),
            #[cfg(any(test, feature = "test-support"))]
            faults: Arc::clone(&self.faults),
            retirement_refs: Arc::clone(&self.retirement_refs),
            deferred_deletes: Arc::clone(&self.deferred_deletes),
            frontiers: Arc::clone(&self.frontiers),
            frontier_advanced: Arc::clone(&self.frontier_advanced),
            free_segments: Arc::clone(&self.free_segments),
            fault: self.fault.clone(),
        }
    }

    /// Append one self-describing v8 slice record for test-tier probes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn append_and_fsync_for_test(
        &self,
        seal_key: &SealKey,
        batch_id: [u8; 16],
        data_payload: &[u8],
    ) -> Result<WalLsn, ScribeError> {
        self.append_and_fsync_for_key(seal_key, batch_id, data_payload)
    }

    /// Append, commit, and fsync one one-slice v8 batch for replay tests.
    ///
    /// This test-only helper deliberately models the production `SLICE` then
    /// `COMMIT` ordering without changing lower-level WAL tests that need to
    /// observe an individual record.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when either append or the terminal fsync fails.
    ///
    /// # Panics
    ///
    /// Panics only if the fixed sixteen-shard routing domain cannot fit `u8`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn append_and_commit_for_replay_test(
        &self,
        seal_key: &SealKey,
        batch_id: [u8; 16],
        data_payload: &[u8],
    ) -> Result<WalLsn, ScribeError> {
        let shard_id = u8::try_from(crate::scribe::routing::shard_for(
            seal_key.tenant,
            &seal_key.table,
            crate::scribe::routing::TEST_SHARD_COUNT,
        ))
        .expect("fixed shard count fits in u8");
        self.append_and_commit_on_shard_for_replay_test(seal_key, shard_id, batch_id, data_payload)
    }

    /// Append, commit, and fsync one one-slice batch recorded under
    /// `shard_id`, for replay tests that need one key on two lanes, as after
    /// a shard-count change.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when either append or the terminal fsync fails.
    #[cfg(any(test, feature = "test-support"))]
    pub fn append_and_commit_on_shard_for_replay_test(
        &self,
        seal_key: &SealKey,
        shard_id: u8,
        batch_id: [u8; 16],
        data_payload: &[u8],
    ) -> Result<WalLsn, ScribeError> {
        let mut prepared =
            PreparedWalAppend::new(WalLsn::ZERO, batch_id, Bytes::copy_from_slice(data_payload))
                .for_slice(seal_key.clone(), [0; 32]);
        // Framing tests write opaque payloads, so the logical identity is taken
        // over the payload bytes themselves. The production path substitutes the
        // Arrow logical identity here; the WAL format is indifferent to which,
        // which is the property these tests exercise.
        let logical_data_len =
            u32::try_from(data_payload.len()).map_err(|_| ScribeError::Internal {
                detail: "test WAL payload exceeds its u32 logical length bound".to_owned(),
            })?;
        prepared = prepared
            .with_logical_data_identity(ContentHasher::digest(data_payload), logical_data_len);
        prepared.shard_id = Some(shard_id);
        let shard_id = prepared.shard_id;
        let mut logical = crate::scribe::preprocess::LogicalBatchDigest::new();
        logical.push_slice(
            0,
            &prepared.schema_fingerprint,
            &prepared.logical_data_digest,
            prepared.logical_data_len,
        );
        let logical_digest = logical.finish();
        let slice = self.append_prepared(prepared)?;
        let mut digest = ContentHasher::new();
        digest.update(0_u32.to_le_bytes());
        digest.update(slice.payload_len.to_le_bytes());
        digest.update(slice.payload_digest);
        let mut commit = PreparedWalAppend::commit(
            batch_id,
            *seal_key.tenant.as_uuid().as_bytes(),
            1,
            WalCommitIdentity {
                wal_digest: digest.finish(),
                logical_digest,
                request_id: *uuid::Uuid::now_v7().as_bytes(),
            },
        );
        commit.shard_id = shard_id;
        let terminal = self.append_prepared(commit)?;
        let mut touched = slice.touched_segments;
        touched.extend(terminal.touched_segments);
        self.sync_segments_with_fault(&touched)?;
        Ok(slice.lsn)
    }

    /// Decodes, commits, and fsyncs one legacy compact frame for replay tests.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when frame decoding or durable WAL writes fail.
    #[cfg(test)]
    pub(crate) fn append_frame_and_commit_for_replay_test(
        &self,
        frame: &[u8],
        seal_key: &SealKey,
    ) -> Result<WalLsn, ScribeError> {
        let decoded = decode_append_frame(frame)?;
        self.append_and_commit_for_replay_test(seal_key, decoded.batch_id, decoded.data)
    }

    /// Append one prepared v8 record without syncing it.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for invalid record identity or length,
    /// poisoned writer state, WAL capacity/disk refusal, segment creation or
    /// append failure, or rollback/accounting divergence.
    pub(crate) fn append_prepared(
        &self,
        mut prepared: PreparedWalAppend,
    ) -> Result<WalAppendResult, ScribeError> {
        if self.is_faulted() {
            return Err(ScribeError::IngressClosed);
        }
        let encoded_bytes =
            u64::try_from(prepared.encoded_len()?).map_err(|_| ScribeError::Internal {
                detail: "encoded WAL record length does not fit accounting".to_owned(),
            })?;
        let shard_id = prepared.shard_id.unwrap_or(VOLUME_LANE);
        let mut state =
            self.states[usize::from(VOLUME_LANE)]
                .lock()
                .map_err(|_| ScribeError::Internal {
                    detail: "WAL state lock poisoned (append_prepared)".to_owned(),
                })?;
        let rolls_segment = state.current_segment.is_some()
            && state.current_segment_records > 0
            && state.current_segment_size.saturating_add(encoded_bytes) > self.segment_bytes();
        let new_segment_bytes = if state.current_segment.is_none() || rolls_segment {
            SEGMENT_HEADER_SIZE as u64
        } else {
            0
        };
        #[cfg(any(test, feature = "test-support"))]
        if self.faults.storage_full.load(Ordering::Acquire) {
            return Err(ScribeError::WalDiskFull);
        }
        let lsn = WalLsn::new(self.next_lsn.fetch_add(1, Ordering::SeqCst));
        prepared.assign_lsn(lsn);
        if rolls_segment {
            if let Some(segment) = &state.current_segment {
                segment.trim(state.current_segment_size)?;
            }
            state.current_segment = None;
            state.current_segment_size = 0;
            state.current_segment_records = 0;
        }
        let segment = self.ensure_segment_locked(&mut state, VOLUME_LANE)?;
        // Registered before the record lands, under the lane lock: once the
        // segment rolls, another shard's retirement must still see this
        // shard's unretained records in it.
        self.retirement_refs
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL retirement reference lock poisoned".to_owned(),
            })?
            .appended(
                segment.path(),
                shard_id,
                new_segment_bytes.saturating_add(encoded_bytes),
                lsn,
            );
        // The logical end, not the file length: a recycled file is longer.
        let prior_file_len = state.current_segment_size;
        let encoded_len = usize::try_from(encoded_bytes).map_err(|_| ScribeError::Internal {
            detail: "encoded WAL record length does not fit memory addressing".to_owned(),
        })?;
        let append_result =
            append_prepared_borrowed(&segment, &prepared, encoded_len, prior_file_len);
        let (payload_digest, payload_len) = match append_result {
            Ok(identity) => identity,
            Err(error) => {
                self.rollback_prepared_append(
                    &mut state,
                    &segment,
                    prior_file_len,
                    new_segment_bytes,
                )?;
                return Err(error);
            }
        };
        state.current_segment_size = state.current_segment_size.saturating_add(encoded_bytes);
        state.current_segment_records = state.current_segment_records.saturating_add(1);
        Ok(WalAppendResult {
            lsn,
            touched_segments: vec![segment],
            payload_digest,
            payload_len,
        })
    }

    /// Sync every distinct segment touched by a group exactly once.
    pub(crate) fn sync_segments(segments: &[Arc<WalSegment>]) -> Result<(), ScribeError> {
        let mut synced = Vec::with_capacity(segments.len());
        for segment in segments {
            if synced.iter().any(|path: &PathBuf| path == segment.path()) {
                continue;
            }
            segment.sync_data()?;
            synced.push(segment.path().to_path_buf());
        }
        Ok(())
    }

    /// Syncs appended segments, faulting the WAL when durability is unknown.
    ///
    /// A failed sync leaves written record bytes whose durability the writer
    /// cannot state, so the WAL is faulted rather than retried in process.
    /// A faulted writer refuses every later sync: a retried `fdatasync` can
    /// report success for pages the failed one already dropped, so no shard
    /// may treat a sync after the fault as proof of durability.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::IngressClosed`] once the writer is faulted, the
    /// segment sync error, or the injected sync failure.
    fn sync_segments_with_fault(&self, segments: &[Arc<WalSegment>]) -> Result<(), ScribeError> {
        if self.is_faulted() {
            return Err(ScribeError::IngressClosed);
        }
        #[cfg(any(test, feature = "test-support"))]
        if self.faults.sync_failure.swap(false, Ordering::AcqRel) {
            let result = Err(ScribeError::Internal {
                detail: "injected WAL sync failure".to_owned(),
            });
            record_wal_fsync(&result, Instant::now());
            if let Err(error) = &result {
                self.mark_faulted(error);
            }
            return result;
        }
        Self::sync_segments(segments).inspect_err(|error| self.mark_faulted(error))
    }

    /// Return the configured segment size.
    #[must_use]
    pub fn segment_bytes(&self) -> u64 {
        self.segment_bytes
    }

    /// Reports the volume's retained WAL bytes and its oldest still-needed
    /// segment, which the retained WAL cap compares and flushes against.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the retirement-reference lock
    /// is poisoned.
    pub(crate) fn retained(&self) -> Result<RetainedWal, ScribeError> {
        Ok(self
            .retirement_refs
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL retirement reference lock poisoned".to_owned(),
            })?
            .retained())
    }

    /// Return the number of currently open fixed-shard WAL streams.
    #[must_use]
    pub fn open_stream_count(&self) -> usize {
        self.states
            .iter()
            .filter_map(|state| state.lock().ok())
            .filter(|state| state.current_segment.is_some())
            .count()
    }

    /// Close every fixed-shard active segment after Scribe has stopped WAL IO.
    ///
    /// Shutdown retains segment files for normal replay but must release every
    /// in-memory active-stream owner. A later process recovery, rather than the
    /// stopped Scribe instance, decides which segment to reopen.
    ///
    /// # Errors
    /// Returns [`ScribeError::Internal`] when a shard WAL-state lock is
    /// poisoned or a recycled segment cannot be trimmed. States closed before
    /// the failing shard remain closed.
    pub(crate) fn close_all_streams(&self) -> Result<(), ScribeError> {
        for state in self.states.iter() {
            let mut state = state.lock().map_err(|_| ScribeError::Internal {
                detail: "WAL state lock poisoned (shutdown close)".to_owned(),
            })?;
            if let Some(segment) = &state.current_segment {
                segment.trim(state.current_segment_size)?;
            }
            state.current_segment = None;
            state.current_segment_size = 0;
            state.current_segment_records = 0;
        }
        Ok(())
    }

    /// Append a raw WAL frame for test scenarios, routing by the decoded batch id.
    ///
    /// # Errors
    /// Returns [`ScribeError`] when the frame cannot be decoded or appended.
    #[cfg(test)]
    pub(crate) fn append_frame_for_test(
        &self,
        frame: &[u8],
        seal_key: &SealKey,
    ) -> Result<WalLsn, ScribeError> {
        let decoded = decode_append_frame(frame)?;
        let mut prepared = PreparedWalAppend::new(
            WalLsn::ZERO,
            decoded.batch_id,
            Bytes::copy_from_slice(decoded.data),
        )
        .for_slice(seal_key.clone(), [0; 32]);
        // Use the decoded batch_id for routing, matching the production path.
        prepared.shard_id = Some(
            u8::try_from(crate::scribe::routing::shard_for(
                seal_key.tenant,
                &seal_key.table,
                crate::scribe::routing::TEST_SHARD_COUNT,
            ))
            .expect("fixed shard count fits in u8"),
        );
        Ok(self.append_prepared(prepared)?.lsn)
    }

    /// Sync the WAL segment for one seal-key's shard to disk.
    ///
    /// The shard is derived from a zero-UUID placeholder because this
    /// test helper is used only for WAL durability probes; the exact
    /// shard is not significant.
    ///
    /// # Errors
    /// Returns [`ScribeError`] when the sync fails.
    #[cfg(test)]
    pub(crate) fn sync_data_for_test(&self, seal_key: &SealKey) -> Result<(), ScribeError> {
        // Attribution-only shard for WAL sync probing; placeholder batch_id.
        let shard_id = u8::try_from(crate::scribe::routing::shard_for(
            seal_key.tenant,
            &seal_key.table,
            crate::scribe::routing::TEST_SHARD_COUNT,
        ))
        .expect("fixed shard count fits in u8");
        self.sync_data_for_shard(shard_id)
    }

    /// Append one WAL record and fsync, routing by the provided batch id.
    ///
    /// # Errors
    /// Returns [`ScribeError`] when the append or sync fails.
    #[cfg(any(test, feature = "test-support"))]
    fn append_and_fsync_for_key(
        &self,
        seal_key: &SealKey,
        batch_id: [u8; 16],
        data_payload: &[u8],
    ) -> Result<WalLsn, ScribeError> {
        let mut prepared =
            PreparedWalAppend::new(WalLsn::ZERO, batch_id, Bytes::copy_from_slice(data_payload))
                .for_slice(seal_key.clone(), [0; 32]);
        // Route using the batch_id to match the production dispatch path.
        prepared.shard_id = Some(
            u8::try_from(crate::scribe::routing::shard_for(
                seal_key.tenant,
                &seal_key.table,
                crate::scribe::routing::TEST_SHARD_COUNT,
            ))
            .expect("fixed shard count fits in u8"),
        );
        let result = self.append_prepared(prepared)?;
        self.sync_segments_with_fault(&result.touched_segments)?;
        Ok(result.lsn)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn take_post_sync_failure_for_test(&self) -> bool {
        self.faults.post_sync_failure.swap(false, Ordering::AcqRel)
    }

    #[cfg(test)]
    fn sync_data_for_shard(&self, shard_id: u8) -> Result<(), ScribeError> {
        let segment = self.states[usize::from(shard_id)]
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "segment lock poisoned (sync_data)".to_string(),
            })?
            .current_segment
            .clone();
        if let Some(segment) = segment {
            segment.sync_data()?;
        }
        Ok(())
    }

    /// Retire only closed segments. The active segment remains until rollover
    /// makes every record in it eligible for the next persistence transaction.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when retirement ownership is poisoned
    /// or when a releasable segment cannot be deleted durably.
    ///
    /// `shard` is done with these segments: one of its references to each is
    /// released, along with its whole unretained-append claim. A segment
    /// becomes releasable only once no shard needs it.
    pub(crate) fn retire_segments(
        &self,
        shard: u8,
        segments: &[WalSegmentRef],
    ) -> Result<(), ScribeError> {
        let segments = segments
            .iter()
            .map(|segment| (segment.clone(), WalLsn::END))
            .collect::<Vec<_>>();
        self.retire_segments_below(shard, &segments)
    }

    /// Retires as [`Self::retire_segments`] does, releasing each segment's
    /// append claim only when `shard`'s newest append there is below the
    /// segment's bound.
    ///
    /// The shard owner bounds a retirement by the LSN its oldest unregistered
    /// append can have, because the retirement runs later in the background:
    /// an append made after it was planned keeps its segment owned.
    ///
    /// # Errors
    ///
    /// As [`Self::retire_segments`].
    pub(crate) fn retire_segments_below(
        &self,
        shard: u8,
        segments: &[(WalSegmentRef, WalLsn)],
    ) -> Result<(), ScribeError> {
        let mut releasable = Vec::new();
        let mut owners = self
            .retirement_refs
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL retirement reference lock poisoned".to_owned(),
            })?;
        for (segment, below) in segments {
            owners.release(&segment.path, shard);
            owners.retired(&segment.path, shard, *below);
            if !owners.owned(&segment.path) {
                releasable.push(segment.path.clone());
            }
        }
        drop(owners);
        self.delete_closed_segments(&releasable)
    }

    /// Retain segment references for one pending immutable generation.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the retirement-reference lock is
    /// poisoned or the focused retention-failure seam is armed.
    pub(crate) fn retain_segments(
        &self,
        shard: u8,
        segments: &[WalSegmentRef],
    ) -> Result<(), ScribeError> {
        #[cfg(test)]
        if WAL_FAIL_RETAIN.with(|flag| flag.replace(false)) {
            // Fail before touching any refcount so the caller observes state A
            // with the segment map fully intact for an identical retry.
            return Err(ScribeError::Internal {
                detail: "forced WAL retention failure (test seam)".to_owned(),
            });
        }
        let mut owners = self
            .retirement_refs
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL retirement reference lock poisoned".to_owned(),
            })?;
        for segment in segments {
            owners.retain(&segment.path, shard);
        }
        Ok(())
    }

    /// Releases one replay-reader reference without making unread bytes deletable.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when retirement ownership is poisoned
    /// or a safe, closed segment cannot be deleted durably.
    pub(super) fn release_replay_pin(
        &self,
        lane: u8,
        segment: &WalSegmentRef,
        delete_if_unreferenced: bool,
    ) -> Result<(), ScribeError> {
        let mut owners = self
            .retirement_refs
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL retirement reference lock poisoned".to_owned(),
            })?;
        owners.release(&segment.path, lane);
        let releasable = delete_if_unreferenced && !owners.owned(&segment.path);
        drop(owners);
        if releasable {
            self.delete_closed_segments(std::slice::from_ref(&segment.path))?;
        }
        Ok(())
    }

    /// Deletes released segments plus earlier deferred deletions in the same
    /// shard directories; an empty call retries every deferred deletion.
    ///
    /// The released paths join the shared deferred set before any file is
    /// touched. Each pass then removes every deferred path in its directories
    /// that is no longer a current segment; a still-current path or a failed
    /// removal stays deferred for the next pass over its directory, so partial
    /// progress never loses a pending deletion.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when a state or deferral lock is
    /// poisoned, or the first removal or directory-sync failure after every
    /// other deferred path has been attempted.
    pub(super) fn delete_closed_segments(&self, segments: &[PathBuf]) -> Result<(), ScribeError> {
        let directories = if segments.is_empty() {
            // An empty pass retries every deferred deletion.
            self.deferred_deletes
                .lock()
                .map_err(|_| ScribeError::Internal {
                    detail: "WAL deferred deletion lock poisoned".to_owned(),
                })?
                .iter()
                .filter_map(|path| path.parent().map(Path::to_path_buf))
                .collect::<BTreeSet<_>>()
        } else {
            segments
                .iter()
                .filter_map(|path| path.parent().map(Path::to_path_buf))
                .collect::<BTreeSet<_>>()
        };
        self.delete_closed_segments_in(&directories, segments)
    }

    /// Runs one deletion pass over `directories` only.
    ///
    /// `segments` join the shared deferred set; only deferred paths inside
    /// `directories` are attempted, and only those directories' lanes have
    /// their current segment checked. A path some shard still owns stays
    /// deferred. A deferred path is retried by the next pass over its own
    /// directory.
    ///
    /// # Errors
    ///
    /// As [`Self::delete_closed_segments`].
    fn delete_closed_segments_in(
        &self,
        directories: &BTreeSet<PathBuf>,
        segments: &[PathBuf],
    ) -> Result<(), ScribeError> {
        if self.is_faulted() {
            // A faulted WAL keeps every file for the restart replay that
            // decides what it holds; the paths stay deferred, not forgotten.
            self.deferred_deletes
                .lock()
                .map_err(|_| ScribeError::Internal {
                    detail: "WAL deferred deletion lock poisoned".to_owned(),
                })?
                .extend(segments.iter().cloned());
            return Ok(());
        }
        let pending = {
            let mut deferred = self
                .deferred_deletes
                .lock()
                .map_err(|_| ScribeError::Internal {
                    detail: "WAL deferred deletion lock poisoned".to_owned(),
                })?;
            deferred.extend(segments.iter().cloned());
            deferred
                .iter()
                .filter(|path| {
                    path.parent()
                        .is_some_and(|parent| directories.contains(parent))
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut active = Vec::new();
        for (shard_id, state) in self.states.iter().enumerate() {
            if !directories.contains(&self.shard_dir(shard_id)) {
                continue;
            }
            let mut state = state.lock().map_err(|_| ScribeError::Internal {
                detail: "WAL state lock poisoned (retire_segments)".to_owned(),
            })?;
            let Some(segment) = state.current_segment.clone() else {
                continue;
            };
            // A released current segment that no shard owns any more holds
            // only retired records: the volume is idle on it. It is detached
            // as a size rollover would detach it, so it can be deleted and
            // the frontier can pass it. Ownership is read under the lane
            // lock, the order an append takes both locks, so an append either
            // registered first and keeps it current, or lands in the next
            // segment.
            let idle = pending.iter().any(|path| path == segment.path())
                && !self
                    .retirement_refs
                    .lock()
                    .map_err(|_| ScribeError::Internal {
                        detail: "WAL retirement reference lock poisoned".to_owned(),
                    })?
                    .owned(segment.path());
            if idle {
                segment.trim(state.current_segment_size)?;
                state.current_segment = None;
                state.current_segment_size = 0;
                state.current_segment_records = 0;
            } else {
                active.push(segment.path().to_path_buf());
            }
        }
        // A deferred path can regain an owner after it was released: a shard
        // that appended to it again, or another shard that still holds it.
        let owners = self
            .retirement_refs
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL retirement reference lock poisoned".to_owned(),
            })?;
        let closed = pending
            .into_iter()
            .filter(|path| !active.contains(path) && !owners.owned(path))
            .collect::<Vec<_>>();
        drop(owners);
        let mut first_error = None;
        for path in self.cover_released(&closed)? {
            match self.retire_segment_file(&path) {
                Ok(()) => {
                    self.retirement_refs
                        .lock()
                        .map_err(|_| ScribeError::Internal {
                            detail: "WAL retirement reference lock poisoned".to_owned(),
                        })?
                        .deleted(&path);
                    self.deferred_deletes
                        .lock()
                        .map_err(|_| ScribeError::Internal {
                            detail: "WAL deferred deletion lock poisoned".to_owned(),
                        })?
                        .remove(&path);
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), error = %error, "WAL segment deletion deferred for retry");
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Records released closed segments in their shard frontiers and returns
    /// the ones the persisted frontier now covers.
    ///
    /// Each touched frontier advances through consecutive released sequences
    /// and is written to its shard manifest before any covered path is
    /// returned, so a deleted segment is always inside a durable prefix. A
    /// path already gone was covered by an earlier pass and is returned for
    /// its deferral to clear. Uncovered paths stay deferred by the caller.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the frontier lock is poisoned, a
    /// segment header or manifest cannot be read, or a manifest cannot be
    /// written; a frontier that failed to persist is left unchanged.
    fn cover_released(&self, paths: &[PathBuf]) -> Result<Vec<PathBuf>, ScribeError> {
        let mut covered = Vec::new();
        let mut by_directory = BTreeMap::<PathBuf, (StreamIdentity, Vec<(u64, PathBuf)>)>::new();
        for path in paths {
            let header = match File::open(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    covered.push(path.clone());
                    continue;
                }
                opened => {
                    let mut buf = [0_u8; SEGMENT_HEADER_SIZE];
                    opened
                        .and_then(|mut file| file.read_exact(&mut buf))
                        .map_err(|error| ScribeError::Internal {
                            detail: format!(
                                "WAL segment retirement failed: unreadable header: {error}"
                            ),
                        })?;
                    SegmentHeader::decode(&buf)?
                }
            };
            let Some(directory) = path.parent() else {
                continue;
            };
            let stream = StreamIdentity::new(
                crate::stream_identity::NodeId::new(Uuid::from_bytes(header.node_id)),
                crate::stream_identity::WriterEpoch::new(header.writer_epoch),
            );
            let (latest, members) = by_directory
                .entry(directory.to_path_buf())
                .or_insert_with(|| (stream, Vec::new()));
            *latest = stream;
            members.push((header.seg_seq, path.clone()));
        }
        for (directory, (stream, members)) in by_directory {
            let entry = shard_entry(&self.frontiers, &directory)?;
            let mut frontier = entry.lock().map_err(|_| ScribeError::Internal {
                detail: "WAL frontier lock poisoned".to_owned(),
            })?;
            if !frontier.loaded {
                frontier.safe = crate::scribe::manifest::read_manifest(directory.join("manifest"))?
                    .and_then(|manifest| manifest.safe_segment);
                frontier.loaded = true;
            }
            for (sequence, _) in &members {
                if frontier.safe.is_none_or(|safe| *sequence > safe) {
                    frontier.released.insert(*sequence);
                }
            }
            let mut advanced = frontier.safe;
            while let Some(next) = advanced
                .map_or(Some(0), |safe| safe.checked_add(1))
                .filter(|next| frontier.released.contains(next))
            {
                advanced = Some(next);
            }
            if let Some(safe) = advanced.filter(|_| advanced != frontier.safe) {
                crate::scribe::manifest::advance_safe_segment(
                    &directory.join("manifest"),
                    stream,
                    safe,
                )?;
                frontier.released.retain(|sequence| *sequence > safe);
                frontier.safe = Some(safe);
                self.frontier_advanced.notify_one();
            }
            let safe = frontier.safe;
            covered.extend(
                members
                    .into_iter()
                    .filter(|(sequence, _)| safe.is_some_and(|safe| *sequence <= safe))
                    .map(|(_, path)| path),
            );
        }
        Ok(covered)
    }

    /// Keeps one closed segment of this stream for reuse, or deletes it.
    ///
    /// A shard keeps at most [`FREE_SEGMENTS_PER_SHARD`] files; a segment of
    /// an older stream, which this writer never appends to, is deleted. A
    /// segment already gone was retired by a concurrent caller, which is
    /// success.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the free-segment lock is
    /// poisoned, or the rename, removal, or directory sync fails.
    fn retire_segment_file(&self, path: &Path) -> Result<(), ScribeError> {
        if let Some(directory) = path.parent()
            && directory.starts_with(self.stream_dir())
            && path.exists()
        {
            let pool = shard_entry(&self.free_segments, directory)?;
            let lock = || {
                pool.lock().map_err(|_| ScribeError::Internal {
                    detail: "WAL free segment lock poisoned".to_owned(),
                })
            };
            let reserved = {
                let mut free = lock()?;
                let room = free.files.len() + free.reserved < FREE_SEGMENTS_PER_SHARD;
                if room {
                    free.reserved += 1;
                }
                room
            };
            if reserved {
                // The rename and sync run outside the pool lock, so the
                // shard's next segment never waits on this directory sync.
                let target = path.with_extension("free");
                let recycled =
                    std::fs::rename(path, &target).and_then(|()| File::open(directory)?.sync_all());
                let mut free = lock()?;
                free.reserved -= 1;
                return match recycled {
                    Ok(()) => {
                        free.files.push(target);
                        Ok(())
                    }
                    // Another retirement of the same segment won the race.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(ScribeError::Internal {
                        detail: format!("WAL segment recycling failed: {error}"),
                    }),
                };
            }
        }
        Self::delete_segment_file(path)
    }

    /// Removes one closed segment file and syncs its parent directory.
    ///
    /// A missing file is already deleted; after a sync failure the next pass
    /// finds the file gone and clears its deferral.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the file cannot be removed or
    /// its directory cannot be synced.
    pub(super) fn delete_segment_file(path: &Path) -> Result<(), ScribeError> {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            removed => removed.map_err(|error| ScribeError::Internal {
                detail: format!("WAL segment retirement failed: {error}"),
            })?,
        }
        if let Some(parent) = path.parent() {
            let directory = File::open(parent).map_err(|error| ScribeError::Internal {
                detail: format!("failed to open retired WAL directory: {error}"),
            })?;
            directory
                .sync_all()
                .map_err(|error| ScribeError::Internal {
                    detail: format!("failed to sync retired WAL directory: {error}"),
                })?;
        }
        Ok(())
    }

    /// Returns the current shard segment or creates its next ordered segment.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the shard directory or segment
    /// cannot be created, or propagates segment-header persistence failures.
    fn ensure_segment_locked(
        &self,
        state: &mut WalState,
        shard_id: u8,
    ) -> Result<Arc<WalSegment>, ScribeError> {
        if let Some(ref segment) = state.current_segment {
            return Ok(Arc::clone(segment));
        }

        let seq = state.seg_seq;
        state.seg_seq = state.seg_seq.saturating_add(1);
        let shard_dir = self.shard_dir(usize::from(shard_id));
        std::fs::create_dir_all(&shard_dir).map_err(|error| ScribeError::Internal {
            detail: format!("failed to create WAL shard directory: {error}"),
        })?;
        let path = shard_dir.join(format!("{seq}.wal"));
        let header = SegmentHeader::new(self.node_id, self.writer_epoch, seq, shard_id);
        let free = shard_entry(&self.free_segments, &shard_dir)?
            .lock()
            .map_err(|_| ScribeError::Internal {
                detail: "WAL free segment lock poisoned".to_owned(),
            })?
            .files
            .pop();

        let segment = Arc::new(match free {
            Some(free) => WalSegment::recycle(free, &path, header)?,
            None => WalSegment::create(&path, header)?,
        });
        state.current_segment = Some(Arc::clone(&segment));

        // Initialize segment size to header size
        state.current_segment_size = SEGMENT_HEADER_SIZE as u64;
        state.current_segment_records = 0;

        Ok(segment)
    }
}

/// Removes one newly-created segment after its first record write fails.
///
/// # Errors
///
/// Returns an internal WAL error when unlink or parent-directory fsync fails.
pub(super) fn remove_failed_segment(path: &Path) -> Result<(), ScribeError> {
    std::fs::remove_file(path)
        .map_err(|error| wal_io_error("failed to unlink rejected WAL segment", &error))?;
    let parent = path.parent().ok_or_else(|| ScribeError::Internal {
        detail: "rejected WAL segment has no parent directory".to_owned(),
    })?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| wal_io_error("failed to fsync rejected WAL segment directory", &error))
}

/// Deletes every retired segment file kept for reuse under `dir`.
///
/// A `.free` file is never replayed, so a writer that did not create it
/// removes it rather than reuse a file it cannot account for.
///
/// # Errors
///
/// Returns [`ScribeError::Internal`] when a directory cannot be read or a
/// file cannot be removed.
pub(super) fn remove_free_segments(dir: &Path) -> Result<(), ScribeError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(ScribeError::Internal {
                detail: format!("failed to read WAL directory: {error}"),
            });
        }
    };
    for entry in entries {
        let path = entry
            .map_err(|error| ScribeError::Internal {
                detail: format!("failed to read WAL directory entry: {error}"),
            })?
            .path();
        if path.is_dir() {
            remove_free_segments(&path)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "free")
        {
            std::fs::remove_file(&path).map_err(|error| ScribeError::Internal {
                detail: format!("failed to remove free WAL segment: {error}"),
            })?;
        }
    }
    Ok(())
}
