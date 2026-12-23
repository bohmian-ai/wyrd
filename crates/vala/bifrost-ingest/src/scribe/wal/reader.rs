//! WAL recovery reader, LSN-ordered multi-shard cursor, and torn-tail repair.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use uuid::Uuid;

use crate::contracts::ScribeError;
use crate::resources::{ScribeMemoryLease, ScribeResources};
use crate::stream_identity::StreamIdentity;

#[cfg(test)]
use super::WAL_RECOVERY_SYNC_COUNT;
use super::format::{
    DecodedWalRecordHeader, SEGMENT_HEADER_SIZE, WAL_RECOVERY_FILE_LIMIT, WAL_RECOVERY_PATH_LIMIT,
    WalRecord,
};
use super::segment::{WalSegment, WalSegmentRef};
use super::{
    FenceLookup, WalHandle, WalLsn, is_bad_record_error, is_torn_tail_error, record_wal_fsync,
    wal_io_error,
};

/// Lazy record cursor over one shard's ordered segment chain.
///
/// The cursor retains only a fixed record header while participating in the
/// stream-wide LSN merge. It allocates a payload only after that record is
/// selected as the next record in the stream.
#[derive(Debug)]
pub(super) struct ShardRecordCursor {
    /// Segments for one `(node, epoch, shard)` ordered by segment sequence.
    segments: Vec<Arc<WalSegment>>,
    /// Index of the next segment that has not yet been opened.
    next_segment: usize,
    /// Independently opened current segment used for replay and tail repair.
    file: Option<File>,
    /// Current segment path returned with the selected record.
    path: Option<PathBuf>,
    /// Byte offset at which the peeked record begins.
    record_offset: u64,
    /// Record tag of the current segment; a record carrying another is stale.
    segment_tag: u32,
    /// Validated header waiting for stream-wide LSN selection.
    header: Option<DecodedWalRecordHeader>,
    /// Last consumed LSN, spanning every ordered segment in this shard chain.
    previous_lsn: Option<WalLsn>,
    /// Existing WAL handle used to pin each segment while it is being read.
    pin_wal: Option<WalHandle>,
    /// Current segment pin retained until the reader proves the file complete.
    segment_pin: Option<ReplaySegmentPin>,
    /// Whether the final visited record left no unpublished group in this segment.
    pub(super) segment_retirement_safe: bool,
}

/// Pins one replay segment in the existing WAL retirement reference owner.
///
/// A failed or cancelled scan deliberately drops this object without releasing
/// its reference, preserving unread WAL until process restart. Successful EOF
/// consumes the pin through [`Self::release`].
#[derive(Debug)]
struct ReplaySegmentPin {
    /// Existing shard WAL handle that owns the retirement reference map.
    wal: WalHandle,
    /// Exact segment protected while its reader may still consume records.
    segment: WalSegmentRef,
}

impl ReplaySegmentPin {
    /// Acquires one reader-owned reference before a segment file is opened.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the existing WAL reference owner cannot
    /// retain the segment.
    fn acquire(wal: WalHandle, segment: WalSegmentRef) -> Result<Self, ScribeError> {
        wal.retain_segments(std::slice::from_ref(&segment))?;
        Ok(Self { wal, segment })
    }

    /// Releases the reader reference after the segment reaches a safe EOF.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when retirement reference settlement or durable
    /// closed-file deletion fails.
    fn release(self, delete_if_unreferenced: bool) -> Result<(), ScribeError> {
        self.wal
            .release_replay_pin(&self.segment, delete_if_unreferenced)
    }
}

