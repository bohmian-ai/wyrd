//! Write-Ahead Log (WAL) for Scribe — crash-consistent framed records.
//!
//! Every prepared partition slice emits one self-describing v8 `SLICE` record.
//! After
//! all ordered slices are durable, one `COMMIT` record authenticates their
//! complete digest before replay may restore any of them.
//!
//! Segment format per `scribe/00-architecture.md §Crash-consistent WAL format`:
//! - Fixed 64-byte header with magic, version, `node_id`, `writer_epoch`, CRC
//! - Fixed 72-byte framed-record headers plus payload and CRC32C trailers
//! - `SLICE` records carrying tenant/batch/ordinal identity and payload
//! - `COMMIT` records carrying the closed slice-set digest
//! - Atomic segment rollover: write-fsync-rename-fsync-parent; a retired
//!   segment is recycled into the next one, overwritten in place
//! - Every record header names its segment, so a recycled file's stale
//!   records end the chain like any other bad record
//! - Torn-tail truncation only for incomplete final writes; CRC, structure, and
//!   monotonicity failures in a committed prefix fail closed
//!
//! Version 8 is the only accepted format. Earlier segment versions are rejected
//! before replay.

mod format;
mod reader;
mod segment;
#[cfg(test)]
mod tests;
mod writer;

#[cfg(test)]
pub(crate) use format::encode_append_frame;
pub(crate) use format::{
    DecodedSlicePayload, PreparedWalAppend, WalAppendResult, decode_slice_payload,
};
pub use format::{SegmentHeader, WalCommitIdentity, WalRecord};
pub use segment::{WalSegment, WalSegmentRef};
pub use writer::{WalHandle, WalWriter};

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Instant;

use crate::contracts::ScribeError;
use crate::resources::ScribeResources;
use crate::stream_identity::StreamIdentity;
use crate::tables::identity::ContentDigest;
use reader::{
    AccountedWalRecord, ShardRecordCursor, collect_bounded_segment_paths, collect_segment_paths,
};

/// Record one physical WAL append attempt while preserving its original result.
fn record_wal_append(result: &Result<(), ScribeError>, bytes: usize, started: Instant) {
    let outcome = if result.is_ok() { "success" } else { "failed" };
    metrics::counter!("bifrost_scribe_wal_append_total", "outcome" => outcome).increment(1);
    metrics::histogram!("bifrost_scribe_wal_append_seconds", "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
    if result.is_ok() {
        metrics::counter!("bifrost_scribe_wal_append_bytes_total").increment(bytes as u64);
    }
}

/// Record one physical WAL fsync attempt while preserving its original result.
fn record_wal_fsync(result: &Result<(), ScribeError>, started: Instant) {
    let outcome = if result.is_ok() { "success" } else { "failed" };
    metrics::counter!("bifrost_scribe_wal_fsync_total", "outcome" => outcome).increment(1);
    metrics::histogram!("bifrost_scribe_wal_fsync_seconds", "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
}

#[cfg(test)]
static WAL_COUNT_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
thread_local! {
    /// Replay payload allocations observed on this thread.
    ///
    /// Thread-local rather than a process-wide static so a test that asserts an
    /// exact count is not perturbed by replays other tests drive concurrently.
    /// Replay decode is synchronous, so the allocation is always counted on the
    /// thread that requested it.
    static WAL_REPLAY_PAYLOAD_ALLOCATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static WAL_ENCODE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static WAL_PARTIAL_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WAL_RECOVERY_SYNC_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// One-shot injection that forces the next `retain_segments` call on this
    /// thread to fail before it mutates any retention refcount. Self-consuming
    /// (`replace(false)`), mirroring `WAL_PARTIAL_WRITE`, so a retried retain
    /// after the forced failure succeeds. Lets a seal-path test drive the
    /// state-A retention-failure branch without a poisoned mutex.
    static WAL_FAIL_RETAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
static WAL_FAULT_LOCK: Mutex<()> = Mutex::new(());

/// Arm a one-shot forced failure of the next `retain_segments` call on the
/// calling thread.
///
/// Consumed on the next `retain_segments`, which then fails before mutating any
/// retention refcount; subsequent calls (a retry) succeed. Seal-path tests in
/// sibling modules use this to drive the retention-failure branch that
/// otherwise fires only on a poisoned `retirement_refs` mutex. The flag is
/// thread-local, so arm it on the same thread that invokes the retention.
#[cfg(test)]
pub(crate) fn arm_retain_failure_for_test() {
    WAL_FAIL_RETAIN.with(|flag| flag.set(true));
}

/// WAL log sequence number — monotonic per `(node_id, writer_epoch)` stream.
///
/// LSNs are never comparable across different pods or different epochs of the
/// same pod. Each epoch starts a fresh LSN sequence at 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WalLsn(u64);

impl WalLsn {
    /// A bound above every LSN an epoch assigns: retiring below it releases
    /// every append a shard made.
    pub(crate) const END: Self = Self(u64::MAX);

    /// Construct a WAL LSN from a raw u64.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the raw u64 value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// The zero LSN — the first LSN in a new epoch stream.
    pub const ZERO: Self = Self(0);
}

impl std::fmt::Display for WalLsn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Explicit WAL sizing used by every Scribe writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalConfig {
    /// Maximum segment bytes before a non-empty segment rolls.
    pub segment_bytes: u64,
}

impl WalConfig {
    /// Construct a validated WAL configuration.
    pub fn new(segment_bytes: u64) -> Result<Self, ScribeError> {
        if segment_bytes == 0 {
            return Err(ScribeError::Internal {
                detail: "WAL segment_bytes must be greater than zero".to_owned(),
            });
        }
        Ok(Self { segment_bytes })
    }
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            segment_bytes: 512 * 1024 * 1024,
        }
    }
}

fn wal_io_error(context: &str, error: &io::Error) -> ScribeError {
    if error.kind() == io::ErrorKind::StorageFull || error.raw_os_error() == Some(28) {
        ScribeError::WalDiskFull
    } else {
        ScribeError::Internal {
            detail: format!("{context}: {error}"),
        }
    }
}

/// Identifies the only decode failures eligible for tail truncation.
///
/// The newest acknowledgement fence of one WAL shard stream: the segment
/// and COMMIT LSN of the last batch whose ACK may have been sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NewestFence {
    /// Sequence of the segment holding the fenced COMMIT.
    pub(crate) segment_sequence: u64,
    /// The fenced COMMIT's LSN.
    pub(crate) lsn: WalLsn,
}

