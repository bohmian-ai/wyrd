//! Single WAL segment file owner: atomic creation, recycling, vectored appends, and group `fdatasync`.

use std::fs::{File, OpenOptions};
use std::io::{self, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::contracts::ScribeError;

use super::format::{
    MAX_RECORD_PIECES, RECORD_HEADER_SIZE, SEGMENT_HEADER_SIZE, SegmentHeader, WalRecord,
    write_all_vectored,
};
#[cfg(test)]
use super::{WAL_PARTIAL_WRITE, WAL_RECOVERY_SYNC_COUNT};
use super::{is_torn_tail_error, record_wal_append, record_wal_fsync, wal_io_error};

/// WAL segment — one file in a fixed pod-local shard stream.
#[derive(Debug)]
pub struct WalSegment {
    path: PathBuf,
    file: Mutex<File>,
    pub(super) header: SegmentHeader,
    /// Whether this file was recycled from a retired segment, so bytes past
    /// the logical end are an older segment's records until [`Self::trim`].
    recycled: bool,
    /// Second descriptor for the same open file, so `fdatasync` runs without
    /// holding `file` and appends continue while a sync is in flight.
    sync_file: File,
    /// Count of appends whose bytes are fully written, bumped under `file`
    /// after the write returns.
    appended: AtomicU64,
    /// Highest `appended` count a successful `fdatasync` covered, or `None`
    /// once an `fdatasync` failed. Holding this lock serializes syncs, not
    /// appends: a sync that finds its own append already covered by a
    /// finished sync skips its `fdatasync`. This is the WAL's group commit.
    /// After a failure no later sync of the segment can prove an append
    /// durable, because a retried `fdatasync` can report success for pages
    /// the failed one dropped; a sync waiting on the failing one sees this
    /// under the same lock, before the writer is faulted.
    pub(super) synced: Mutex<Option<u64>>,
}

/// Stable filesystem identity for one closed WAL segment.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WalSegmentRef {
    /// Segment path retained until manifest publication and grace expiry.
    pub path: PathBuf,
}

/// Test-only WAL sync fault injections shared by every handle of one writer.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub(super) struct WalFaults {
    /// Fails the next group sync before the durable acknowledgment boundary.
    pub(super) sync_failure: std::sync::atomic::AtomicBool,
    /// Fails the next step after sync and before memtable insertion.
    pub(super) post_sync_failure: std::sync::atomic::AtomicBool,
    /// The slices of the last group that fault left retained after its
    /// completed sync, unanswered; empty until one is.
    pub(super) post_sync_held:
        tokio::sync::watch::Sender<Vec<crate::scribe::preprocess::AppendSliceId>>,
    /// Refuses every append as a full device until cleared.
    pub(super) storage_full: std::sync::atomic::AtomicBool,
}

impl WalSegment {
    /// Create a new WAL segment file at the given path.
    pub fn create(path: impl AsRef<Path>, header: SegmentHeader) -> Result<Self, ScribeError> {
        let path = path.as_ref();
        let tmp_path = path.with_extension("tmp");

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|error| wal_io_error("failed to create WAL segment temp file", &error))?;

        header
            .write_to(&mut file)
            .map_err(|error| wal_io_error("failed to write WAL segment header", &error))?;

        file.sync_all()
            .map_err(|error| wal_io_error("failed to fsync WAL segment temp file", &error))?;

        drop(file);

        std::fs::rename(&tmp_path, path)
            .map_err(|error| wal_io_error("failed to rename WAL segment", &error))?;

        if let Some(parent) = path.parent() {
            let parent_file = File::open(parent)
                .map_err(|error| wal_io_error("failed to open WAL segment parent dir", &error))?;
            parent_file
                .sync_all()
                .map_err(|error| wal_io_error("failed to fsync WAL segment parent dir", &error))?;
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|error| wal_io_error("failed to open WAL segment for append", &error))?;
        file.seek(SeekFrom::End(0))
            .map_err(|error| wal_io_error("failed to position WAL segment for append", &error))?;