impl ShardRecordCursor {
    /// Creates a lazy cursor for one ordered shard segment chain.
    #[must_use]
    pub(super) fn new(mut segments: Vec<Arc<WalSegment>>, wal: Option<WalHandle>) -> Self {
        segments.sort_by(|left, right| {
            left.header()
                .seg_seq
                .cmp(&right.header().seg_seq)
                .then_with(|| left.path().cmp(right.path()))
        });
        Self {
            segments,
            next_segment: 0,
            file: None,
            path: None,
            record_offset: SEGMENT_HEADER_SIZE as u64,
            segment_tag: 0,
            header: None,
            previous_lsn: None,
            pin_wal: wal,
            segment_pin: None,
            segment_retirement_safe: false,
        }
    }

    /// Returns the next validated LSN without allocating its payload.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a segment cannot be opened or positioned,
    /// a complete header is invalid, or torn-tail repair cannot be persisted.
    pub(super) fn peek_lsn(
        &mut self,
        fences: Option<FenceLookup<'_>>,
    ) -> Result<Option<WalLsn>, ScribeError> {
        self.ensure_header(fences)?;
        Ok(self.header.as_ref().map(|header| header.lsn))
    }

    /// Consumes the selected record and authenticates its payload and CRC.
    ///
    /// A torn final payload or CRC is truncated and returns `None`; the caller
    /// can continue with the next segment. Complete corruption fails closed.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for payload corruption, non-monotonic shard LSN,
    /// filesystem errors, or a failed durable torn-tail repair.
    pub(super) fn take_record(
        &mut self,
        governor: Option<&ScribeResources>,
        fences: Option<FenceLookup<'_>>,
    ) -> Result<Option<(PathBuf, WalRecord, Option<ScribeMemoryLease>)>, ScribeError> {
        self.ensure_header(fences)?;
        let Some(header) = self.header.take() else {
            return Ok(None);
        };
        if governor.is_some_and(|governor| {
            header.payload_bytes() > governor.maximum_ingress_envelope_bytes()
        }) {
            return Err(ScribeError::IngestBusy {
                table: "WAL recovery segment".to_owned(),
            });
        }
        // The fixed header is validated before this reservation. Holding the
        // lease across decode and the visitor prevents the payload allocation
        // from ever becoming unaccounted recovery memory.
        let payload_memory = governor
            .map(|governor| {
                governor.try_reserve_maintenance(
                    crate::resources::scribe_memory::MemoryCategory::Decode,
                    header.payload_bytes(),
                )
            })
            .transpose()?;
        let file = self.file.as_mut().ok_or_else(|| ScribeError::Internal {
            detail: "WAL replay cursor lost its current segment".to_owned(),
        })?;
        let record = match WalRecord::decode_payload_from(file, &header) {
            Ok(record) => record,
            Err(error) if is_torn_tail_error(&error) => {
                self.repair_torn_tail()?;
                return Ok(None);
            }
            Err(error) if is_bad_record_error(&error) => {
                self.end_at_bad_record(error, fences)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if self
            .previous_lsn
            .is_some_and(|previous| record.lsn <= previous)
        {
            return Err(ScribeError::Internal {
                detail: "WAL v8 contains non-monotonic committed LSNs across ordered segments"
                    .to_owned(),
            });
        }
        self.previous_lsn = Some(record.lsn);
        let path = self.path.clone().ok_or_else(|| ScribeError::Internal {
            detail: "WAL replay cursor lost its segment path".to_owned(),
        })?;
        Ok(Some((path, record, payload_memory)))
    }

    /// Advances through clean segment ends until one header or stream EOF exists.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] for open, seek, header validation, or torn-tail
    /// repair failures.
    fn ensure_header(&mut self, fences: Option<FenceLookup<'_>>) -> Result<(), ScribeError> {
        while self.header.is_none() {
            if self.file.is_none() && !self.open_next_segment()? {
                return Ok(());
            }
            let file = self.file.as_mut().ok_or_else(|| ScribeError::Internal {
                detail: "WAL replay cursor failed to retain an opened segment".to_owned(),
            })?;
            self.record_offset = file
                .stream_position()
                .map_err(|error| ScribeError::Internal {
                    detail: format!("WAL record position failed: {error}"),
                })?;
            match WalRecord::decode_header_from(file, self.segment_tag) {
                Ok(Some(header)) => self.header = Some(header),
                Ok(None) => {
                    self.file = None;
                    self.path = None;
                    if let Some(pin) = self.segment_pin.take() {
                        pin.release(self.segment_retirement_safe)?;
                    }
                    self.segment_retirement_safe = false;
                }
                Err(error) if is_torn_tail_error(&error) => self.repair_torn_tail()?,
                Err(error) if is_bad_record_error(&error) => {
                    self.end_at_bad_record(error, fences)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Ends this shard chain at the complete but invalid record at
    /// `record_offset` when it lies in the unacknowledged tail.
    ///
    /// One fsync makes a group's SLICE and COMMIT records durable together,
    /// so a crash during it can leave any of the group's blocks unwritten. No
    /// batch of that group was acknowledged: its fence commits only after the
    /// fsync. The record is in that tail when it is in the chain's last
    /// segment and the stream's newest fence lies before it; the chain is then
    /// truncated there exactly like a torn tail.
    ///
    /// # Errors
    ///
    /// Returns `error` when no fence authority is supplied or a later segment
    /// follows, an error naming the fence when an acknowledged COMMIT lies at
    /// or beyond the record, or the fence lookup or truncation failure.
    fn end_at_bad_record(
        &mut self,
        error: ScribeError,
        fences: Option<FenceLookup<'_>>,
    ) -> Result<(), ScribeError> {
        let Some(fences) = fences else {
            return Err(error);
        };
        let Some(segment) = self
            .segments
            .last()
            .filter(|_| self.next_segment == self.segments.len())
        else {
            return Err(error);
        };
        let header = segment.header();
        let (seg_seq, shard_id) = (header.seg_seq, header.shard_id);
        let stream = StreamIdentity::new(
            crate::stream_identity::NodeId::new(Uuid::from_bytes(header.node_id)),
            crate::stream_identity::WriterEpoch::new(header.writer_epoch),
        );
        let acknowledged = fences(stream, shard_id)?.filter(|fence| {
            fence.segment_sequence >= seg_seq
                && self.previous_lsn.is_none_or(|last| fence.lsn > last)
        });
        if let Some(fence) = acknowledged {
            return Err(ScribeError::Internal {
                detail: format!(
                    "WAL v8 bad record precedes acknowledged COMMIT LSN {} in segment {}: {error}",
                    fence.lsn, fence.segment_sequence
                ),
            });
        }
        tracing::warn!(
            segment = ?self.path,
            offset = self.record_offset,
            last_lsn = ?self.previous_lsn,
            %error,
            "WAL recovery ended a shard chain at its first bad record, in the unacknowledged tail"
        );
        self.repair_torn_tail()
    }

    /// Opens and positions the next segment in this shard chain.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the segment cannot be opened or positioned
    /// immediately after its already-validated prologue.
    fn open_next_segment(&mut self) -> Result<bool, ScribeError> {
        let Some(segment) = self.segments.get(self.next_segment) else {
            return Ok(false);
        };
        self.next_segment = self.next_segment.saturating_add(1);
        self.segment_retirement_safe = false;
        self.segment_tag = segment.header().record_tag();
        if let Some(wal) = self.pin_wal.as_ref() {
            self.segment_pin = Some(ReplaySegmentPin::acquire(wal.clone(), segment.reference())?);
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(segment.path())
            .map_err(|error| wal_io_error("failed to open WAL segment for replay", &error))?;
        file.seek(SeekFrom::Start(SEGMENT_HEADER_SIZE as u64))
            .map_err(|error| wal_io_error("failed to seek WAL segment for replay", &error))?;
        self.path = Some(segment.path().to_path_buf());
        self.file = Some(file);
        Ok(true)
    }

    /// Truncates and fsyncs the current incomplete final record.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when a later segment proves the torn record is
    /// not the stream tail, or when truncation or the repair fsync fails.
    fn repair_torn_tail(&mut self) -> Result<(), ScribeError> {
        if self.next_segment < self.segments.len() {
            return Err(ScribeError::Internal {
                detail: "WAL v8 contains a torn record before a later shard segment".to_owned(),
            });
        }
        let file = self.file.as_mut().ok_or_else(|| ScribeError::Internal {
            detail: "WAL torn-tail repair lost its current segment".to_owned(),
        })?;
        file.set_len(self.record_offset)
            .map_err(|error| wal_io_error("WAL torn-tail truncation failed", &error))?;
        let started = Instant::now();
        #[cfg(test)]
        WAL_RECOVERY_SYNC_COUNT.with(|count| count.set(count.get() + 1));
        let result = file
            .sync_data()
            .map_err(|error| wal_io_error("WAL torn-tail sync failed", &error));
        record_wal_fsync(&result, started);
        result?;
        self.file = None;
        self.path = None;
        self.header = None;
        if let Some(pin) = self.segment_pin.take() {
            pin.release(self.segment_retirement_safe)?;
        }
        self.segment_retirement_safe = false;
        Ok(())
    }
}

/// One validated WAL record paired with its already-charged payload owner.
///
/// Field order keeps the record alive until the payload lease is released on
/// every callback exit. Replay consumes the value to merge that lease into its
/// Decode owner without a release-and-reacquire window.
pub(crate) struct AccountedWalRecord {
    /// Durable segment path contributing the record.
    pub(super) path: PathBuf,
    /// Validated decoded WAL record.
    pub(super) record: WalRecord,
    /// Root-backed payload lease present for governed replay.
    pub(super) payload_memory: Option<ScribeMemoryLease>,
}

impl AccountedWalRecord {
    /// Separates the owned record handoff for replay assembly.
    pub(crate) fn into_parts(self) -> (PathBuf, WalRecord, Option<ScribeMemoryLease>) {
        (self.path, self.record, self.payload_memory)
    }
}

pub(super) fn collect_segment_paths(
    dir: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), ScribeError> {
    for entry in std::fs::read_dir(dir).map_err(|error| ScribeError::Internal {
        detail: format!("failed to read WAL directory: {error}"),
    })? {
        let entry = entry.map_err(|error| ScribeError::Internal {
            detail: format!("failed to read WAL directory entry: {error}"),
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_segment_paths(&path, paths)?;
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("wal") {
            paths.push(path);
        }
    }
    Ok(())
}

/// Collects eligible WAL paths within structural V1 recovery limits.
///
/// # Errors
///
/// Returns [`ScribeError`] for filesystem failures or when file count, path,
/// or path bounds are exceeded.
pub(super) fn collect_bounded_segment_paths(
    dir: &Path,
    paths: &mut Vec<PathBuf>,
) -> Result<(), ScribeError> {
    for entry in std::fs::read_dir(dir).map_err(|error| ScribeError::Internal {
        detail: format!("failed to read eligible WAL directory: {error}"),
    })? {
        let entry = entry.map_err(|error| ScribeError::Internal {
            detail: format!("failed to read eligible WAL directory entry: {error}"),
        })?;
        let path = entry.path();
        if path.is_dir() {
            collect_bounded_segment_paths(&path, paths)?;
            continue;
        }
        if path.extension().and_then(|extension| extension.to_str()) != Some("wal") {
            continue;
        }
        if path.as_os_str().as_encoded_bytes().len() > WAL_RECOVERY_PATH_LIMIT {
            return Err(ScribeError::Internal {
                detail: "eligible WAL path exceeds recovery limit".to_owned(),
            });
        }
        if paths.len() == WAL_RECOVERY_FILE_LIMIT {
            return Err(ScribeError::IngestBusy {
                table: "WAL recovery file inventory".to_owned(),
            });
        }
        paths.push(path);
    }
    Ok(())
}