/// Recovery's view of the acknowledgement fences: the newest fence of one
/// `(stream, shard)`, or `None` when that stream acknowledged nothing.
///
/// Replay consults it only when a shard chain ends in a bad record, to prove
/// no acknowledged batch lies in the region it discards.
pub(crate) type FenceLookup<'a> =
    &'a dyn Fn(StreamIdentity, u8) -> Result<Option<NewestFence>, ScribeError>;

/// Whether `error` is a complete but invalid record: a bad header or a CRC
/// mismatch. Such a record ends a shard chain when it lies in the
/// unacknowledged tail one group fsync left incomplete; anywhere else it is
/// corruption.
fn is_bad_record_error(error: &ScribeError) -> bool {
    matches!(error, ScribeError::Internal { detail }
        if detail.starts_with("invalid WAL v8 record") || detail.starts_with("WAL record CRC mismatch"))
}

/// A partially written final header, payload, or CRC is a recoverable torn
/// tail. Structural violations and CRC mismatches in a complete frame are
/// durable corruption and must fail-stop rather than silently discard data.
fn is_torn_tail_error(error: &ScribeError) -> bool {
    matches!(error, ScribeError::Internal { detail } if detail.starts_with("WAL torn v8"))
}

/// Scribe-local metadata derived from one WAL slice record and its Arrow data.
///
/// This struct carries seal-key context and LSN range; it does NOT live inside
/// the `AuditEvent` (which is the canonical CONTRACTS §11 shape).
#[derive(Debug, Clone)]
pub struct ScribeAppendMeta {
    /// Opaque batch ID for dedup.
    pub batch_id: [u8; 16],
    /// Stable Arrow schema identity for logical retry comparison.
    pub schema_fingerprint: [u8; 32],
    /// XXH3-128 digest of canonical Arrow data, excluding managed correlation columns.
    pub data_digest: ContentDigest,
    /// Canonical Arrow data length, excluding managed correlation columns.
    pub data_len: u32,
    /// XXH3-128 digest of the exact WAL-v8 slice payload.
    pub payload_digest: ContentDigest,
    /// Exact WAL-v8 slice payload length.
    pub payload_len: u32,
    /// Zero-based ordinal in the committed batch slice set.
    pub slice_index: u32,
    /// Complete committed batch slice count.
    pub slice_count: u32,
    /// Number of rows accepted in this append.
    pub rows_accepted: usize,
    /// Minimum LSN for this append's WAL records.
    pub wal_lsn_min: WalLsn,
    /// Maximum LSN for this append's WAL records.
    pub wal_lsn_max: WalLsn,
    /// Canonical seal-key path components for this append.
    pub seal_key: String,
}

