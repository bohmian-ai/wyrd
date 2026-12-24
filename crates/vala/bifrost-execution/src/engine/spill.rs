//! Governed disk-backed record spilling for [`super::block_store::BlockStore`]
//! and [`super::owner::OwnerFold`].
//!
//! [`SpillStore`] writes validated `u64`-word record blocks into one
//! query-governed [`SpillFile`] opened through DataFusion's [`DiskManager`]
//! using [`CpuLanes::off_lane`] for every blocking filesystem operation.
//! [`SpillStore::seal`] produces an immutable [`SealedSpillRun`] implementing
//! [`PartitionInput`] so [`super::owner::OwnerFold`] consumes spilled runs
//! through the exact same reduction semantics as resident blocks. Dropping the
//! last `Arc<SealedSpillRun>` drops the [`SpillFile`], deleting the file and
//! releasing its scratch-ledger charge.

use std::io::{BufReader, BufWriter, Read as _, Seek as _, SeekFrom, Write as _};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::disk_manager::DiskManager;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::execution::{SpillFile, SpillWriter};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::resources::CpuLanes;

use crate::resources::memory::TrackedReservation;

use super::owner::PartitionInput;

/// Magic header identifying a valid native record spill frame (`"BRSP"`).
const SPILL_FRAME_MAGIC: u32 = 0x4252_5350;

/// Serialized header size in bytes:
/// `magic(4) + partition(4) + record_words(4) + record_count(4) + payload_bytes(8)`.
const SPILL_HEADER_BYTES: usize = 24;

/// Bounded write/read I/O buffer size (`4 KiB`).
const SPILL_IO_BUF_BYTES: usize = 4_096;

/// Bounded streaming refill chunk size in `u64` words (`4,096` words = `32 KiB`).
const REFILL_CHUNK_WORDS: usize = 4_096;

/// Sentinel head index indicating an empty partition frame chain.
const NO_FRAME: u32 = u32::MAX;

/// Initial frame-index allocation capacity when the first frame is written.
const FRAME_INDEX_INIT_CAP: usize = 16;