        Self::from_file(path, file, header, false)
    }

    /// Turns a retired segment file at `free` into the new segment `path`.
    ///
    /// Appends then overwrite blocks the filesystem already allocated, so a
    /// group's `fdatasync` writes data without the inode size or allocation
    /// change that otherwise commits a filesystem journal transaction. The
    /// new header is durable before the rename names the file; until a later
    /// append overwrites them, the old records past the logical end carry
    /// another segment tag and read as bad records.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::WalDiskFull`] or [`ScribeError::Internal`] when
    /// the header write, its sync, the rename, or the directory sync fails.
    pub fn recycle(
        free: impl AsRef<Path>,
        path: impl AsRef<Path>,
        header: SegmentHeader,
    ) -> Result<Self, ScribeError> {
        let path = path.as_ref();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(free.as_ref())
            .map_err(|error| wal_io_error("failed to open recycled WAL segment", &error))?;
        header
            .write_to(&mut file)
            .map_err(|error| wal_io_error("failed to write recycled WAL segment header", &error))?;
        file.sync_data()
            .map_err(|error| wal_io_error("failed to fsync recycled WAL segment header", &error))?;
        std::fs::rename(free.as_ref(), path)
            .map_err(|error| wal_io_error("failed to rename recycled WAL segment", &error))?;
        if let Some(parent) = path.parent() {
            File::open(parent)
                .and_then(|directory| directory.sync_all())
                .map_err(|error| wal_io_error("failed to fsync WAL segment parent dir", &error))?;
        }
        Self::from_file(path, file, header, true)
    }

    /// Cuts a recycled segment's stale bytes off at `logical_len` and syncs it.
    ///
    /// Called before the segment stops being the stream's current one, so
    /// only the chain's last segment can ever end in stale records, where
    /// replay's fence check decides them. A segment created fresh has no
    /// stale bytes and this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the lock is poisoned or the
    /// truncation or its sync fails.
    pub(super) fn trim(&self, logical_len: u64) -> Result<(), ScribeError> {
        if !self.recycled {
            return Ok(());
        }
        let file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (trim)".to_owned(),
        })?;
        file.set_len(logical_len)
            .map_err(|error| wal_io_error("failed to trim recycled WAL segment", &error))?;
        file.sync_all()
            .map_err(|error| wal_io_error("failed to sync trimmed WAL segment", &error))
    }

    /// Wraps an open segment file with the second descriptor its syncs use.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::Internal`] when the descriptor cannot be cloned.
    fn from_file(
        path: &Path,
        file: File,
        header: SegmentHeader,
        recycled: bool,
    ) -> Result<Self, ScribeError> {
        let sync_file = file
            .try_clone()
            .map_err(|error| wal_io_error("failed to clone WAL segment descriptor", &error))?;
        Ok(Self {
            path: path.to_path_buf(),
            file: Mutex::new(file),
            header,
            recycled,
            sync_file,
            appended: AtomicU64::new(0),
            synced: Mutex::new(Some(0)),
        })
    }

    /// Open an existing WAL segment for reading.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ScribeError> {
        let path = path.as_ref();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| ScribeError::Internal {
                detail: format!("failed to open WAL segment: {e}"),
            })?;

        let mut header_buf = [0u8; SEGMENT_HEADER_SIZE];
        file.read_exact(&mut header_buf)
            .map_err(|e| ScribeError::Internal {
                detail: format!("failed to read WAL segment header: {e}"),
            })?;

        let header = SegmentHeader::decode(&header_buf)?;

        Self::from_file(path, file, header, false)
    }

    /// Append a record to the segment without forcing it to stable storage.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::WalDiskFull`] when the filesystem refuses the
    /// write for capacity, or [`ScribeError::Internal`] when the segment lock
    /// is poisoned or another write failure occurs.
    pub fn append(&self, record: &WalRecord) -> Result<(), ScribeError> {
        let span =
            tracing::debug_span!("bifrost.scribe.wal.append", outcome = tracing::field::Empty);
        let _entered = span.enter();
        let encoded = record.encode(self.header.record_tag());
        let mut file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (append)".to_string(),
        })?;

        let started = Instant::now();
        let result = file.write_all(&encoded).map_err(|e| {
            if e.kind() == io::ErrorKind::StorageFull || e.raw_os_error() == Some(28) {
                ScribeError::WalDiskFull
            } else {
                ScribeError::Internal {
                    detail: format!("WAL record write failed: {e}"),
                }
            }
        });
        self.appended.fetch_add(1, Ordering::Release);
        record_wal_append(&result, encoded.len(), started);
        span.record("outcome", if result.is_ok() { "success" } else { "failed" });
        result
    }

    /// Streams one fixed header and borrowed payload parts at `offset`, the
    /// segment's logical end, without a frame copy.
    ///
    /// # Errors
    ///
    /// Returns a WAL IO error when any part cannot be written. The caller owns
    /// rollback to the measured pre-append file length.
    pub(super) fn append_borrowed(
        &self,
        header: &[u8; RECORD_HEADER_SIZE],
        payload_parts: &[&[u8]],
        crc: [u8; 4],
        encoded_len: usize,
        offset: u64,
    ) -> Result<(), ScribeError> {
        let span =
            tracing::debug_span!("bifrost.scribe.wal.append", outcome = tracing::field::Empty);
        let _entered = span.enter();
        let mut file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (borrowed append)".to_owned(),
        })?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| wal_io_error("WAL record seek failed", &error))?;
        #[cfg(test)]
        if WAL_PARTIAL_WRITE.with(|flag| flag.replace(false)) {
            let started = Instant::now();
            let prefix = header.len().max(1) / 2;
            let result = file
                .write_all(&header[..prefix])
                .map_err(|error| wal_io_error("WAL partial record write failed", &error))
                .and_then(|()| {
                    Err(ScribeError::Internal {
                        detail: "injected partial WAL write".to_owned(),
                    })
                });
            record_wal_append(&result, encoded_len, started);
            span.record("outcome", "failed");
            return result;
        }
        let started = Instant::now();
        let result = (|| -> Result<(), ScribeError> {
            let pieces = payload_parts.len() + 2;
            if pieces > MAX_RECORD_PIECES {
                return Err(ScribeError::Internal {
                    detail: "WAL record has more payload parts than one vectored write holds"
                        .to_owned(),
                });
            }
            let mut slices = [IoSlice::new(&[]); MAX_RECORD_PIECES];
            slices[0] = IoSlice::new(header);
            for (slot, part) in slices[1..].iter_mut().zip(payload_parts) {
                *slot = IoSlice::new(part);
            }
            slices[pieces - 1] = IoSlice::new(&crc);
            write_all_vectored(&mut *file, &mut slices[..pieces])
                .map_err(|error| wal_io_error("WAL record write failed", &error))
        })();
        self.appended.fetch_add(1, Ordering::Release);
        record_wal_append(&result, encoded_len, started);
        span.record("outcome", if result.is_ok() { "success" } else { "failed" });
        result
    }

    /// Restores the exact pre-append file length after a failed record write.
    ///
    /// # Errors
    ///
    /// Returns an internal WAL error when truncation or the repair fsync fails.
    pub(super) fn rollback_failed_append(&self, prior_len: u64) -> Result<(), ScribeError> {
        let file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned during append rollback".to_owned(),
        })?;
        file.set_len(prior_len)
            .map_err(|error| wal_io_error("failed to truncate rejected WAL append", &error))?;
        file.sync_data()
            .map_err(|error| wal_io_error("failed to fsync rejected WAL rollback", &error))
    }

    /// Force all appended data for this segment to stable storage.
    ///
    /// The sync covers every append whose write finished before it started;
    /// appends that land during the `fdatasync` wait for the next sync. A
    /// sync that finds its caller's appends already covered by a finished
    /// sync returns without an `fdatasync`. Once a sync of this segment has
    /// failed, every later sync fails too.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError::WalDiskFull`] or [`ScribeError::Internal`] when
    /// the data sync fails or the sync lock is poisoned, and
    /// [`ScribeError::IngressClosed`] after an earlier sync of this segment
    /// failed.
    pub fn sync_data(&self) -> Result<(), ScribeError> {
        let span =
            tracing::debug_span!("bifrost.scribe.wal.fsync", outcome = tracing::field::Empty);
        let _entered = span.enter();
        let target = self.appended.load(Ordering::Acquire);
        let mut synced = self.synced.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment sync lock poisoned (sync_data)".to_string(),
        })?;
        let Some(covered_count) = *synced else {
            span.record("outcome", "failed");
            return Err(ScribeError::IngressClosed);
        };
        if covered_count >= target {
            span.record("outcome", "covered");
            return Ok(());
        }
        let covered = self.appended.load(Ordering::Acquire);
        let started = Instant::now();
        let result = self.sync_file.sync_data().map_err(|e| {
            if e.kind() == io::ErrorKind::StorageFull || e.raw_os_error() == Some(28) {
                ScribeError::WalDiskFull
            } else {
                ScribeError::Internal {
                    detail: format!("WAL data sync failed: {e}"),
                }
            }
        });
        record_wal_fsync(&result, started);
        *synced = result.is_ok().then_some(covered);
        span.record("outcome", if result.is_ok() { "success" } else { "failed" });
        result
    }

    /// Append a record and force it to stable storage.
    pub fn append_and_fsync(&self, record: &WalRecord) -> Result<(), ScribeError> {
        self.append(record)?;
        self.sync_data()?;
        Ok(())
    }

    /// Read all records from the segment.
    ///
    /// # Errors
    ///
    /// Returns the framing, checksum, ordering, lock, seek, read, or torn-tail
    /// repair error reported while visiting the segment.
    pub fn read_records(&self) -> Result<Vec<WalRecord>, ScribeError> {
        let mut records: Vec<WalRecord> = Vec::new();
        self.for_each_record(|record| {
            records.push(record);
            Ok(())
        })?;
        Ok(records)
    }

    /// Visit complete records incrementally, truncating a torn tail before
    /// returning. Replay uses this to avoid constructing a directory-wide
    /// `Vec<(segment, record)>` before grouping state. Structural, CRC, and
    /// non-monotonic committed-prefix failures are returned without mutation.
    ///
    /// # Errors
    ///
    /// Returns [`ScribeError`] when the segment cannot be read or synced, the
    /// visitor fails, or a committed prefix violates the v8 frame or LSN
    /// invariants. A short final record is the sole truncation case.
    pub(crate) fn for_each_record<F>(&self, mut visit: F) -> Result<(), ScribeError>
    where
        F: FnMut(WalRecord) -> Result<(), ScribeError>,
    {
        let mut file = self.file.lock().map_err(|_| ScribeError::Internal {
            detail: "WAL segment file lock poisoned (read_records)".to_string(),
        })?;
        file.seek(SeekFrom::Start(SEGMENT_HEADER_SIZE as u64))
            .map_err(|e| ScribeError::Internal {
                detail: format!("WAL segment seek failed: {e}"),
            })?;

        let mut previous_lsn = None;
        loop {
            let record_offset = file
                .stream_position()
                .map_err(|error| ScribeError::Internal {
                    detail: format!("WAL record position failed: {error}"),
                })?;
            match WalRecord::decode_from(&mut *file, self.header.record_tag()) {
                Ok(Some(record)) => {
                    if previous_lsn.is_some_and(|previous| record.lsn <= previous) {
                        return Err(ScribeError::Internal {
                            detail: "WAL v8 contains non-monotonic committed LSNs".to_owned(),
                        });
                    }
                    previous_lsn = Some(record.lsn);
                    visit(record)?;
                }
                Ok(None) => break,
                Err(error) if is_torn_tail_error(&error) => {
                    file.set_len(record_offset)
                        .map_err(|error| ScribeError::Internal {
                            detail: format!("WAL torn-tail truncation failed: {error}"),
                        })?;
                    let started = Instant::now();
                    #[cfg(test)]
                    WAL_RECOVERY_SYNC_COUNT.with(|count| count.set(count.get() + 1));
                    let sync_result = file.sync_data().map_err(|error| ScribeError::Internal {
                        detail: format!("WAL torn-tail sync failed: {error}"),
                    });
                    record_wal_fsync(&sync_result, started);
                    sync_result?;
                    break;
                }
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    /// Get the segment header.
    #[must_use]
    pub fn header(&self) -> &SegmentHeader {
        &self.header
    }

    /// Get the segment path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the immutable identity used by persistence and retirement.
    #[must_use]
    pub fn reference(&self) -> WalSegmentRef {
        WalSegmentRef {
            path: self.path.clone(),
        }
    }
}