/// Exact retry identity retained with one active or immutable append slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScribeAppendPayloadIdentity {
    /// Stable caller batch identity.
    pub(crate) batch_id: [u8; 16],
    /// Stable Arrow schema identity.
    pub(crate) schema_fingerprint: [u8; 32],
    /// XXH3-128 digest of canonical Arrow data.
    pub(crate) data_digest: ContentDigest,
    /// Canonical Arrow data length.
    pub(crate) data_len: u32,
    /// Zero-based ordinal in the committed batch slice set.
    pub(crate) slice_index: u32,
    /// Complete committed batch slice count.
    pub(crate) slice_count: u32,
}

/// Compute CRC32C hash of the given bytes.
fn crc32c_hash(data: &[u8]) -> u32 {
    crc32c::crc32c(data)
}

/// Resets this thread's test-only count of replay payload allocations.
#[cfg(test)]
pub(crate) fn reset_replay_payload_allocations_for_test() {
    WAL_REPLAY_PAYLOAD_ALLOCATIONS.with(|count| count.set(0));
}

/// Returns this thread's test-only count of replay payload allocations.
#[cfg(test)]
pub(crate) fn replay_payload_allocations_for_test() -> u64 {
    WAL_REPLAY_PAYLOAD_ALLOCATIONS.with(std::cell::Cell::get)
}

/// Sums the `.wal` segment bytes under `root`, recursing into shard directories.
///
/// Tests compare this physical measurement before and after a refused or
/// rolled-back append to prove it left no bytes.
#[cfg(test)]
pub(crate) fn wal_file_bytes_for_test(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            match entry.metadata() {
                Ok(metadata) if metadata.is_dir() => wal_file_bytes_for_test(&path),
                Ok(metadata) if path.extension().is_some_and(|extension| extension == "wal") => {
                    metadata.len()
                }
                _ => 0,
            }
        })
        .sum()
}

/// WAL reader — reads segments and returns records.
#[derive(Debug)]
pub struct WalReader {
    pub(super) segments: Vec<Arc<WalSegment>>,
}

/// Stream identity and shard grouping used to merge WAL segments by LSN.
type WalStreams = BTreeMap<([u8; 16], i64), BTreeMap<u8, Vec<Arc<WalSegment>>>>;

impl WalReader {
    /// Open only segments belonging to `stream`.
    ///
    /// A Scribe WAL directory may retain segments from another writer epoch
    /// after a restart. The live-tail path is stream-scoped, so it must reject
    /// those segments at the read boundary. Tenant IDs are intentionally not a
    /// filter here: one pod stream can contain multiple tenants, while the
    /// tail response is scoped by the stream identity.
    pub fn open_directory(
        dir: impl AsRef<Path>,
        stream: StreamIdentity,
    ) -> Result<Self, ScribeError> {
        Self::open_directory_filtered(dir, Some(stream))
    }

    /// Open all segments in the given directory for replay.
    ///
    /// Replay intentionally reconstructs state across writer epochs. Callers
    /// serving a live stream must use [`Self::open_directory`] so stale or
    /// foreign stream segments are excluded at the read boundary.
    pub fn open_directory_unfiltered(dir: impl AsRef<Path>) -> Result<Self, ScribeError> {
        Self::open_directory_filtered(dir, None)
    }

    /// Opens bounded same-node segments from epochs older than the live writer.
    ///
    /// Recovery begins at the current node directory, so foreign or malformed
    /// WAL trees are never opened or charged as replay work. Eligible files are
    /// bounded by count, path length, individual size, and aggregate bytes
    /// before any record payload is inspected.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when eligible discovery exceeds a V1 bound, an
    /// eligible directory or file cannot be inspected, or segment identities
    /// are invalid, duplicated, or out of order.
    pub fn open_directory_for_recovery(
        dir: impl AsRef<Path>,
        current: StreamIdentity,
    ) -> Result<Self, ScribeError> {
        let node_dir = dir
            .as_ref()
            .join(current.node_id.as_uuid().simple().to_string());
        if !node_dir.exists() {
            return Ok(Self {
                segments: Vec::new(),
            });
        }
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(&node_dir).map_err(|error| ScribeError::Internal {
            detail: format!("failed to read WAL node directory: {error}"),
        })? {
            let entry = entry.map_err(|error| ScribeError::Internal {
                detail: format!("failed to read WAL epoch directory entry: {error}"),
            })?;
            if !entry.path().is_dir() {
                continue;
            }
            let Some(epoch) = entry
                .file_name()
                .to_str()
                .and_then(|value| value.parse::<i64>().ok())
            else {
                continue;
            };
            if epoch >= current.writer_epoch.as_i64() {
                continue;
            }
            collect_bounded_segment_paths(&entry.path(), &mut paths)?;
        }
        Self::open_paths(paths, Some(*current.node_id.as_uuid().as_bytes()))
    }