/// Checks cooperative cancellation before blocking spill I/O.
fn check_spill_cancel(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Governed writable disk-backed spill run for native `u64`-word record blocks.
pub(crate) struct SpillStore {
    /// Query-governed spill file deleted on last `Arc` drop.
    file: Arc<dyn SpillFile>,
    /// Bounded buffered writer over the governed [`SpillWriter`].
    writer: BufWriter<Box<dyn SpillWriter>>,
    /// Per-partition linked-list head into [`Self::frame_index`].
    part_heads: Vec<u32>,
    /// Per-partition total spilled record counts.
    part_records: Vec<usize>,
    /// Flat `(file_offset, next_frame_idx)` table for O(frames_in_p) refill.
    frame_index: Vec<(u64, u32)>,
    /// Memory reservation covering directory, frame index, and write buffer.
    reservation: TrackedReservation,
    /// Query memory pool retained for governed refill admission.
    pool: Arc<dyn MemoryPool>,
    /// Number of `u64` words per native record.
    record_words: usize,
    /// Current logical byte offset in the spill file.
    bytes_written: u64,
    /// Total complete frames written across all partitions.
    #[cfg(test)]
    frames_written: u64,
    /// Total records spilled across all partitions.
    #[cfg(test)]
    records_spilled: u64,
}

/// Returns the index of the frame written after `frames` earlier ones.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] once the index would reach
/// [`NO_FRAME`], which ends a frame chain and so can name no frame.
fn next_frame_index(frames: usize) -> DataFusionResult<u32> {
    u32::try_from(frames)
        .ok()
        .filter(|&index| index != NO_FRAME)
        .ok_or_else(|| {
            DataFusionError::Execution("spill frame index capacity exhausted".to_owned())
        })
}

impl SpillStore {
    /// Opens a governed spill file through `disk_manager`, admitting directory
    /// and write-buffer memory against `pool` before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `num_partitions == 0`, `record_words == 0`,
    /// memory admission fails, spill is disabled, or opening the spill file fails.
    pub(crate) fn new(
        disk_manager: &Arc<DiskManager>,
        num_partitions: usize,
        record_words: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        if num_partitions == 0 || record_words == 0 {
            return Err(DataFusionError::Internal(
                "SpillStore requires non-zero partitions and record_words".to_owned(),
            ));
        }
        let dir_bytes = num_partitions
            .checked_mul(size_of::<u32>() + size_of::<usize>())
            .and_then(|b| b.checked_add(SPILL_IO_BUF_BYTES))
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("spill directory byte overflow".to_owned())
            })?;
        let mut reservation = TrackedReservation::new("bifrost-engine-spill-store", pool);
        reservation.try_grow(dir_bytes)?;

        let file = CpuLanes::off_lane(|| disk_manager.create_tmp_file("bifrost_engine_spill"))?;
        let writer = CpuLanes::off_lane(|| file.open_writer())?;

        Ok(Self {
            file,
            writer: BufWriter::with_capacity(SPILL_IO_BUF_BYTES, writer),
            part_heads: vec![NO_FRAME; num_partitions],
            part_records: vec![0; num_partitions],
            frame_index: Vec::new(),
            reservation,
            pool: Arc::clone(pool),
            record_words,
            bytes_written: 0,
            #[cfg(test)]
            frames_written: 0,
            #[cfg(test)]
            records_spilled: 0,
        })
    }

    /// Writes one complete record block for `partition` to disk and publishes
    /// its frame index entry only after the write completes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if cancelled, `partition` is out of bounds,
    /// `words` is misaligned to `record_words`, memory/scratch admission fails,
    /// or the underlying write fails.
    pub(crate) fn write_block(
        &mut self,
        partition: u32,
        words: &[u64],
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        check_spill_cancel(cancel)?;
        if words.is_empty() {
            return Ok(());
        }
        let part_idx = partition as usize;
        if part_idx >= self.part_heads.len() {
            return Err(DataFusionError::Execution(format!(
                "spill partition {partition} out of bounds ({})",
                self.part_heads.len()
            )));
        }
        if !words.len().is_multiple_of(self.record_words) {
            return Err(DataFusionError::Execution(format!(
                "spill block length {} is not a multiple of record_words {}",
                words.len(),
                self.record_words
            )));
        }
        let record_count = words.len() / self.record_words;
        let record_count_u32 = u32::try_from(record_count).map_err(|_| {
            DataFusionError::Execution("spill block record count exceeds u32::MAX".to_owned())
        })?;
        let record_words_u32 = u32::try_from(self.record_words).map_err(|_| {
            DataFusionError::Execution("spill record_words exceeds u32::MAX".to_owned())
        })?;
        let payload_bytes_usize = words.len().checked_mul(size_of::<u64>()).ok_or_else(|| {
            DataFusionError::Execution("spill block payload byte count overflow".to_owned())
        })?;
        let payload_bytes = u64::try_from(payload_bytes_usize).map_err(|_| {
            DataFusionError::Execution("spill block payload byte count exceeds u64".to_owned())
        })?;
        let frame_idx = next_frame_index(self.frame_index.len())?;

        // Admit frame-index growth before writing.
        if self.frame_index.len() == self.frame_index.capacity() {
            let old_cap = self.frame_index.capacity();
            let new_cap = if old_cap == 0 {
                FRAME_INDEX_INIT_CAP
            } else {
                old_cap.saturating_mul(2)
            }
            .min(NO_FRAME as usize);
            let grow_bytes = new_cap
                .saturating_sub(old_cap)
                .checked_mul(size_of::<(u64, u32)>())
                .ok_or_else(|| {
                    DataFusionError::ResourcesExhausted("spill index byte overflow".to_owned())
                })?;
            self.reservation.try_grow(grow_bytes)?;
            self.frame_index.reserve(new_cap.saturating_sub(old_cap));
        }

        let frame_offset = self.bytes_written;
        let mut header = [0u8; SPILL_HEADER_BYTES];
        header[0..4].copy_from_slice(&SPILL_FRAME_MAGIC.to_le_bytes());
        header[4..8].copy_from_slice(&partition.to_le_bytes());
        header[8..12].copy_from_slice(&record_words_u32.to_le_bytes());
        header[12..16].copy_from_slice(&record_count_u32.to_le_bytes());
        header[16..24].copy_from_slice(&payload_bytes.to_le_bytes());

        // Write header and payload on the explicit blocking lane; publish index
        // entry ONLY after every byte succeeds.
        CpuLanes::off_lane(|| -> DataFusionResult<()> {
            self.writer.write_all(&header).map_err(|e| {
                DataFusionError::Execution(format!("spill header write failed: {e}"))
            })?;
            let mut chunk_buf = [0u8; SPILL_IO_BUF_BYTES];
            let words_per_chunk = SPILL_IO_BUF_BYTES / size_of::<u64>();
            for chunk in words.chunks(words_per_chunk) {
                let nbytes = size_of_val(chunk);
                for (i, &w) in chunk.iter().enumerate() {
                    chunk_buf[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
                }
                self.writer.write_all(&chunk_buf[..nbytes]).map_err(|e| {
                    DataFusionError::Execution(format!("spill payload write failed: {e}"))
                })?;
            }
            Ok(())
        })?;

        let prev_head = self.part_heads[part_idx];
        self.frame_index.push((frame_offset, prev_head));
        self.part_heads[part_idx] = frame_idx;
        self.part_records[part_idx] = self.part_records[part_idx].saturating_add(record_count);
        self.bytes_written = self
            .bytes_written
            .saturating_add(SPILL_HEADER_BYTES as u64)
            .saturating_add(payload_bytes);
        #[cfg(test)]
        {
            self.frames_written += 1;
            self.records_spilled += record_count as u64;
        }
        Ok(())
    }

    /// Flushes and seals this spill run for immutable partition-by-partition
    /// streaming refill.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if cancelled or flushing the spill file fails.
    pub(crate) fn seal(
        mut self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<SealedSpillRun>> {
        check_spill_cancel(cancel)?;
        CpuLanes::off_lane(|| {
            self.writer
                .flush()
                .map_err(|e| DataFusionError::Execution(format!("spill flush failed: {e}")))
        })?;
        drop(self.writer);
        // Release the BufWriter reservation now that the writer is dropped.
        let shrink = SPILL_IO_BUF_BYTES.min(self.reservation.reserved());
        self.reservation.shrink_up_to(shrink);

        // Reverse each partition's linked list once in place so refill walks
        // frames directly in original write order with zero per-refill Vec
        // allocation.
        let max_frames = self.frame_index.len();
        for head in &mut self.part_heads {
            let mut prev = NO_FRAME;
            let mut cur = *head;
            let mut steps = 0_usize;
            while cur != NO_FRAME {
                check_spill_cancel(cancel)?;
                let entry = self.frame_index.get_mut(cur as usize).ok_or_else(|| {
                    DataFusionError::Execution("corrupt spill frame index link".to_owned())
                })?;
                steps += 1;
                if steps > max_frames {
                    return Err(DataFusionError::Execution(
                        "corrupt spill frame index cycle".to_owned(),
                    ));
                }
                let next = entry.1;
                entry.1 = prev;
                prev = cur;
                cur = next;
            }
            *head = prev;
        }

        Ok(Arc::new(SealedSpillRun {
            file: self.file,
            part_heads: self.part_heads,
            part_records: self.part_records,
            frame_index: self.frame_index,
            _reservation: self.reservation,
            pool: self.pool,
            record_words: self.record_words,
            #[cfg(test)]
            bytes_written: self.bytes_written,
            #[cfg(test)]
            frames_written: self.frames_written,
            #[cfg(test)]
            records_spilled: self.records_spilled,
            frames_read: AtomicU64::new(0),
            cancel: cancel.cloned(),
        }))
    }
}

/// Sealed, read-only disk-backed spill run implementing [`PartitionInput`].
///
/// Dropping the last `Arc<SealedSpillRun>` deletes the underlying [`SpillFile`]
/// and releases its scratch-ledger and index-memory charges.
pub(crate) struct SealedSpillRun {
    /// Query-governed spill file.
    file: Arc<dyn SpillFile>,
    /// Per-partition linked-list head into [`Self::frame_index`].
    part_heads: Vec<u32>,
    /// Per-partition record counts.
    part_records: Vec<usize>,
    /// Flat `(file_offset, next_frame_idx)` table.
    frame_index: Vec<(u64, u32)>,
    /// Memory reservation governing directory and frame index.
    _reservation: TrackedReservation,
    /// Query memory pool governing bounded refill buffers.
    pool: Arc<dyn MemoryPool>,
    /// Number of `u64` words per native record.
    record_words: usize,
    /// Total bytes written into this sealed run.
    #[cfg(test)]
    bytes_written: u64,
    /// Total frames written into this sealed run.
    #[cfg(test)]
    frames_written: u64,
    /// Total records spilled into this sealed run.
    #[cfg(test)]
    records_spilled: u64,
    /// Total frames read back during refill.
    frames_read: AtomicU64,
    /// Optional cooperative cancellation token checked during refill.
    cancel: Option<CancellationToken>,
}

impl SealedSpillRun {
    /// Returns the total bytes written into this sealed spill run.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns the total frames written into this sealed spill run.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// Returns the total records spilled into this sealed spill run.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn records_spilled(&self) -> u64 {
        self.records_spilled
    }

    /// Returns the cumulative number of frames read back during refill.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn frames_read(&self) -> u64 {
        self.frames_read.load(Ordering::Relaxed)
    }

    /// Returns the underlying spill file path for test inspection.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn path(&self) -> &std::path::Path {
        self.file
            .path()
            .expect("governed SpillFile must expose a filesystem path")
    }

    /// Checks that `header` frames records of this run's width for
    /// `partition` and returns its record count.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on a foreign magic, another
    /// partition or record width, or a payload length its counts contradict.
    fn check_frame_header(
        &self,
        header: &[u8; SPILL_HEADER_BYTES],
        partition: u32,
    ) -> DataFusionResult<usize> {
        let (words, _) = header.as_chunks::<4>();
        let [
            magic,
            frame_part,
            frame_rw,
            frame_recs,
            payload_low,
            payload_high,
        ] = [0, 1, 2, 3, 4, 5].map(|i| u32::from_le_bytes(words[i]));
        let (frame_rw, frame_recs) = (frame_rw as usize, frame_recs as usize);
        let payload_bytes = u64::from(payload_low) | (u64::from(payload_high) << 32);
        if magic != SPILL_FRAME_MAGIC {
            return Err(DataFusionError::Execution(format!(
                "invalid spill frame magic: {magic:#x}"
            )));
        }
        if frame_part != partition {
            return Err(DataFusionError::Execution(format!(
                "spill frame partition mismatch: expected {partition}, got {frame_part}"
            )));
        }
        if frame_rw != self.record_words {
            return Err(DataFusionError::Execution(format!(
                "spill frame record_words mismatch: expected {}, got {frame_rw}",
                self.record_words
            )));
        }
        let expected_bytes = frame_recs
            .checked_mul(frame_rw)
            .and_then(|w| w.checked_mul(size_of::<u64>()))
            .ok_or_else(|| {
                DataFusionError::Execution("spill frame byte length overflow".to_owned())
            })?;
        if payload_bytes != expected_bytes as u64 {
            return Err(DataFusionError::Execution(format!(
                "spill frame payload length mismatch: header={payload_bytes}, expected={expected_bytes}"
            )));
        }
        Ok(frame_recs)
    }

    /// Streams all frames of `partition` in original write order through
    /// `visitor`, admitting the bounded refill buffer against `self.pool`
    /// before reading and validating every frame header and payload length.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, pool exhaustion, I/O error,
    /// or malformed/truncated frame data.
    pub(crate) fn visit_partition_with_cancel(
        &self,
        partition: u32,
        cancel: Option<&CancellationToken>,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        let active_cancel = cancel.or(self.cancel.as_ref());
        check_spill_cancel(active_cancel)?;
        let part_idx = partition as usize;
        let Some(&head) = self.part_heads.get(part_idx) else {
            return Ok(());
        };
        if head == NO_FRAME {
            return Ok(());
        }

        // Admit bounded refill buffers (read buffer + u64 word chunk buffer).
        let chunk_records = (REFILL_CHUNK_WORDS / self.record_words).max(1);
        let chunk_words = chunk_records
            .checked_mul(self.record_words)
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted("spill refill buffer overflow".to_owned())
            })?;
        let chunk_bytes = chunk_words.checked_mul(size_of::<u64>()).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("spill refill byte overflow".to_owned())
        })?;
        let admit_bytes = SPILL_IO_BUF_BYTES
            .saturating_add(chunk_bytes)
            .saturating_add(chunk_bytes);
        let mut refill_res = TrackedReservation::new("bifrost-engine-spill-refill", &self.pool);
        refill_res.try_grow(admit_bytes)?;

        let file_path = self
            .file
            .path()
            .ok_or_else(|| {
                DataFusionError::Execution("spill file has no filesystem path".to_owned())
            })?
            .to_path_buf();
        let mut reader = CpuLanes::off_lane(|| {
            let f = std::fs::File::open(&file_path).map_err(|e| {
                DataFusionError::Execution(format!("spill open for refill failed: {e}"))
            })?;
            Ok::<_, DataFusionError>(BufReader::with_capacity(SPILL_IO_BUF_BYTES, f))
        })?;

        let mut byte_buf = vec![0u8; chunk_bytes];
        let mut word_buf = vec![0u64; chunk_words];

        let max_frames = self.frame_index.len();
        let mut cur = head;
        let mut visited = 0_usize;
        while cur != NO_FRAME {
            check_spill_cancel(active_cancel)?;
            let &(off, next) = self.frame_index.get(cur as usize).ok_or_else(|| {
                DataFusionError::Execution("corrupt spill frame index link".to_owned())
            })?;
            visited += 1;
            if visited > max_frames {
                return Err(DataFusionError::Execution(
                    "corrupt spill frame index cycle".to_owned(),
                ));
            }
            let mut header = [0u8; SPILL_HEADER_BYTES];
            CpuLanes::off_lane(|| -> DataFusionResult<()> {
                reader
                    .seek(SeekFrom::Start(off))
                    .map_err(|e| DataFusionError::Execution(format!("spill seek failed: {e}")))?;
                reader.read_exact(&mut header).map_err(|e| {
                    DataFusionError::Execution(format!("truncated spill frame header: {e}"))
                })
            })?;

            let frame_recs = self.check_frame_header(&header, partition)?;

            let mut remaining_recs = frame_recs;
            while remaining_recs > 0 {
                check_spill_cancel(active_cancel)?;
                let take_recs = remaining_recs.min(chunk_records);
                let take_words = take_recs * self.record_words;
                let take_bytes = take_words * size_of::<u64>();
                CpuLanes::off_lane(|| {
                    reader.read_exact(&mut byte_buf[..take_bytes]).map_err(|e| {
                        DataFusionError::Execution(format!("truncated spill frame payload: {e}"))
                    })
                })?;
                let (words, _) = byte_buf[..take_bytes].as_chunks::<8>();
                for (word, bytes) in word_buf.iter_mut().zip(words) {
                    *word = u64::from_le_bytes(*bytes);
                }
                if matches!(visitor(&word_buf[..take_words])?, ControlFlow::Break(())) {
                    self.frames_read.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                remaining_recs -= take_recs;
            }
            self.frames_read.fetch_add(1, Ordering::Relaxed);
            cur = next;
        }

        drop(refill_res);
        Ok(())
    }
}

impl PartitionInput for SealedSpillRun {
    fn estimated_records(&self, partition: u32) -> usize {
        self.part_records
            .get(partition as usize)
            .copied()
            .unwrap_or(0)
    }

    fn visit_partition(
        &self,
        partition: u32,
        visitor: &mut dyn FnMut(&[u64]) -> DataFusionResult<ControlFlow<()>>,
    ) -> DataFusionResult<()> {
        self.visit_partition_with_cancel(partition, None, visitor)
    }
}

#[cfg(test)]
#[path = "spill_tests.rs"]
mod tests;
