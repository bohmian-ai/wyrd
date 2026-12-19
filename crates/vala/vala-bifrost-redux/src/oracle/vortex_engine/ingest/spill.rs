//! Governed disk-backed spill storage and per-partition streaming refill for
//! constrained-memory ingest workers.
//!
//! When a [`super::worker::WorkerKeyState`] hits memory-pool pressure during
//! scatter or L2 flush, completed blocks are serialized through the query's
//! [`DiskManager`] (`Arc<dyn SpillFile>` + `SpillWriter`, which charges the
//! shared process scratch ledger, enforces the per-query spill cap, and runs
//! disk I/O off the CPU lane) using a fixed [`SPILL_IO_BUF_BYTES`] (`4 KiB`)
//! write buffer. In-memory backing allocations are immediately dropped or
//! reused in place so RAM is freed back to the allocator and memory pool.
//!
//! On ingest finish, [`SpillStore::finish_writing`] seals the spill file into
//! a read-only [`SealedSpillRun`] that streams individual partitions back one
//! record at a time through a fixed [`SPILL_IO_BUF_BYTES`] [`BufReader`],
//! checking [`CancellationToken`] at every frame boundary without
//! reconstructing the spill in memory.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::marker::PhantomData;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::disk_manager::DiskManager;
use datafusion::execution::memory_pool::MemoryReservation;
use datafusion::execution::{SpillFile, SpillWriter};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::resources::CpuLanes;

use crate::resources::memory::TrackedReservation;

use super::super::agg_state::{AccSlot, AggKind, TypedScatterCol};
use super::super::key_layout::GroupKey;
use super::super::partitions::{FlushedPart, PartitionScatter};

/// Bounded I/O buffer size (`4 KiB`) used for spill writes and per-partition
/// streaming read-back so spill I/O never retains unbounded heap buffers.
pub(super) const SPILL_IO_BUF_BYTES: usize = 4096;

/// Sentinel frame-index link indicating the end of a partition's offset chain.
const NO_FRAME: u32 = u32::MAX;

/// Initial capacity of [`SpillStore::frame_index`] on first frame write.
pub(super) const FRAME_INDEX_INIT_CAP: usize = 128;

/// Inline partition-stats capacity avoiding a heap allocation for the common
/// `<= 16`-partition plans.
const INLINE_PART_STATS_CAP: usize = 16;

/// Returns the base memory overhead (write buffer + heap per-partition stats
/// directory, when `num_partitions > 16`) required to open a [`SpillStore`].
#[inline]
#[must_use]
pub(super) const fn spill_store_base_bytes(num_partitions: usize) -> usize {
    let heap_dir = if num_partitions <= INLINE_PART_STATS_CAP {
        0
    } else {
        num_partitions.saturating_mul(size_of::<PartitionSpillStats>())
    };
    SPILL_IO_BUF_BYTES.saturating_add(heap_dir)
}

/// Frame tag for a pre-aggregated L2 [`FlushedPart`] (interleaved key + accs).
const TAG_FLUSHED: u8 = 1;
/// Frame tag for a key-only RLE scatter block (`!run_lens.is_empty()`).
const TAG_SCATTER_RLE: u8 = 2;
/// Frame tag for a key-only non-RLE burst scatter block (`run_lens.is_empty()`).
const TAG_SCATTER_KEYS: u8 = 3;
/// Frame tag for a payload-bearing scatter block (`!cols.is_empty()`).
const TAG_SCATTER_COLS: u8 = 4;

/// Zero-allocation byte-counting [`Write`] sink used to measure exact frame
/// payload sizes before writing the `[tag, partition, payload_len]` header.
#[derive(Default)]
struct ByteCounter(usize);

impl Write for ByteCounter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Returns the fixed serialized wire width in bytes of one key `K`.
fn key_wire_bytes<K: GroupKey>() -> std::io::Result<usize> {
    let mut counter = ByteCounter::default();
    K::ZERO.write_spill_bytes(&mut counter)?;
    Ok(counter.0)
}

/// One streamed record yielded from a [`SealedSpillRun`] for a single partition.
pub(crate) enum SpillPartitionItem<'a, K: GroupKey> {
    /// One pre-aggregated `(key, accs)` record from a flushed L2 chunk.
    Flushed(K, &'a [AccSlot]),
    /// One key-only record with multiplicity `count` (RLE run or burst key).
    KeyCount(K, u64),
    /// One payload-bearing scatter block (`!block.cols.is_empty()`).
    ScatterBlock(PartitionScatter<K>),
}

/// Per-partition spilled frame, record, byte counters, and intrusive
/// frame-index chain heads stored in one flat slice.
#[derive(Clone, Copy)]
struct PartitionSpillStats {
    /// Number of spilled frames written for this partition.
    frames: u32,
    /// First entry index in `frame_index` for this partition (`NO_FRAME` if empty).
    first_frame: u32,
    /// Last entry index in `frame_index` for this partition (`NO_FRAME` if empty).
    last_frame: u32,
    /// Total spilled logical key records for this partition.
    records: u64,
    /// Total spilled logical payload bytes for this partition.
    #[cfg(any(test, feature = "test-support"))]
    bytes: u64,
}

impl Default for PartitionSpillStats {
    fn default() -> Self {
        Self {
            frames: 0,
            first_frame: NO_FRAME,
            last_frame: NO_FRAME,
            records: 0,
            #[cfg(any(test, feature = "test-support"))]
            bytes: 0,
        }
    }
}