    /// Opens and orders every segment admitted by the optional stream filter.
    ///
    /// # Errors
    ///
    /// Returns the directory traversal, segment open/header validation,
    /// duplicate-sequence, or stream-ordering error encountered while building
    /// the reader.
    fn open_directory_filtered(
        dir: impl AsRef<Path>,
        stream: Option<StreamIdentity>,
    ) -> Result<Self, ScribeError> {
        let dir = dir.as_ref();
        if !dir.exists() {
            return Ok(Self {
                segments: Vec::new(),
            });
        }

        let mut paths = Vec::new();
        collect_segment_paths(dir, &mut paths)?;
        let mut reader = Self::open_paths(
            paths,
            stream.map(|stream| *stream.node_id.as_uuid().as_bytes()),
        )?;
        if let Some(stream) = stream {
            reader
                .segments
                .retain(|segment| segment.header().writer_epoch == stream.writer_epoch.as_i64());
        }
        Ok(reader)
    }

    /// Opens, sorts, and validates already-discovered WAL paths.
    ///
    /// A segment at or below its shard manifest's safe frontier holds nothing
    /// replay may restore, and a crash can leave it behind with an earlier
    /// part of one of its batches already deleted, so it is removed instead of
    /// read.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a segment cannot be opened, belongs to a
    /// different node, or duplicates an existing stream/shard/sequence key, a
    /// shard manifest cannot be read, or a covered segment cannot be removed.
    fn open_paths(paths: Vec<PathBuf>, node_filter: Option<[u8; 16]>) -> Result<Self, ScribeError> {
        let mut segments = Vec::new();
        for path in paths {
            if path.extension().and_then(|s| s.to_str()) == Some("wal") {
                let segment = WalSegment::open(&path)?;
                if node_filter.is_some_and(|node_id| segment.header().node_id != node_id) {
                    continue;
                }
                segments.push(Arc::new(segment));
            }
        }

        // Segment filenames are decimal sequence numbers, so lexicographic
        // path ordering would place `10.wal` before `2.wal`. Replay and live
        // tail both depend on physical stream order for LSN monotonicity;
        // sort by the self-describing header fields and use the path only as
        // a deterministic tie breaker for duplicate paths.
        segments.sort_by(|left, right| {
            let left_header = left.header();
            let right_header = right.header();
            left_header
                .node_id
                .cmp(&right_header.node_id)
                .then_with(|| left_header.writer_epoch.cmp(&right_header.writer_epoch))
                .then_with(|| left_header.shard_id.cmp(&right_header.shard_id))
                .then_with(|| left_header.seg_seq.cmp(&right_header.seg_seq))
                .then_with(|| left.path().cmp(right.path()))
        });

        for pair in segments.windows(2) {
            let left = pair[0].header();
            let right = pair[1].header();
            if left.node_id == right.node_id
                && left.writer_epoch == right.writer_epoch
                && left.shard_id == right.shard_id
                && left.seg_seq == right.seg_seq
            {
                return Err(ScribeError::Internal {
                    detail: "duplicate WAL stream/shard/segment identity".to_owned(),
                });
            }
        }

        let mut frontiers = HashMap::<PathBuf, Option<u64>>::new();
        let mut uncovered = Vec::with_capacity(segments.len());
        for segment in segments {
            let directory = segment.path().parent().map(Path::to_path_buf);
            let safe = match directory {
                None => None,
                Some(directory) => match frontiers.entry(directory) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let safe =
                            crate::scribe::manifest::read_manifest(entry.key().join("manifest"))?
                                .and_then(|manifest| manifest.safe_segment);
                        *entry.insert(safe)
                    }
                },
            };
            if safe.is_some_and(|safe| segment.header().seg_seq <= safe) {
                let path = segment.path().to_path_buf();
                drop(segment);
                WalWriter::delete_segment_file(&path)?;
            } else {
                uncovered.push(segment);
            }
        }

        Ok(Self {
            segments: uncovered,
        })
    }

    /// Read all records from all segments.
    ///
    /// Every caller lives in this module's own test suite: production recovery
    /// reads through the accounted replay visitor, which never materializes a
    /// whole WAL. The `cfg(test)` gate keeps the unbounded collector out of any
    /// build a server or SDK can link.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when segment framing, CRC, ordering, identity,
    /// payload decoding, or torn-tail recovery validation fails.
    #[cfg(test)]
    pub fn read_all_records(&self) -> Result<Vec<WalRecord>, ScribeError> {
        let mut all_records = Vec::new();
        self.for_each_stream_record(|_stream, _shard_id, _path, record| {
            all_records.push(record);
            Ok(())
        })?;
        Ok(all_records)
    }

    /// Visit records together with the self-described stream and shard that
    /// owns them.
    ///
    /// Recovery uses this form so records from an earlier writer epoch retain
    /// their original publication and manifest identity, and the exact
    /// `shard_id` from the segment header is threaded through to the visitor
    /// so that replayed appends can be dispatched back to their recorded lane
    /// without recomputing the routing key.
    ///
    /// # Errors
    /// Returns [`ScribeError`] when a segment cannot be read or its records
    /// fail WAL validation.
    #[cfg(test)]
    pub(crate) fn for_each_stream_record<F>(&self, visit: F) -> Result<(), ScribeError>
    where
        F: FnMut(StreamIdentity, u8, PathBuf, WalRecord) -> Result<(), ScribeError>,
    {
        let mut visit = visit;
        self.for_each_stream_record_accounted(None, None, None, |stream, shard, accounted| {
            let (path, record, memory) = accounted.into_parts();
            drop(memory);
            visit(stream, shard, path, record).map(|()| false)
        })
    }

    /// Visits records while reserving each declared payload before allocation.
    ///
    /// The reservation is derived only from a validated fixed header and stays
    /// live until the visitor returns. Replay therefore holds at most one
    /// separately accounted encoded record while it constructs the current
    /// decoded batch. When `pin_writer` is present, the visitor returns `true`
    /// only after the current record's complete group is durably settled; EOF
    /// may unlink the pinned segment only when its final callback returned true.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for admission refusal, invalid WAL framing,
    /// filesystem failures, non-monotonic ordering, or visitor failure.
    pub(crate) fn for_each_stream_record_accounted<F>(
        &self,
        governor: Option<&ScribeResources>,
        pin_writer: Option<&WalWriter>,
        fences: Option<FenceLookup<'_>>,
        mut visit: F,
    ) -> Result<(), ScribeError>
    where
        F: FnMut(StreamIdentity, u8, AccountedWalRecord) -> Result<bool, ScribeError>,
    {
        let mut streams: WalStreams = BTreeMap::new();
        for segment in &self.segments {
            let header = segment.header();
            streams
                .entry((header.node_id, header.writer_epoch))
                .or_default()
                .entry(header.shard_id)
                .or_default()
                .push(Arc::clone(segment));
        }
        for ((node_id, writer_epoch), shards) in streams {
            let stream = StreamIdentity::new(
                crate::stream_identity::NodeId::new(uuid::Uuid::from_bytes(node_id)),
                crate::stream_identity::WriterEpoch::new(writer_epoch),
            );
            let mut cursors = shards
                .into_iter()
                .map(|(shard_id, segments)| {
                    let pin_wal = pin_writer
                        .as_ref()
                        .map(|writer| writer.handle_for_shard(usize::from(shard_id)))
                        .transpose()?;
                    Ok((shard_id, ShardRecordCursor::new(segments, pin_wal)))
                })
                .collect::<Result<Vec<_>, ScribeError>>()?;
            let mut previous_lsn = None;
            loop {
                let mut selected: Option<(usize, WalLsn)> = None;
                for (index, (_shard_id, cursor)) in cursors.iter_mut().enumerate() {
                    let Some(lsn) = cursor.peek_lsn(fences)? else {
                        continue;
                    };
                    if selected.is_none_or(|(_, selected_lsn)| lsn < selected_lsn) {
                        selected = Some((index, lsn));
                    }
                }
                let Some((index, _)) = selected else {
                    break;
                };
                let (shard_id, cursor) = &mut cursors[index];
                let Some((path, record, payload_memory)) = cursor.take_record(governor, fences)?
                else {
                    continue;
                };
                if previous_lsn.is_some_and(|previous| record.lsn <= previous) {
                    return Err(ScribeError::Internal {
                        detail: "WAL v8 contains non-monotonic stream-wide committed LSNs"
                            .to_owned(),
                    });
                }
                previous_lsn = Some(record.lsn);
                cursor.segment_retirement_safe = visit(
                    stream,
                    *shard_id,
                    AccountedWalRecord {
                        path,
                        record,
                        payload_memory,
                    },
                )?;
            }
        }
        Ok(())
    }
}