/// Inline-or-heap storage for per-partition [`PartitionSpillStats`].
///
/// Plans with `<= 16` partitions store stats inline with zero heap allocation;
/// wider plans allocate a boxed slice on [`Self::heap`].
struct PartitionStatsBuf {
    /// Zero-allocation inline storage used when `len <= INLINE_PART_STATS_CAP`.
    inline: [PartitionSpillStats; INLINE_PART_STATS_CAP],
    /// Heap-allocated storage used when `len > INLINE_PART_STATS_CAP` (empty
    /// otherwise, performing zero allocation).
    heap: Box<[PartitionSpillStats]>,
    /// Active partition count.
    len: usize,
}

impl PartitionStatsBuf {
    /// Creates a zeroed stats buffer for `num_partitions`.
    fn new(num_partitions: usize) -> Self {
        let heap = if num_partitions <= INLINE_PART_STATS_CAP {
            Box::default()
        } else {
            vec![PartitionSpillStats::default(); num_partitions].into_boxed_slice()
        };
        Self {
            inline: [PartitionSpillStats::default(); INLINE_PART_STATS_CAP],
            heap,
            len: num_partitions,
        }
    }

    /// Returns the number of partitions tracked.
    #[inline]
    const fn len(&self) -> usize {
        self.len
    }

    /// Returns a shared reference to partition `idx`'s stats, if in bounds.
    #[inline]
    fn get(&self, idx: usize) -> Option<&PartitionSpillStats> {
        if self.len <= INLINE_PART_STATS_CAP {
            (idx < self.len).then(|| &self.inline[idx])
        } else {
            self.heap.get(idx)
        }
    }

    /// Returns a mutable reference to partition `idx`'s stats, if in bounds.
    #[inline]
    fn get_mut(&mut self, idx: usize) -> Option<&mut PartitionSpillStats> {
        if self.len <= INLINE_PART_STATS_CAP {
            (idx < self.len).then(|| &mut self.inline[idx])
        } else {
            self.heap.get_mut(idx)
        }
    }
}

/// Disk-backed spill writer owning one query-governed [`SpillFile`].
///
/// Zero spilled blocks are retained in RAM; every write serializes directly
/// through a bounded [`SPILL_IO_BUF_BYTES`] [`BufWriter`] into the
/// [`DiskManager`]-governed [`SpillWriter`].
pub(crate) struct SpillStore<K: GroupKey> {
    /// Query-governed spill file (deleted and uncharged on last `Arc` drop).
    file: Arc<dyn SpillFile>,
    /// Bounded buffered writer over the governed [`SpillWriter`].
    writer: BufWriter<Box<dyn SpillWriter>>,
    /// Per-partition frame/record/byte counters and offset-chain heads.
    partition_stats: PartitionStatsBuf,
    /// Single flat table of `(file_offset, next_frame_in_partition)` links for
    /// `O(frames_in_p)` direct seek refill with O(log F) total allocations.
    frame_index: Vec<(u64, u32)>,
    /// Bytes currently charged in the caller's [`MemoryReservation`] for
    /// [`Self::partition_stats`] and [`Self::frame_index`], split out into
    /// [`SealedSpillRun`] on seal.
    index_reserved_bytes: usize,
    /// Total payload bytes written across all partitions.
    bytes_written: u64,
    /// Total logical key records written across all partitions.
    #[cfg(any(test, feature = "test-support"))]
    records_spilled: u64,
    /// Total frames written across all partitions.
    frames_written: u64,
    /// Marker tying the binary frame layout to key type `K`.
    _key: PhantomData<K>,
}

/// Sealed, read-only spill run handed off from ingest to merge for
/// partition-by-partition streaming refill with a bounded 4 KiB read buffer.
///
/// Dropping the last `Arc<SealedSpillRun<K>>` drops [`Self::file`], deleting
/// the spill file and releasing its scratch-ledger charge automatically, and
/// drops [`Self::_index_res`], releasing the offset-index memory reservation.
pub struct SealedSpillRun<K: GroupKey> {
    /// Query-governed spill file.
    file: Arc<dyn SpillFile>,
    /// Owning worker index used to tag arena-backed keys and accumulators.
    worker_idx: u16,
    /// Per-partition frame/record/byte counters and offset-chain heads.
    partition_stats: PartitionStatsBuf,
    /// Single flat table of `(file_offset, next_frame_in_partition)` links for
    /// `O(frames_in_p)` direct seek refill.
    frame_index: Vec<(u64, u32)>,
    /// Memory reservation governing [`Self::partition_stats`] and
    /// [`Self::frame_index`].
    _index_res: Option<MemoryReservation>,
    /// Total logical bytes written across all partitions.
    #[cfg(any(test, feature = "test-support"))]
    bytes_written: u64,
    /// Total logical key records written across all partitions.
    #[cfg(any(test, feature = "test-support"))]
    records_spilled: u64,
    /// Marker tying the binary frame layout to key type `K`.
    _key: PhantomData<K>,
}

impl<K: GroupKey> SpillStore<K> {
    /// Opens a fresh spill file through `disk_manager` with a bounded
    /// [`SPILL_IO_BUF_BYTES`] write buffer, admitting any heap per-partition
    /// directory against `res` before allocating.
    ///
    /// # Errors
    ///
    /// Returns a typed DataFusion error when memory admission fails, spill is
    /// disabled, the scratch directory fails to create a file, or opening the
    /// writer fails.
    pub(crate) fn new(
        disk_manager: &Arc<DiskManager>,
        num_partitions: usize,
        mut res: Option<&mut MemoryReservation>,
    ) -> DataFusionResult<Self> {
        let dir_bytes = if num_partitions <= INLINE_PART_STATS_CAP {
            0
        } else {
            num_partitions.saturating_mul(size_of::<PartitionSpillStats>())
        };
        let mut index_reserved_bytes = 0usize;
        if let Some(r) = res.as_mut()
            && dir_bytes > 0
        {
            r.try_grow(dir_bytes)?;
            index_reserved_bytes = dir_bytes;
        }
        let file = match CpuLanes::off_lane(|| disk_manager.create_tmp_file("vortex_ingest_spill"))
        {
            Ok(f) => f,
            Err(err) => {
                if let Some(r) = res
                    && index_reserved_bytes > 0
                {
                    r.shrink(index_reserved_bytes.min(r.size()));
                }
                return Err(err);
            }
        };
        let writer = match CpuLanes::off_lane(|| file.open_writer()) {
            Ok(w) => w,
            Err(err) => {
                if let Some(r) = res
                    && index_reserved_bytes > 0
                {
                    r.shrink(index_reserved_bytes.min(r.size()));
                }
                return Err(err);
            }
        };
        Ok(Self {
            file,
            writer: BufWriter::with_capacity(SPILL_IO_BUF_BYTES, writer),
            partition_stats: PartitionStatsBuf::new(num_partitions),
            frame_index: Vec::new(),
            index_reserved_bytes,
            bytes_written: 0,
            #[cfg(any(test, feature = "test-support"))]
            records_spilled: 0,
            frames_written: 0,
            _key: PhantomData,
        })
    }

    /// Returns the byte delta required if the next frame triggers a
    /// [`Self::frame_index`] growth.
    #[inline]
    #[must_use]
    pub(super) fn next_offset_growth_bytes(&self, _partition: usize) -> usize {
        if self.frame_index.len() < self.frame_index.capacity() {
            return 0;
        }
        let old_cap = self.frame_index.capacity();
        let new_cap = if old_cap == 0 {
            FRAME_INDEX_INIT_CAP
        } else {
            old_cap.saturating_mul(2)
        }
        .min(NO_FRAME as usize);
        new_cap
            .saturating_sub(old_cap)
            .saturating_mul(size_of::<(u64, u32)>())
    }

    /// Pre-admits capacity for one additional frame entry in
    /// [`Self::frame_index`] before writing a frame to disk.
    ///
    /// # Errors
    ///
    /// Returns an execution error if `partition` is out of range or if the
    /// frame index has reached its `u32` sentinel limit (`NO_FRAME`), or a
    /// `ResourcesExhausted` error if growing the offset index exceeds the
    /// query memory pool.
    fn admit_offset_slot(
        &mut self,
        partition: usize,
        res: Option<&mut MemoryReservation>,
    ) -> DataFusionResult<()> {
        if partition >= self.partition_stats.len() {
            return Err(DataFusionError::Execution(
                "spill partition index out of bounds".to_owned(),
            ));
        }
        let _ = validate_next_frame_index(self.frame_index.len())?;
        if self.frame_index.len() == self.frame_index.capacity() {
            let old_cap = self.frame_index.capacity();
            let new_cap = if old_cap == 0 {
                FRAME_INDEX_INIT_CAP
            } else {
                old_cap.saturating_mul(2)
            }
            .min(NO_FRAME as usize);
            let delta = new_cap
                .saturating_sub(old_cap)
                .saturating_mul(size_of::<(u64, u32)>());
            if let Some(r) = res
                && delta > 0
            {
                r.try_grow(delta)?;
                self.index_reserved_bytes = self.index_reserved_bytes.saturating_add(delta);
            }
            self.frame_index
                .reserve_exact(new_cap.saturating_sub(self.frame_index.len()));
        }
        Ok(())
    }

    /// Returns total logical bytes written to the spill file.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub(super) const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns total key records written to the spill file.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub(super) const fn records_spilled(&self) -> u64 {
        self.records_spilled
    }

    /// Writes a pre-aggregated [`FlushedPart`] for `partition` to disk with
    /// interleaved `(key, accs)` records so streaming read-back needs zero
    /// per-frame key buffers.
    ///
    /// # Errors
    ///
    /// Returns any I/O, cancellation, or scratch-cap error encountered.
    pub(super) fn write_flushed(
        &mut self,
        partition: usize,
        chunk: &FlushedPart<K>,
        num_aggs: usize,
        cancel: Option<&CancellationToken>,
        res: Option<&mut MemoryReservation>,
    ) -> DataFusionResult<()> {
        if chunk.keys.is_empty() {
            return Ok(());
        }
        check_cancel(cancel)?;
        self.admit_offset_slot(partition, res)?;
        let key_w = key_wire_bytes::<K>().map_err(spill_io_err)?;
        let len = chunk.keys.len();
        let rec_bytes = key_w.saturating_add(num_aggs.saturating_mul(16));
        let payload_len = 8usize.saturating_add(len.saturating_mul(rec_bytes));
        let p16 = u16::try_from(partition)
            .map_err(|_| DataFusionError::Execution("spill partition exceeded u16".to_owned()))?;
        let payload32 = u32::try_from(payload_len)
            .map_err(|_| DataFusionError::Execution("spill frame exceeded u32".to_owned()))?;
        let aggs32 = u32::try_from(num_aggs)
            .map_err(|_| DataFusionError::Execution("spill num_aggs exceeded u32".to_owned()))?;
        let len32 = u32::try_from(len)
            .map_err(|_| DataFusionError::Execution("spill flushed len exceeded u32".to_owned()))?;

        let frame_offset = self.bytes_written;
        self.writer
            .write_all(&[TAG_FLUSHED])
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&p16.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&payload32.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&aggs32.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&len32.to_le_bytes())
            .map_err(spill_io_err)?;
        for (i, &k) in chunk.keys.iter().enumerate() {
            k.write_spill_bytes(&mut self.writer)
                .map_err(spill_io_err)?;
            let base = i.saturating_mul(num_aggs);
            for ai in 0..num_aggs {
                let acc = chunk.accs[base + ai];
                self.writer
                    .write_all(&acc.lo.to_le_bytes())
                    .map_err(spill_io_err)?;
                self.writer
                    .write_all(&acc.hi.to_le_bytes())
                    .map_err(spill_io_err)?;
            }
        }
        let frame_bytes = 7u64.saturating_add(payload_len as u64);
        self.record_frame(partition, frame_offset, len as u64, frame_bytes)?;
        Ok(())
    }

    /// Writes a key-only RLE scatter block (`keys.len() == run_lens.len()`)
    /// for `partition` to disk.
    ///
    /// # Errors
    ///
    /// Returns any I/O, cancellation, or scratch-cap error encountered.
    pub(super) fn write_scatter_rle(
        &mut self,
        partition: usize,
        keys: &[K],
        run_lens: &[u16],
        cancel: Option<&CancellationToken>,
        res: Option<&mut MemoryReservation>,
    ) -> DataFusionResult<()> {
        if keys.is_empty() {
            return Ok(());
        }
        check_cancel(cancel)?;
        if keys.len() != run_lens.len() {
            return Err(DataFusionError::Execution(
                "RLE keys and run_lens length mismatch".to_owned(),
            ));
        }
        self.admit_offset_slot(partition, res)?;
        let key_w = key_wire_bytes::<K>().map_err(spill_io_err)?;
        let len = keys.len();
        let payload_len = 4usize.saturating_add(len.saturating_mul(key_w.saturating_add(2)));
        let p16 = u16::try_from(partition)
            .map_err(|_| DataFusionError::Execution("spill partition exceeded u16".to_owned()))?;
        let payload32 = u32::try_from(payload_len)
            .map_err(|_| DataFusionError::Execution("spill frame exceeded u32".to_owned()))?;
        let len32 = u32::try_from(len)
            .map_err(|_| DataFusionError::Execution("spill rle len exceeded u32".to_owned()))?;

        let frame_offset = self.bytes_written;
        self.writer
            .write_all(&[TAG_SCATTER_RLE])
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&p16.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&payload32.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&len32.to_le_bytes())
            .map_err(spill_io_err)?;
        for (&k, &rl) in keys.iter().zip(run_lens) {
            k.write_spill_bytes(&mut self.writer)
                .map_err(spill_io_err)?;
            self.writer
                .write_all(&rl.to_le_bytes())
                .map_err(spill_io_err)?;
        }
        let frame_bytes = 7u64.saturating_add(payload_len as u64);
        self.record_frame(partition, frame_offset, len as u64, frame_bytes)?;
        Ok(())
    }

    /// Writes a key-only non-RLE burst scatter block (`run_lens.is_empty()`)
    /// for `partition` to disk.
    ///
    /// # Errors
    ///
    /// Returns any I/O, cancellation, or scratch-cap error encountered.
    pub(super) fn write_scatter_keys(
        &mut self,
        partition: usize,
        keys: &[K],
        cancel: Option<&CancellationToken>,
        res: Option<&mut MemoryReservation>,
    ) -> DataFusionResult<()> {
        if keys.is_empty() {
            return Ok(());
        }
        check_cancel(cancel)?;
        self.admit_offset_slot(partition, res)?;
        let key_w = key_wire_bytes::<K>().map_err(spill_io_err)?;
        let len = keys.len();
        let payload_len = 4usize.saturating_add(len.saturating_mul(key_w));
        let p16 = u16::try_from(partition)
            .map_err(|_| DataFusionError::Execution("spill partition exceeded u16".to_owned()))?;
        let payload32 = u32::try_from(payload_len)
            .map_err(|_| DataFusionError::Execution("spill frame exceeded u32".to_owned()))?;
        let len32 = u32::try_from(len)
            .map_err(|_| DataFusionError::Execution("spill keys len exceeded u32".to_owned()))?;

        let frame_offset = self.bytes_written;
        self.writer
            .write_all(&[TAG_SCATTER_KEYS])
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&p16.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&payload32.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&len32.to_le_bytes())
            .map_err(spill_io_err)?;
        for &k in keys {
            k.write_spill_bytes(&mut self.writer)
                .map_err(spill_io_err)?;
        }
        let frame_bytes = 7u64.saturating_add(payload_len as u64);
        self.record_frame(partition, frame_offset, len as u64, frame_bytes)?;
        Ok(())
    }

    /// Writes any completed [`PartitionScatter`] (RLE, non-RLE burst, or
    /// payload-bearing) for `partition` to disk.
    ///
    /// # Errors
    ///
    /// Returns any I/O, cancellation, or scratch-cap error encountered.
    pub(crate) fn write_scatter(
        &mut self,
        partition: usize,
        block: &PartitionScatter<K>,
        cancel: Option<&CancellationToken>,
        res: Option<&mut MemoryReservation>,
    ) -> DataFusionResult<()> {
        if block.keys.is_empty() {
            return Ok(());
        }
        if block.cols.is_empty() {
            if !block.run_lens.is_empty() {
                return self.write_scatter_rle(
                    partition,
                    &block.keys,
                    &block.run_lens,
                    cancel,
                    res,
                );
            }
            return self.write_scatter_keys(partition, &block.keys, cancel, res);
        }
        check_cancel(cancel)?;
        self.admit_offset_slot(partition, res)?;
        let key_w = key_wire_bytes::<K>().map_err(spill_io_err)?;
        let mut col_counter = ByteCounter::default();
        for col in &block.cols {
            col.write_spill(&mut col_counter).map_err(spill_io_err)?;
        }
        let len = block.keys.len();
        let payload_len = 8usize
            .saturating_add(len.saturating_mul(key_w))
            .saturating_add(col_counter.0);
        let p16 = u16::try_from(partition)
            .map_err(|_| DataFusionError::Execution("spill partition exceeded u16".to_owned()))?;
        let payload32 = u32::try_from(payload_len)
            .map_err(|_| DataFusionError::Execution("spill frame exceeded u32".to_owned()))?;
        let len32 = u32::try_from(len)
            .map_err(|_| DataFusionError::Execution("spill scatter len exceeded u32".to_owned()))?;
        let ncols32 = u32::try_from(block.cols.len())
            .map_err(|_| DataFusionError::Execution("spill cols len exceeded u32".to_owned()))?;

        let frame_offset = self.bytes_written;
        self.writer
            .write_all(&[TAG_SCATTER_COLS])
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&p16.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&payload32.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&len32.to_le_bytes())
            .map_err(spill_io_err)?;
        self.writer
            .write_all(&ncols32.to_le_bytes())
            .map_err(spill_io_err)?;
        for &k in &block.keys {
            k.write_spill_bytes(&mut self.writer)
                .map_err(spill_io_err)?;
        }
        for col in &block.cols {
            col.write_spill(&mut self.writer).map_err(spill_io_err)?;
        }
        let frame_bytes = 7u64.saturating_add(payload_len as u64);
        self.record_frame(partition, frame_offset, len as u64, frame_bytes)?;
        Ok(())
    }

    /// Updates per-partition offset index, frame/record/byte counters, and
    /// total file write position.
    ///
    /// # Errors
    ///
    /// Returns an execution error if `partition` is out of bounds or if the
    /// frame index has reached [`NO_FRAME`].
    #[inline]
    fn record_frame(
        &mut self,
        partition: usize,
        frame_offset: u64,
        records: u64,
        frame_bytes: u64,
    ) -> DataFusionResult<()> {
        let idx = validate_next_frame_index(self.frame_index.len())?;
        let slot = self.partition_stats.get_mut(partition).ok_or_else(|| {
            DataFusionError::Execution("spill partition index out of bounds".to_owned())
        })?;
        self.frame_index.push((frame_offset, NO_FRAME));
        if slot.last_frame == NO_FRAME {
            slot.first_frame = idx;
        } else if let Some(prev) = self.frame_index.get_mut(slot.last_frame as usize) {
            prev.1 = idx;
        }
        slot.last_frame = idx;
        slot.frames = slot.frames.saturating_add(1);
        slot.records = slot.records.saturating_add(records);
        #[cfg(any(test, feature = "test-support"))]
        {
            slot.bytes = slot.bytes.saturating_add(frame_bytes);
        }
        self.bytes_written = self.bytes_written.saturating_add(frame_bytes);
        #[cfg(any(test, feature = "test-support"))]
        {
            self.records_spilled = self.records_spilled.saturating_add(records);
        }
        self.frames_written = self.frames_written.saturating_add(1);
        Ok(())
    }

    /// Flushes and seals the spill writer, returning a read-only
    /// [`SealedSpillRun`] ready for per-partition streaming refill.
    ///
    /// # Errors
    ///
    /// Returns any flush, finish, or cancellation error encountered.
    pub(crate) fn finish_writing(
        mut self,
        worker_idx: u16,
        cancel: Option<&CancellationToken>,
        res: Option<&mut MemoryReservation>,
    ) -> DataFusionResult<SealedSpillRun<K>> {
        check_cancel(cancel)?;
        self.writer.flush().map_err(spill_io_err)?;
        let mut inner = self
            .writer
            .into_inner()
            .map_err(|e| spill_io_err(e.into_error()))?;
        inner.finish()?;
        drop(inner);
        let index_res = res.and_then(|r| {
            let take = self.index_reserved_bytes.min(r.size());
            (take > 0).then(|| r.split(take))
        });
        Ok(SealedSpillRun {
            file: self.file,
            worker_idx,
            partition_stats: self.partition_stats,
            frame_index: self.frame_index,
            _index_res: index_res,
            #[cfg(any(test, feature = "test-support"))]
            bytes_written: self.bytes_written,
            #[cfg(any(test, feature = "test-support"))]
            records_spilled: self.records_spilled,
            _key: PhantomData,
        })
    }
}

impl<K: GroupKey> SealedSpillRun<K> {
    /// Returns `true` when this spill run contains at least one frame for `partition`.
    #[inline]
    #[must_use]
    pub fn has_partition(&self, partition: usize) -> bool {
        self.partition_stats
            .get(partition)
            .is_some_and(|s| s.frames > 0)
    }

    /// Returns total spilled records stored for `partition`.
    #[inline]
    #[must_use]
    pub fn partition_records(&self, partition: usize) -> u64 {
        self.partition_stats.get(partition).map_or(0, |s| s.records)
    }

    /// Returns total spilled bytes stored for `partition`.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn partition_bytes(&self, partition: usize) -> u64 {
        self.partition_stats.get(partition).map_or(0, |s| s.bytes)
    }

    /// Returns total logical bytes written across all partitions.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns total spilled records written across all partitions.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn records_spilled(&self) -> u64 {
        self.records_spilled
    }

    /// Returns the local filesystem path of the sealed spill file for tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn file_path(&self) -> Option<&std::path::Path> {
        self.file.path()
    }

    /// Returns the recorded frame byte offsets for `partition` for tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn partition_frame_offsets(&self, partition: usize) -> Vec<u64> {
        let mut out = Vec::new();
        let mut idx = self
            .partition_stats
            .get(partition)
            .map_or(NO_FRAME, |s| s.first_frame);
        while idx != NO_FRAME {
            let Some(&(offset, next)) = self.frame_index.get(idx as usize) else {
                break;
            };
            out.push(offset);
            idx = next;
        }
        out
    }

    /// Streams every spilled frame belonging to `partition` from disk in
    /// `O(frames_in_p)` time by seeking directly to each recorded partition
    /// frame offset through a fixed [`SPILL_IO_BUF_BYTES`] (`4 KiB`) read
    /// buffer.
    ///
    /// Every frame length and nullable bitmap length is validated against the
    /// declared frame payload before allocating. When `refill_res` is provided,
    /// the `4 KiB` reader buffer and every `TAG_SCATTER_COLS` key and typed
    /// column buffer are pre-admitted before allocation and released
    /// immediately after folding each frame.
    ///
    /// Arena-backed keys and accumulators are tagged with [`Self::worker_idx`]
    /// on the fly. Checks `cancel` at every frame boundary. Returning `Ok(false)`
    /// from `on_item` stops streaming early.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-admission refusal, file open, seek,
    /// read, or framing errors.
    pub(crate) fn stream_partition(
        &self,
        partition: usize,
        aggs: &[AggKind],
        cancel: Option<&CancellationToken>,
        refill_res: Option<&TrackedReservation>,
        mut on_item: impl FnMut(SpillPartitionItem<'_, K>) -> DataFusionResult<bool>,
    ) -> DataFusionResult<()> {
        let mut idx = self
            .partition_stats
            .get(partition)
            .map_or(NO_FRAME, |s| s.first_frame);
        if idx == NO_FRAME {
            return Ok(());
        }
        check_cancel(cancel)?;
        let key_w = key_wire_bytes::<K>().map_err(spill_io_err)?;
        let _io_res = if let Some(base) = refill_res {
            let mut child = base.new_empty();
            child.try_grow(SPILL_IO_BUF_BYTES)?;
            Some(child)
        } else {
            None
        };
        let path = self.file.path().ok_or_else(|| {
            DataFusionError::Execution("spill file has no local path for streaming read".to_owned())
        })?;
        let file = CpuLanes::off_lane(|| File::open(path)).map_err(spill_io_err)?;
        let mut reader = BufReader::with_capacity(SPILL_IO_BUF_BYTES, file);
        let mut acc_buf: Vec<AccSlot> = Vec::with_capacity(aggs.len());
        let mut cur_pos = 0u64;

        while idx != NO_FRAME {
            let &(offset, next) = self.frame_index.get(idx as usize).ok_or_else(|| {
                DataFusionError::Execution("spill frame index out of bounds".to_owned())
            })?;
            idx = next;
            check_cancel(cancel)?;
            let (tag, payload_usize) =
                seek_and_read_frame_header(&mut reader, &mut cur_pos, offset, partition)?;

            let keep_going = match tag {
                TAG_FLUSHED => self.stream_flushed_frame(
                    &mut reader,
                    payload_usize,
                    key_w,
                    aggs,
                    &mut acc_buf,
                    &mut on_item,
                )?,
                TAG_SCATTER_RLE => {
                    self.stream_scatter_rle_frame(&mut reader, payload_usize, key_w, &mut on_item)?
                }
                TAG_SCATTER_KEYS => {
                    self.stream_scatter_keys_frame(&mut reader, payload_usize, key_w, &mut on_item)?
                }
                TAG_SCATTER_COLS => self.stream_scatter_cols_frame(
                    &mut reader,
                    payload_usize,
                    key_w,
                    refill_res,
                    &mut on_item,
                )?,
                _ => {
                    return Err(DataFusionError::Execution(
                        "invalid spill frame tag".to_owned(),
                    ));
                }
            };
            if !keep_going {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Decodes one `TAG_FLUSHED` frame from `reader`, tagging arena-backed keys
    /// and accumulators with [`Self::worker_idx`], and streams each entry to
    /// `on_item`. Returns `Ok(false)` when `on_item` requests early stop.
    ///
    /// # Errors
    ///
    /// Propagates framing validation, spill I/O, or callback errors.
    fn stream_flushed_frame(
        &self,
        reader: &mut BufReader<File>,
        payload_usize: usize,
        key_w: usize,
        aggs: &[AggKind],
        acc_buf: &mut Vec<AccSlot>,
        on_item: &mut impl FnMut(SpillPartitionItem<'_, K>) -> DataFusionResult<bool>,
    ) -> DataFusionResult<bool> {
        if payload_usize < 8 {
            return Err(DataFusionError::Execution(
                "spill flushed frame payload truncated".to_owned(),
            ));
        }
        let num_aggs = CpuLanes::off_lane(|| read_u32(reader)).map_err(spill_io_err)? as usize;
        let len = CpuLanes::off_lane(|| read_u32(reader)).map_err(spill_io_err)? as usize;
        let rec_bytes = num_aggs
            .checked_mul(16)
            .and_then(|a| a.checked_add(key_w))
            .ok_or_else(|| {
                DataFusionError::Execution("spill flushed record width overflow".to_owned())
            })?;
        let expected = len
            .checked_mul(rec_bytes)
            .and_then(|b| b.checked_add(8))
            .ok_or_else(|| {
                DataFusionError::Execution("spill flushed payload overflow".to_owned())
            })?;
        if expected != payload_usize {
            return Err(DataFusionError::Execution(
                "spill flushed frame length mismatch".to_owned(),
            ));
        }
        acc_buf.resize(num_aggs, AccSlot { lo: 0, hi: 0 });
        for _ in 0..len {
            let k = CpuLanes::off_lane(|| K::read_spill_bytes(reader))
                .map_err(spill_io_err)?
                .tag_arena_id(self.worker_idx);
            for (ai, slot) in acc_buf.iter_mut().enumerate() {
                let lo = CpuLanes::off_lane(|| read_u64(reader)).map_err(spill_io_err)?;
                let hi = CpuLanes::off_lane(|| read_u64(reader)).map_err(spill_io_err)?;
                *slot = AccSlot { lo, hi };
                if let Some(kind) = aggs.get(ai) {
                    slot.tag_arena_id(kind, self.worker_idx);
                }
            }
            if !on_item(SpillPartitionItem::Flushed(k, acc_buf))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Decodes one `TAG_SCATTER_RLE` frame from `reader` and streams each
    /// `(key, run_len)` entry to `on_item`. Returns `Ok(false)` on early stop.
    ///
    /// # Errors
    ///
    /// Propagates framing validation, spill I/O, or callback errors.
    fn stream_scatter_rle_frame(
        &self,
        reader: &mut BufReader<File>,
        payload_usize: usize,
        key_w: usize,
        on_item: &mut impl FnMut(SpillPartitionItem<'_, K>) -> DataFusionResult<bool>,
    ) -> DataFusionResult<bool> {
        if payload_usize < 4 {
            return Err(DataFusionError::Execution(
                "spill RLE frame payload truncated".to_owned(),
            ));
        }
        let len = CpuLanes::off_lane(|| read_u32(reader)).map_err(spill_io_err)? as usize;
        let expected = len
            .checked_mul(key_w.saturating_add(2))
            .and_then(|b| b.checked_add(4))
            .ok_or_else(|| DataFusionError::Execution("spill RLE payload overflow".to_owned()))?;
        if expected != payload_usize {
            return Err(DataFusionError::Execution(
                "spill RLE frame length mismatch".to_owned(),
            ));
        }
        for _ in 0..len {
            let k = CpuLanes::off_lane(|| K::read_spill_bytes(reader))
                .map_err(spill_io_err)?
                .tag_arena_id(self.worker_idx);
            let rl = CpuLanes::off_lane(|| read_u16(reader)).map_err(spill_io_err)?;
            if !on_item(SpillPartitionItem::KeyCount(k, u64::from(rl)))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Decodes one `TAG_SCATTER_KEYS` frame from `reader` and streams each
    /// unit-count key to `on_item`. Returns `Ok(false)` on early stop.
    ///
    /// # Errors
    ///
    /// Propagates framing validation, spill I/O, or callback errors.
    fn stream_scatter_keys_frame(
        &self,
        reader: &mut BufReader<File>,
        payload_usize: usize,
        key_w: usize,
        on_item: &mut impl FnMut(SpillPartitionItem<'_, K>) -> DataFusionResult<bool>,
    ) -> DataFusionResult<bool> {
        if payload_usize < 4 {
            return Err(DataFusionError::Execution(
                "spill key frame payload truncated".to_owned(),
            ));
        }
        let len = CpuLanes::off_lane(|| read_u32(reader)).map_err(spill_io_err)? as usize;
        let expected = len
            .checked_mul(key_w)
            .and_then(|b| b.checked_add(4))
            .ok_or_else(|| DataFusionError::Execution("spill key payload overflow".to_owned()))?;
        if expected != payload_usize {
            return Err(DataFusionError::Execution(
                "spill key frame length mismatch".to_owned(),
            ));
        }
        for _ in 0..len {
            let k = CpuLanes::off_lane(|| K::read_spill_bytes(reader))
                .map_err(spill_io_err)?
                .tag_arena_id(self.worker_idx);
            if !on_item(SpillPartitionItem::KeyCount(k, 1))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Decodes one `TAG_SCATTER_COLS` frame under `refill_res`, delivers the
    /// tagged [`PartitionScatter`] block to `on_item`, and releases the frame
    /// reservation immediately afterwards.
    ///
    /// # Errors
    ///
    /// Propagates framing validation, memory-admission refusal, spill I/O, or
    /// callback errors.
    fn stream_scatter_cols_frame(
        &self,
        reader: &mut BufReader<File>,
        payload_usize: usize,
        key_w: usize,
        refill_res: Option<&TrackedReservation>,
        on_item: &mut impl FnMut(SpillPartitionItem<'_, K>) -> DataFusionResult<bool>,
    ) -> DataFusionResult<bool> {
        let (len, ncols, mut remaining, initial_heap) =
            read_scatter_cols_header::<K>(reader, payload_usize, key_w)?;
        let mut frame_res = refill_res.map(TrackedReservation::new_empty);
        if let Some(res) = frame_res.as_mut() {
            res.try_grow(initial_heap)?;
        }
        let mut keys = Vec::with_capacity(len);
        for _ in 0..len {
            keys.push(CpuLanes::off_lane(|| K::read_spill_bytes(reader)).map_err(spill_io_err)?);
        }
        let mut cols = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            let col = CpuLanes::off_lane(|| {
                TypedScatterCol::read_spill(reader, &mut remaining, &mut |bytes| {
                    if let Some(res) = frame_res.as_mut() {
                        res.try_grow(bytes)?;
                    }
                    Ok(())
                })
            })?;
            if col.len() != len {
                return Err(DataFusionError::Execution(
                    "spill scatter_cols column length does not match key count".to_owned(),
                ));
            }
            cols.push(col);
        }
        if remaining != 0 {
            return Err(DataFusionError::Execution(
                "spill scatter_cols frame has unconsumed trailing bytes".to_owned(),
            ));
        }
        let mut block = PartitionScatter {
            keys,
            run_lens: Vec::new(),
            cols,
            depot: None,
        };
        block.tag_arena_id(self.worker_idx);
        let keep_going = on_item(SpillPartitionItem::ScatterBlock(block))?;
        drop(frame_res);
        Ok(keep_going)
    }
}

/// Seeks `reader` from `*cur_pos` to `offset`, reads and validates the 7-byte
/// frame header against `expected_partition`, advances `*cur_pos` past the
/// frame payload, and returns `(tag, payload_usize)`.
///
/// # Errors
///
/// Propagates offset overflow, seek/read I/O errors, or partition mismatch.
fn seek_and_read_frame_header(
    reader: &mut BufReader<File>,
    cur_pos: &mut u64,
    offset: u64,
    expected_partition: usize,
) -> DataFusionResult<(u8, usize)> {
    let target_i64 = i64::try_from(offset)
        .map_err(|_| DataFusionError::Execution("spill offset exceeded i64".to_owned()))?;
    let cur_i64 = i64::try_from(*cur_pos)
        .map_err(|_| DataFusionError::Execution("spill cursor exceeded i64".to_owned()))?;
    let delta = target_i64
        .checked_sub(cur_i64)
        .ok_or_else(|| DataFusionError::Execution("spill seek delta overflowed".to_owned()))?;
    if delta != 0 {
        CpuLanes::off_lane(|| reader.seek_relative(delta)).map_err(spill_io_err)?;
    }
    let mut header = [0u8; 7];
    CpuLanes::off_lane(|| reader.read_exact(&mut header)).map_err(spill_io_err)?;
    let tag = header[0];
    let frame_part = u16::from_le_bytes([header[1], header[2]]) as usize;
    let payload_len = u32::from_le_bytes([header[3], header[4], header[5], header[6]]);
    if frame_part != expected_partition {
        return Err(DataFusionError::Execution(
            "spill frame partition mismatch at indexed offset".to_owned(),
        ));
    }
    *cur_pos = offset
        .saturating_add(7)
        .saturating_add(u64::from(payload_len));
    Ok((tag, payload_len as usize))
}

/// Reads and validates the `(len, ncols)` header of a `TAG_SCATTER_COLS` frame,
/// returning `(len, ncols, remaining_col_bytes, initial_heap_bytes)`.
///
/// # Errors
///
/// Propagates framing truncation, count/width overflow, or spill I/O errors.
fn read_scatter_cols_header<K>(
    reader: &mut BufReader<File>,
    payload_usize: usize,
    key_w: usize,
) -> DataFusionResult<(usize, usize, usize, usize)> {
    if payload_usize < 8 {
        return Err(DataFusionError::Execution(
            "spill scatter_cols frame payload truncated".to_owned(),
        ));
    }
    let len = CpuLanes::off_lane(|| read_u32(reader)).map_err(spill_io_err)? as usize;
    let ncols = CpuLanes::off_lane(|| read_u32(reader)).map_err(spill_io_err)? as usize;
    if ncols == 0 {
        return Err(DataFusionError::Execution(
            "spill scatter_cols frame has zero columns".to_owned(),
        ));
    }
    let mut remaining = payload_usize - 8;
    let key_wire = len.checked_mul(key_w).ok_or_else(|| {
        DataFusionError::Execution("spill scatter_cols key width overflow".to_owned())
    })?;
    if key_wire > remaining {
        return Err(DataFusionError::Execution(
            "spill scatter_cols key count exceeds frame payload".to_owned(),
        ));
    }
    remaining -= key_wire;
    if ncols.checked_mul(5).is_none_or(|min_c| min_c > remaining) {
        return Err(DataFusionError::Execution(
            "spill scatter_cols column count exceeds frame payload".to_owned(),
        ));
    }
    let keys_heap = len.checked_mul(size_of::<K>()).ok_or_else(|| {
        DataFusionError::Execution("spill scatter_cols keys heap overflow".to_owned())
    })?;
    let cols_heap = ncols
        .checked_mul(size_of::<TypedScatterCol>())
        .ok_or_else(|| {
            DataFusionError::Execution("spill scatter_cols cols heap overflow".to_owned())
        })?;
    Ok((len, ncols, remaining, keys_heap.saturating_add(cols_heap)))
}

/// Validates that `frame_count` can be assigned as a non-sentinel `u32`
/// frame index strictly below [`NO_FRAME`].
///
/// # Errors
///
/// Returns a typed execution error when `frame_count >= NO_FRAME as usize`.
#[inline]
pub(super) fn validate_next_frame_index(frame_count: usize) -> DataFusionResult<u32> {
    if frame_count >= NO_FRAME as usize {
        return Err(DataFusionError::Execution(
            "spill frame index exhausted u32 capacity".to_owned(),
        ));
    }
    u32::try_from(frame_count).map_err(|_| {
        DataFusionError::Execution("spill frame index exhausted u32 capacity".to_owned())
    })
}

/// Checks `cancel` and returns a typed execution cancellation error if set.
#[inline]
fn check_cancel(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Converts a spill I/O error into a typed [`DataFusionError::Execution`].
#[inline]
fn spill_io_err(error: std::io::Error) -> DataFusionError {
    DataFusionError::Execution(format!("vortex ingest spill I/O failed: {error}"))
}

/// Reads a little-endian `u16` from `inp`.
#[inline]
fn read_u16(inp: &mut impl Read) -> std::io::Result<u16> {
    let mut b = [0u8; 2];
    inp.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}

/// Reads a little-endian `u32` from `inp`.
#[inline]
fn read_u32(inp: &mut impl Read) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    inp.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

/// Reads a little-endian `u64` from `inp`.
#[inline]
fn read_u64(inp: &mut impl Read) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    inp.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
