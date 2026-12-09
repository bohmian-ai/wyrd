//! Strictly disjoint sort verification, interval-depth residency planning,
//! on-demand `8,192`-row block decode, and parallel run-based k-way merge for
//! sorted [`BulkIngest`](super::BulkIngest) loads.
//!
//! When a table declares non-trivial `sort_keys` (anything other than empty or
//! solely `wyrd_ingested_at`), every output Vortex file must be strictly sorted
//! in exact Iceberg `SortOrder` order AND strictly disjoint from every sibling
//! file (`file[i].max_key < file[i + 1].min_key`) before being stamped with
//! `sort_order_id`.
//!
//! Two execution paths are unified behind [`PartitionSortBuffer`]:
//! 1. **Already-sorted fast path (`O(N)` verify-only):**
//!    Incoming batches are verified in `O(N)` via `arrow::row::RowConverter`.
//!    Small loads (`<= max_buffer_bytes`) stay 100% in memory with zero disk
//!    spill. Large monotonic runs spill directly into `8,192`-row blocks
//!    without sorting, and shards touched by a single run stream directly into
//!    concurrent Vortex file sealers without a merge heap.
//! 2. **General unsorted / overlap repair path:**
//!    Out-of-order runs are sorted once and spilled as `8,192`-row Arrow IPC
//!    blocks paired with a key-only block index ([`BlockKeyRange`]). On finish,
//!    a sweep-line computes the exact maximum interval overlap depth
//!    ([`ResidencyPlan`]), enforces bounded-fan-in intermediate merges whenever
//!    overlap depth exceeds the memory budget, partitions the global key space
//!    into strictly disjoint key ranges (`[lo_i, hi_i)` with `hi_i == lo_{i+1}`),
//!    and executes parallel on-demand `8,192`-row block-decode k-way merges
//!    directly into core-scaled concurrent Vortex file sealers.

use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufReader, BufWriter, Write as _};
#[cfg(test)]
use std::io::{Read as _, Seek as _, SeekFrom};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

use crate::catalog::{LayoutSortKey, NullOrder, SortDirection};
use arrow::array::{
    Array as _, ArrayData, AsArray as _, Date32Array, Date64Array, DurationMicrosecondArray,
    DurationMillisecondArray, DurationNanosecondArray, DurationSecondArray, Float32Array,
    Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, PrimitiveArray, RecordBatch,
    RecordBatchOptions, Time32MillisecondArray, Time32SecondArray, Time64MicrosecondArray,
    Time64NanosecondArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::compute::{
    SortColumn, SortOptions, concat_batches, interleave_record_batch, lexsort_to_indices,
    take_record_batch,
};
use arrow::datatypes::{ArrowPrimitiveType, DataType, SchemaRef, TimeUnit};
use arrow::ipc::CompressionType;
use arrow::ipc::reader::FileReader as IpcFileReader;
use arrow::ipc::writer::{FileWriter as IpcFileWriter, IpcWriteOptions};
use arrow::row::{OwnedRow, RowConverter, SortField};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool, MemoryReservation};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use object_store::ObjectStore;
use vortex::array::VortexSessionExecute as _;
use vortex::arrow::ExecuteArrowExt as _;
use vortex::file::OpenOptionsSessionExt as _;
use vortex::layout::scan::scan_builder::ScanBuilder;
use vortex::layout::scan::split_by::SplitBy;

use super::BulkIngestError;
use super::ipc::{
    ReservedBatch, batch_buffer_bytes, batch_slice_buffer_bytes,
    govern_batch_with_size_from_workspace, reserve_pool_bytes,
};
#[cfg(test)]
use super::ipc::{
    parse_compressed_ipc_buffer_len, uncompressed_buffer_bytes, validate_ipc_buffer_range,
};

/// Default memory ceiling for buffered batches before spilling a sorted
/// `8,192`-row block-indexed Arrow IPC run (`256 MiB`).
pub(crate) const DEFAULT_SORT_BUFFER_BYTES: usize = 256 << 20;

/// Default memory budget governing concurrent resident `8,192`-row blocks during
/// interval-depth residency planning and k-way merge (`512 MiB`).
pub(crate) const DEFAULT_MERGE_RESIDENCY_BYTES: usize = 512 << 20;

/// Target I/O buffer size (`2 MiB`) for buffered spill [`BufWriter`] and
/// [`BlockRunCursor`] [`BufReader`] streams on production-sized memory pools.
const SPILL_IO_BUF_BYTES: usize = 2 << 20;

/// Derives the per-stream spill I/O buffer capacity (`BufWriter` / `BufReader`)
/// from `memory_pool.memory_limit()`, targeting `2 MiB` on production pools
/// while scaling down proportionally on tiny unit-test pools so pre-reservation
/// never crowds out small test budgets.
#[must_use]
fn spill_io_buf_capacity(memory_pool: &Arc<dyn MemoryPool>) -> usize {
    match memory_pool.memory_limit() {
        MemoryLimit::Finite(limit) if limit >= (64 << 20) => SPILL_IO_BUF_BYTES,
        MemoryLimit::Finite(_) => 8 * 1024,
        MemoryLimit::Infinite | MemoryLimit::Unknown => SPILL_IO_BUF_BYTES,
    }
}

/// Returns the `effective_cpu`-scaled maximum number of concurrent background
/// spill workers owned by one [`PartitionSortBuffer`] (`(effective_cpu / 4).max(2)`).
#[must_use]
fn max_inflight_spill_workers(effective_cpu: usize) -> usize {
    (effective_cpu.max(1) / 4).max(2)
}

/// Computes `(max_buffer_bytes, merge_residency_bytes)` scaled proportionally
/// from `memory_pool.memory_limit()`.
///
/// For finite pools, scales `max_buffer_bytes` to
/// `(limit / 16).max(DEFAULT_SORT_BUFFER_BYTES.min(limit))` and
/// `merge_residency_bytes` to
/// `(limit / 4).max(DEFAULT_MERGE_RESIDENCY_BYTES.min(limit))` with no
/// arbitrary upper ceiling so large pods scale proportionally while tight test
/// pools never receive budgets exceeding `limit`. For infinite or unknown
/// pools, returns `(DEFAULT_SORT_BUFFER_BYTES, DEFAULT_MERGE_RESIDENCY_BYTES)`.
#[must_use]
pub(crate) fn scaled_sort_budgets(memory_pool: &Arc<dyn MemoryPool>) -> (usize, usize) {
    match memory_pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            let max_buffer_bytes = (limit / 16).max(DEFAULT_SORT_BUFFER_BYTES.min(limit));
            let merge_residency_bytes = (limit / 4).max(DEFAULT_MERGE_RESIDENCY_BYTES.min(limit));
            (max_buffer_bytes, merge_residency_bytes)
        }
        MemoryLimit::Infinite | MemoryLimit::Unknown => {
            (DEFAULT_SORT_BUFFER_BYTES, DEFAULT_MERGE_RESIDENCY_BYTES)
        }
    }
}

/// Granule-aligned block size (`8,192` rows) for on-demand block decode in
/// spilled sorted runs.
pub(crate) const SPILL_BLOCK_ROWS: usize = 8_192;

/// Target batch row count emitted into Vortex writers (`65,536` rows = 8
/// aligned `8,192`-row granules = 1 Vortex segment).
const MERGE_EMIT_ROWS: usize = 65_536;

/// Minimum finite memory-pool limit (`256 MiB`) above which monotonic
/// (`!had_inv`) spill runs write [`MERGE_EMIT_ROWS`] (`65,536`-row) blocks
/// instead of [`SPILL_BLOCK_ROWS`] (`8,192`-row) blocks, cutting LZ4 frame and
/// per-block governance overhead by 8x while preserving `8,192`-row blocks on
/// tight test pools and unsorted runs.
const MONOTONIC_LARGE_BLOCK_POOL_THRESHOLD: usize = 256 << 20;

/// Returns the block row count for monotonic (`!had_inv`) spill runs derived
/// from `memory_pool.memory_limit()`.
#[must_use]
fn monotonic_spill_block_rows(memory_pool: &Arc<dyn MemoryPool>) -> usize {
    match memory_pool.memory_limit() {
        MemoryLimit::Finite(limit) if limit >= MONOTONIC_LARGE_BLOCK_POOL_THRESHOLD => {
            MERGE_EMIT_ROWS
        }
        MemoryLimit::Finite(_) => SPILL_BLOCK_ROWS,
        MemoryLimit::Infinite | MemoryLimit::Unknown => MERGE_EMIT_ROWS,
    }
}

/// Minimum rows per concurrent disjoint Vortex file sealer (`4M` rows yields
/// 8 shards on 16/32 and 16 shards on 32/64 for 100M-row loads without
/// small-file explosion on small loads).
const MIN_ROWS_PER_SHARD: u64 = 4_000_000;

/// Conservative retained memory budget (`512 KiB`) for the reusable
/// `LZ4_FRAME` `FrameEncoder` (`BlockSize::Max256KB` hash table + input/output
/// block buffers) owned by `arrow_ipc::writer::IpcWriteContext` across the
/// complete lifetime of an open spill [`IpcFileWriter`].
const SPILL_WRITER_LZ4_ENCODER_BYTES: usize = 512 * 1024;

/// Conservative reader-initialization memory budget (`64 KiB`) reserved before
/// opening one provisional Vortex object during interval-local overlap repair.
const VORTEX_READER_INIT_BYTES: usize = 64 * 1024;

/// Test-only counter of temporary Arrow IPC spill files created by
/// [`write_block_indexed_run`].
#[cfg(test)]
static SPILL_FILES_CREATED: AtomicUsize = AtomicUsize::new(0);

/// Returns the cumulative number of temporary Arrow IPC spill files created
/// in this test process.
#[cfg(test)]
#[must_use]
pub(crate) fn spill_files_created_for_test() -> usize {
    SPILL_FILES_CREATED.load(AtomicOrdering::Acquire)
}

/// Resets the test-only temporary Arrow IPC spill-file counter to zero.
#[cfg(test)]
pub(crate) fn reset_spill_files_created_for_test() {
    SPILL_FILES_CREATED.store(0, AtomicOrdering::Release);
}

/// A heap-allocated Arrow [`OwnedRow`] sort key paired with its live
/// [`MemoryReservation`].
///
/// Serves every retained sort-key owner in [`SortKeySpec`],
/// [`PartitionSortBuffer`], [`BlockKeyRange`], [`SpilledBlockRun`], merge
/// frontier state, and direct rollover state so copied key bytes remain charged
/// in the shared [`MemoryPool`] from before allocation until the key drops.
///
/// Intentionally does not implement `Clone`: duplicating a key allocates a
/// separate `Box<[u8]>` and must reserve its bytes explicitly via
/// [`Self::try_clone`].
pub(crate) struct ReservedKey {
    /// Owned Arrow row-format sort key bytes.
    key: OwnedRow,
    /// Live pool reservation covering `key.as_ref().len()` bytes until drop.
    _reservation: MemoryReservation,
}

impl ReservedKey {
    /// Admits `row.as_ref().len()` bytes in `memory_pool` under `consumer_name`
    /// before copying `row` into an owned heap allocation.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the key reservation.
    pub(crate) fn from_row(
        row: arrow::row::Row<'_>,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
    ) -> Result<Self, BulkIngestError> {
        let bytes = row.as_ref().len();
        let reservation = reserve_pool_bytes(memory_pool, consumer_name, bytes)?;
        Ok(Self {
            key: row.owned(),
            _reservation: reservation,
        })
    }

    /// Admits `self.key.as_ref().len()` bytes in `memory_pool` under
    /// `consumer_name` before cloning the underlying [`OwnedRow`] into a
    /// separate heap allocation.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the cloned key reservation.
    pub(crate) fn try_clone(
        &self,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
    ) -> Result<Self, BulkIngestError> {
        let bytes = self.key.as_ref().len();
        let reservation = reserve_pool_bytes(memory_pool, consumer_name, bytes)?;
        Ok(Self {
            key: self.key.clone(),
            _reservation: reservation,
        })
    }

    /// Returns a borrowed Arrow [`arrow::row::Row`] view of this key.
    #[must_use]
    pub(crate) fn row(&self) -> arrow::row::Row<'_> {
        self.key.row()
    }

    /// Returns a shared reference to the underlying [`OwnedRow`].
    #[must_use]
    pub(crate) fn as_owned_row(&self) -> &OwnedRow {
        &self.key
    }
}

impl AsRef<[u8]> for ReservedKey {
    fn as_ref(&self) -> &[u8] {
        self.key.as_ref()
    }
}

impl PartialEq for ReservedKey {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for ReservedKey {}

impl PartialOrd for ReservedKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ReservedKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

/// Result of scanning a non-empty `RecordBatch` in sort-key order.
pub(crate) enum BatchOrder {
    /// Entire batch is monotonically non-decreasing (`rows[0] <= ... <= rows[n - 1]`).
    Monotonic {
        /// First (minimum) sort key in the batch.
        first_key: ReservedKey,
        /// Last (maximum) sort key in the batch.
        last_key: ReservedKey,
    },
    /// Batch consists of two monotonic halves separated by a single wraparound
    /// inversion at `split_at` (`0 < split_at < n`): `rows[0..split_at]` and
    /// `rows[split_at..n]` are each non-decreasing with
    /// `rows[split_at - 1] > rows[split_at]`.
    SingleWraparound {
        /// First inversion row index where the second monotonic run starts.
        split_at: usize,
        /// First (minimum) sort key of `rows[0..split_at]`.
        head_first_key: ReservedKey,
        /// Last (maximum) sort key of `rows[0..split_at]`.
        head_last_key: ReservedKey,
        /// First (minimum) sort key of `rows[split_at..n]`.
        tail_first_key: ReservedKey,
        /// Last (maximum) sort key of `rows[split_at..n]`.
        tail_last_key: ReservedKey,
    },
    /// Batch has more than one inversion and requires full in-memory sorting.
    Unsorted,
}

/// Borrowed primitive sort-key column view supporting zero-allocation
/// adjacent-row comparison with exact `arrow::row::RowConverter` semantics.
enum PrimitiveSortColumn<'a> {
    /// Borrowed `Int8` column.
    Int8(&'a Int8Array),
    /// Borrowed `Int16` column.
    Int16(&'a Int16Array),
    /// Borrowed `Int32` column.
    Int32(&'a Int32Array),
    /// Borrowed `Int64` column.
    Int64(&'a Int64Array),
    /// Borrowed `UInt8` column.
    UInt8(&'a UInt8Array),
    /// Borrowed `UInt16` column.
    UInt16(&'a UInt16Array),
    /// Borrowed `UInt32` column.
    UInt32(&'a UInt32Array),
    /// Borrowed `UInt64` column.
    UInt64(&'a UInt64Array),
    /// Borrowed `Date32` column.
    Date32(&'a Date32Array),
    /// Borrowed `Date64` column.
    Date64(&'a Date64Array),
    /// Borrowed `Timestamp(Second, _)` column.
    TimestampSecond(&'a TimestampSecondArray),
    /// Borrowed `Timestamp(Millisecond, _)` column.
    TimestampMillisecond(&'a TimestampMillisecondArray),
    /// Borrowed `Timestamp(Microsecond, _)` column.
    TimestampMicrosecond(&'a TimestampMicrosecondArray),
    /// Borrowed `Timestamp(Nanosecond, _)` column.
    TimestampNanosecond(&'a TimestampNanosecondArray),
    /// Borrowed `Time32(Second)` column.
    Time32Second(&'a Time32SecondArray),
    /// Borrowed `Time32(Millisecond)` column.
    Time32Millisecond(&'a Time32MillisecondArray),
    /// Borrowed `Time64(Microsecond)` column.
    Time64Microsecond(&'a Time64MicrosecondArray),
    /// Borrowed `Time64(Nanosecond)` column.
    Time64Nanosecond(&'a Time64NanosecondArray),
    /// Borrowed `Duration(Second)` column.
    DurationSecond(&'a DurationSecondArray),
    /// Borrowed `Duration(Millisecond)` column.
    DurationMillisecond(&'a DurationMillisecondArray),
    /// Borrowed `Duration(Microsecond)` column.
    DurationMicrosecond(&'a DurationMicrosecondArray),
    /// Borrowed `Duration(Nanosecond)` column.
    DurationNanosecond(&'a DurationNanosecondArray),
    /// Borrowed `Float32` column (compared via IEEE 754 `total_cmp`).
    Float32(&'a Float32Array),
    /// Borrowed `Float64` column (compared via IEEE 754 `total_cmp`).
    Float64(&'a Float64Array),
}

/// Compares rows `a` and `b` of an ordered primitive array under `opts`
/// (`nulls_first` and `descending`) with a null-free fast path.
#[inline]
fn cmp_ord_primitive<T>(arr: &PrimitiveArray<T>, a: usize, b: usize, opts: SortOptions) -> Ordering
where
    T: ArrowPrimitiveType,
    T::Native: Ord,
{
    if arr.null_count() > 0 {
        match (arr.is_null(a), arr.is_null(b)) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if opts.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            (false, true) => {
                return if opts.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            (false, false) => {}
        }
    }
    let values = arr.values();
    let ord = values[a].cmp(&values[b]);
    if opts.descending { ord.reverse() } else { ord }
}

/// Compares rows `a` and `b` of a `Float32Array` under `opts` using
/// `f32::total_cmp` (matching `arrow::row::RowConverter` ordering for signed
/// zero and NaN).
#[inline]
fn cmp_f32_primitive(arr: &Float32Array, a: usize, b: usize, opts: SortOptions) -> Ordering {
    if arr.null_count() > 0 {
        match (arr.is_null(a), arr.is_null(b)) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if opts.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            (false, true) => {
                return if opts.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            (false, false) => {}
        }
    }
    let values = arr.values();
    let ord = values[a].total_cmp(&values[b]);
    if opts.descending { ord.reverse() } else { ord }
}

/// Compares rows `a` and `b` of a `Float64Array` under `opts` using
/// `f64::total_cmp` (matching `arrow::row::RowConverter` ordering for signed
/// zero and NaN).
#[inline]
fn cmp_f64_primitive(arr: &Float64Array, a: usize, b: usize, opts: SortOptions) -> Ordering {
    if arr.null_count() > 0 {
        match (arr.is_null(a), arr.is_null(b)) {
            (true, true) => return Ordering::Equal,
            (true, false) => {
                return if opts.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            (false, true) => {
                return if opts.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            (false, false) => {}
        }
    }
    let values = arr.values();
    let ord = values[a].total_cmp(&values[b]);
    if opts.descending { ord.reverse() } else { ord }
}

impl PrimitiveSortColumn<'_> {
    /// Compares rows `a` and `b` in this column under `opts`.
    #[inline]
    fn cmp_rows(&self, a: usize, b: usize, opts: SortOptions) -> Ordering {
        match self {
            Self::Int8(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Int16(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Int32(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Int64(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::UInt8(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::UInt16(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::UInt32(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::UInt64(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Date32(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Date64(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::TimestampSecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::TimestampMillisecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::TimestampMicrosecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::TimestampNanosecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Time32Second(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Time32Millisecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Time64Microsecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Time64Nanosecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::DurationSecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::DurationMillisecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::DurationMicrosecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::DurationNanosecond(arr) => cmp_ord_primitive(arr, a, b, opts),
            Self::Float32(arr) => cmp_f32_primitive(arr, a, b, opts),
            Self::Float64(arr) => cmp_f64_primitive(arr, a, b, opts),
        }
    }
}

/// Lexicographically compares row `a` against row `b` across `cols`.
#[inline]
fn compare_primitive_rows(
    cols: &[(PrimitiveSortColumn<'_>, SortOptions)],
    a: usize,
    b: usize,
) -> Ordering {
    for &(ref col, opts) in cols {
        let ord = col.cmp_rows(a, b, opts);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Attempts to borrow a single Arrow column as a [`PrimitiveSortColumn`],
/// returning `None` for strings, binary, decimals, or complex types.
fn try_borrow_primitive_column(col: &dyn arrow::array::Array) -> Option<PrimitiveSortColumn<'_>> {
    match col.data_type() {
        DataType::Int8 => col.as_any().downcast_ref().map(PrimitiveSortColumn::Int8),
        DataType::Int16 => col.as_any().downcast_ref().map(PrimitiveSortColumn::Int16),
        DataType::Int32 => col.as_any().downcast_ref().map(PrimitiveSortColumn::Int32),
        DataType::Int64 => col.as_any().downcast_ref().map(PrimitiveSortColumn::Int64),
        DataType::UInt8 => col.as_any().downcast_ref().map(PrimitiveSortColumn::UInt8),
        DataType::UInt16 => col.as_any().downcast_ref().map(PrimitiveSortColumn::UInt16),
        DataType::UInt32 => col.as_any().downcast_ref().map(PrimitiveSortColumn::UInt32),
        DataType::UInt64 => col.as_any().downcast_ref().map(PrimitiveSortColumn::UInt64),
        DataType::Date32 => col.as_any().downcast_ref().map(PrimitiveSortColumn::Date32),
        DataType::Date64 => col.as_any().downcast_ref().map(PrimitiveSortColumn::Date64),
        DataType::Timestamp(TimeUnit::Second, _) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::TimestampSecond),
        DataType::Timestamp(TimeUnit::Millisecond, _) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::TimestampMillisecond),
        DataType::Timestamp(TimeUnit::Microsecond, _) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::TimestampMicrosecond),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::TimestampNanosecond),
        DataType::Time32(TimeUnit::Second) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::Time32Second),
        DataType::Time32(TimeUnit::Millisecond) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::Time32Millisecond),
        DataType::Time64(TimeUnit::Microsecond) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::Time64Microsecond),
        DataType::Time64(TimeUnit::Nanosecond) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::Time64Nanosecond),
        DataType::Duration(TimeUnit::Second) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::DurationSecond),
        DataType::Duration(TimeUnit::Millisecond) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::DurationMillisecond),
        DataType::Duration(TimeUnit::Microsecond) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::DurationMicrosecond),
        DataType::Duration(TimeUnit::Nanosecond) => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::DurationNanosecond),
        DataType::Float32 => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::Float32),
        DataType::Float64 => col
            .as_any()
            .downcast_ref()
            .map(PrimitiveSortColumn::Float64),
        _ => None,
    }
}

/// Compiled sort specification for one table's `sort_keys`.
pub(crate) struct SortKeySpec {
    /// Column indices in the conformed/stamped Arrow schema.
    col_indices: Vec<usize>,
    /// Per-column Arrow `SortOptions`.
    sort_options: Vec<SortOptions>,
    /// Sort fields retained so parallel merge workers can build thread-local
    /// `RowConverter` instances without lock contention.
    sort_fields: Vec<SortField>,
    /// Pre-built `RowConverter` for `O(N)` key comparison and k-way merge.
    converter: RowConverter,
}

impl SortKeySpec {
    /// Builds a [`SortKeySpec`] from `schema` and `sort_keys`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::UnsupportedPolicy`] if any sort key column is
    /// missing from `schema` or has a type unsupported by `RowConverter`.
    pub(crate) fn try_new(
        table_fqn: &str,
        schema: &SchemaRef,
        sort_keys: &[LayoutSortKey],
    ) -> Result<Self, BulkIngestError> {
        let mut col_indices = Vec::with_capacity(sort_keys.len());
        let mut sort_options = Vec::with_capacity(sort_keys.len());
        let mut sort_fields = Vec::with_capacity(sort_keys.len());

        for key in sort_keys {
            let idx =
                schema
                    .index_of(&key.column)
                    .map_err(|_| BulkIngestError::UnsupportedPolicy {
                        table: table_fqn.to_owned(),
                        detail: format!(
                            "sort key column '{}' not found in table schema",
                            key.column
                        ),
                    })?;
            let field = schema.field(idx);
            let opts = SortOptions {
                descending: matches!(key.direction, SortDirection::Desc),
                nulls_first: matches!(key.null_order, NullOrder::First),
            };
            col_indices.push(idx);
            sort_options.push(opts);
            sort_fields.push(SortField::new_with_options(field.data_type().clone(), opts));
        }

        let converter = RowConverter::new(sort_fields.clone()).map_err(|error| {
            BulkIngestError::UnsupportedPolicy {
                table: table_fqn.to_owned(),
                detail: format!("sort key types unsupported by RowConverter: {error}"),
            }
        })?;

        Ok(Self {
            col_indices,
            sort_options,
            sort_fields,
            converter,
        })
    }

    /// Creates a thread-local clone of this [`SortKeySpec`] for parallel
    /// key-range merge workers.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::Internal`] if `RowConverter` construction
    /// fails.
    pub(crate) fn clone_for_worker(&self) -> Result<Self, BulkIngestError> {
        let converter = RowConverter::new(self.sort_fields.clone()).map_err(|error| {
            BulkIngestError::Internal {
                detail: format!("clone RowConverter failed: {error}"),
            }
        })?;
        Ok(Self {
            col_indices: self.col_indices.clone(),
            sort_options: self.sort_options.clone(),
            sort_fields: self.sort_fields.clone(),
            converter,
        })
    }

    /// Derives a conservative upper bound in bytes for `RowConverter::convert_columns`
    /// on `batch` directly from the declared sort-field types and input column
    /// lengths/buffer sizes, without allocating converted keys first.
    #[must_use]
    pub(crate) fn estimate_converted_keys_bytes(&self, batch: &RecordBatch) -> usize {
        let n = batch.num_rows();
        if n == 0 {
            return 0;
        }
        // `arrow::row::Rows` stores `n + 1` offsets plus contiguous encoded bytes.
        let mut total = (n.saturating_add(1)).saturating_mul(std::mem::size_of::<usize>());
        for &col_idx in &self.col_indices {
            let col = batch.column(col_idx);
            let col_bound = match col.data_type() {
                DataType::Boolean | DataType::Int8 | DataType::UInt8 => n.saturating_mul(2),
                DataType::Int16 | DataType::UInt16 | DataType::Float16 => n.saturating_mul(3),
                DataType::Int32
                | DataType::UInt32
                | DataType::Float32
                | DataType::Date32
                | DataType::Time32(_) => n.saturating_mul(5),
                DataType::Int64
                | DataType::UInt64
                | DataType::Float64
                | DataType::Date64
                | DataType::Time64(_)
                | DataType::Timestamp(_, _)
                | DataType::Duration(_) => n.saturating_mul(9),
                DataType::Decimal128(_, _) | DataType::Interval(_) => n.saturating_mul(17),
                DataType::Decimal256(_, _) => n.saturating_mul(33),
                DataType::FixedSizeBinary(w) => {
                    let width = usize::try_from(*w).unwrap_or(0);
                    n.saturating_mul(width.saturating_add(1))
                }
                DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView => {
                    // Arrow row encoding writes 32-byte blocks with a 1-byte
                    // continuation marker per block plus up to 33 bytes of
                    // null/empty/padding overhead per row.
                    let payload_bytes: usize = col
                        .to_data()
                        .buffers()
                        .iter()
                        .map(arrow::buffer::Buffer::len)
                        .fold(0_usize, usize::saturating_add);
                    payload_bytes
                        .saturating_add(payload_bytes / 32)
                        .saturating_add(n.saturating_mul(34))
                }
                _ => col
                    .get_array_memory_size()
                    .saturating_mul(2)
                    .saturating_add(n.saturating_mul(34)),
            };
            total = total.saturating_add(col_bound);
        }
        total
    }

    /// Converts the sort-key columns of `batch` into comparable `Rows`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::Internal`] if row conversion fails.
    fn convert_keys(&self, batch: &RecordBatch) -> Result<arrow::row::Rows, BulkIngestError> {
        let arrays: Vec<_> = self
            .col_indices
            .iter()
            .map(|&idx| batch.column(idx).clone())
            .collect();
        self.converter
            .convert_columns(&arrays)
            .map_err(|error| BulkIngestError::Internal {
                detail: format!("sort key conversion failed: {error}"),
            })
    }

    /// Reserves a conservative converted-key bound from `memory_pool` before
    /// converting `batch`'s sort keys, returning both the converted `Rows` and
    /// their live [`MemoryReservation`] shrunk to actual size.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the key reservation, or [`BulkIngestError::Internal`] if key conversion
    /// fails.
    fn convert_keys_reserved(
        &self,
        batch: &RecordBatch,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
    ) -> Result<(arrow::row::Rows, MemoryReservation), BulkIngestError> {
        let key_bound = self.estimate_converted_keys_bytes(batch);
        let reservation = reserve_pool_bytes(memory_pool, consumer_name, key_bound)?;
        let rows = self.convert_keys(batch)?;
        let actual = rows.size();
        let held = reservation.size();
        if actual > held {
            reservation.try_grow(actual - held).map_err(|error| {
                BulkIngestError::CapacityExceeded {
                    detail: format!("{consumer_name} memory limit reached: {error}"),
                }
            })?;
        } else if held > actual {
            reservation.shrink(held - actual);
        }
        Ok((rows, reservation))
    }

    /// Borrows all sort-key columns in `batch` as [`PrimitiveSortColumn`] views
    /// paired with their [`SortOptions`], or returns `None` if any sort key has
    /// a non-primitive type (e.g., string, binary, decimal, or nested).
    fn try_borrow_primitive_columns<'a>(
        &self,
        batch: &'a RecordBatch,
    ) -> Option<Vec<(PrimitiveSortColumn<'a>, SortOptions)>> {
        let mut cols = Vec::with_capacity(self.col_indices.len());
        for (&col_idx, &opts) in self.col_indices.iter().zip(self.sort_options.iter()) {
            let view = try_borrow_primitive_column(batch.column(col_idx).as_ref())?;
            cols.push((view, opts));
        }
        Some(cols)
    }

    /// Converts and reserves the single sort key at `row_idx` in `batch`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the single-row key workspace or copied key reservation, or
    /// [`BulkIngestError::Internal`] if key conversion fails.
    fn key_at_row_reserved(
        &self,
        batch: &RecordBatch,
        row_idx: usize,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
    ) -> Result<ReservedKey, BulkIngestError> {
        let (rows, res) =
            self.convert_keys_reserved(&batch.slice(row_idx, 1), memory_pool, consumer_name)?;
        let key = ReservedKey::from_row(rows.row(0), memory_pool, consumer_name)?;
        drop(rows);
        drop(res);
        Ok(key)
    }

    /// Scans `batch` in sort-key order and classifies it as [`BatchOrder::Monotonic`],
    /// [`BatchOrder::SingleWraparound`] (two monotonic halves split at the first
    /// inversion index), or [`BatchOrder::Unsorted`], returning `None` when
    /// `batch` is empty.
    ///
    /// Uses a zero-allocation direct primitive-column scan when all sort keys
    /// are primitive types, converting only boundary rows (`0`, `split_at - 1`,
    /// `split_at`, `n - 1`) via `RowConverter`. Falls back to full-batch
    /// `RowConverter` encoding for strings, binary, decimals, or complex types.
    ///
    /// All returned boundary keys retain their [`MemoryReservation`] in
    /// `memory_pool` after any temporary workspace drops.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the converted-key workspace or copied boundary reservations, or
    /// [`BulkIngestError::Internal`] if key conversion fails.
    pub(crate) fn inspect_batch_order_reserved(
        &self,
        batch: &RecordBatch,
        memory_pool: &Arc<dyn MemoryPool>,
    ) -> Result<Option<BatchOrder>, BulkIngestError> {
        let n = batch.num_rows();
        if n == 0 {
            return Ok(None);
        }

        if let Some(prim_cols) = self.try_borrow_primitive_columns(batch) {
            let mut first_inversion: Option<usize> = None;
            let mut second_inversion = false;
            for i in 1..n {
                if compare_primitive_rows(&prim_cols, i - 1, i) == Ordering::Greater {
                    if first_inversion.is_none() {
                        first_inversion = Some(i);
                    } else {
                        second_inversion = true;
                        break;
                    }
                }
            }
            let order = match (first_inversion, second_inversion) {
                (None, _) => {
                    let first_key = self.key_at_row_reserved(
                        batch,
                        0,
                        memory_pool,
                        "bifrost-bulk-inspect-keys",
                    )?;
                    let last_key = if n == 1 {
                        first_key.try_clone(memory_pool, "bifrost-bulk-inspect-keys")?
                    } else {
                        self.key_at_row_reserved(
                            batch,
                            n - 1,
                            memory_pool,
                            "bifrost-bulk-inspect-keys",
                        )?
                    };
                    BatchOrder::Monotonic {
                        first_key,
                        last_key,
                    }
                }
                (Some(split_at), false) => {
                    let head_first_key = self.key_at_row_reserved(
                        batch,
                        0,
                        memory_pool,
                        "bifrost-bulk-inspect-keys",
                    )?;
                    let head_last_key = if split_at == 1 {
                        head_first_key.try_clone(memory_pool, "bifrost-bulk-inspect-keys")?
                    } else {
                        self.key_at_row_reserved(
                            batch,
                            split_at - 1,
                            memory_pool,
                            "bifrost-bulk-inspect-keys",
                        )?
                    };
                    let tail_first_key = self.key_at_row_reserved(
                        batch,
                        split_at,
                        memory_pool,
                        "bifrost-bulk-inspect-keys",
                    )?;
                    let tail_last_key = if split_at == n - 1 {
                        tail_first_key.try_clone(memory_pool, "bifrost-bulk-inspect-keys")?
                    } else {
                        self.key_at_row_reserved(
                            batch,
                            n - 1,
                            memory_pool,
                            "bifrost-bulk-inspect-keys",
                        )?
                    };
                    BatchOrder::SingleWraparound {
                        split_at,
                        head_first_key,
                        head_last_key,
                        tail_first_key,
                        tail_last_key,
                    }
                }
                (Some(_), true) => BatchOrder::Unsorted,
            };
            return Ok(Some(order));
        }

        let (rows, key_res) =
            self.convert_keys_reserved(batch, memory_pool, "bifrost-bulk-inspect-keys")?;
        let mut first_inversion: Option<usize> = None;
        let mut second_inversion = false;
        for i in 1..n {
            if rows.row(i - 1) > rows.row(i) {
                if first_inversion.is_none() {
                    first_inversion = Some(i);
                } else {
                    second_inversion = true;
                    break;
                }
            }
        }
        let order = match (first_inversion, second_inversion) {
            (None, _) => {
                let first_key =
                    ReservedKey::from_row(rows.row(0), memory_pool, "bifrost-bulk-inspect-keys")?;
                let last_key = ReservedKey::from_row(
                    rows.row(n - 1),
                    memory_pool,
                    "bifrost-bulk-inspect-keys",
                )?;
                BatchOrder::Monotonic {
                    first_key,
                    last_key,
                }
            }
            (Some(split_at), false) => {
                let head_first_key =
                    ReservedKey::from_row(rows.row(0), memory_pool, "bifrost-bulk-inspect-keys")?;
                let head_last_key = ReservedKey::from_row(
                    rows.row(split_at - 1),
                    memory_pool,
                    "bifrost-bulk-inspect-keys",
                )?;
                let tail_first_key = ReservedKey::from_row(
                    rows.row(split_at),
                    memory_pool,
                    "bifrost-bulk-inspect-keys",
                )?;
                let tail_last_key = ReservedKey::from_row(
                    rows.row(n - 1),
                    memory_pool,
                    "bifrost-bulk-inspect-keys",
                )?;
                BatchOrder::SingleWraparound {
                    split_at,
                    head_first_key,
                    head_last_key,
                    tail_first_key,
                    tail_last_key,
                }
            }
            (Some(_), true) => BatchOrder::Unsorted,
        };
        drop(rows);
        drop(key_res);
        Ok(Some(order))
    }

    /// Returns memory-reserved `(first_key, last_key)` for a non-empty `batch`,
    /// reserving converted-key workspace and copied key bytes in `memory_pool`
    /// under `consumer_name` before allocation.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the key workspace or copied key reservations, or
    /// [`BulkIngestError::Internal`] if key conversion fails.
    pub(crate) fn first_and_last_key_reserved(
        &self,
        batch: &RecordBatch,
        memory_pool: &Arc<dyn MemoryPool>,
        consumer_name: &str,
    ) -> Result<Option<(ReservedKey, ReservedKey)>, BulkIngestError> {
        let n = batch.num_rows();
        if n == 0 {
            return Ok(None);
        }
        let (first_rows, first_res) =
            self.convert_keys_reserved(&batch.slice(0, 1), memory_pool, consumer_name)?;
        let first = ReservedKey::from_row(first_rows.row(0), memory_pool, consumer_name)?;
        drop(first_rows);
        drop(first_res);
        if n == 1 {
            let last = first.try_clone(memory_pool, consumer_name)?;
            return Ok(Some((first, last)));
        }
        let (last_rows, last_res) =
            self.convert_keys_reserved(&batch.slice(n - 1, 1), memory_pool, consumer_name)?;
        let last = ReservedKey::from_row(last_rows.row(0), memory_pool, consumer_name)?;
        drop(last_rows);
        drop(last_res);
        Ok(Some((first, last)))
    }

    /// Sorts `batch` in-memory by `self.col_indices` and `self.sort_options`,
    /// reserving sort index, key, and output batch workspace in `memory_pool`
    /// before allocation and returning a [`ReservedBatch`] whose backing
    /// buffers own the output charge.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the sort workspace or output reservation, or
    /// [`BulkIngestError::Internal`] if Arrow lexsort or take fails.
    pub(crate) fn sort_batch_reserved(
        &self,
        batch: &RecordBatch,
        memory_pool: &Arc<dyn MemoryPool>,
    ) -> Result<ReservedBatch, BulkIngestError> {
        if batch.num_rows() <= 1 {
            return ReservedBatch::try_new(batch.clone(), memory_pool, "bifrost-bulk-sort-output");
        }
        let indices_bytes = batch.num_rows().saturating_mul(std::mem::size_of::<u32>());
        let key_estimate = self.estimate_converted_keys_bytes(batch);
        let output_estimate = batch_buffer_bytes(batch);
        let scratch_res = reserve_pool_bytes(
            memory_pool,
            "bifrost-bulk-sort-workspace",
            indices_bytes.saturating_add(key_estimate),
        )?;
        let output_res =
            reserve_pool_bytes(memory_pool, "bifrost-bulk-sort-output", output_estimate)?;

        let columns: Vec<SortColumn> = self
            .col_indices
            .iter()
            .zip(&self.sort_options)
            .map(|(&idx, &options)| SortColumn {
                values: batch.column(idx).clone(),
                options: Some(options),
            })
            .collect();
        let indices =
            lexsort_to_indices(&columns, None).map_err(|error| BulkIngestError::Internal {
                detail: format!("lexsort_to_indices failed: {error}"),
            })?;
        let sorted =
            take_record_batch(batch, &indices).map_err(|error| BulkIngestError::Internal {
                detail: format!("take_record_batch after sort failed: {error}"),
            })?;
        drop(indices);
        drop(scratch_res);

        ReservedBatch::try_new_from_workspace(
            sorted,
            memory_pool,
            "bifrost-bulk-sort-output",
            output_res,
        )
    }

    /// Returns the memory-reserved sort key of the final row in `batch`,
    /// reserving both conversion workspace and copied key bytes in
    /// `memory_pool` before allocation, or `None` when `batch` is empty.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the key workspace or copied key reservation, or
    /// [`BulkIngestError::Internal`] if sort-key conversion fails.
    pub(crate) fn last_key(
        &self,
        batch: &RecordBatch,
        memory_pool: &Arc<dyn MemoryPool>,
    ) -> Result<Option<ReservedKey>, BulkIngestError> {
        let n = batch.num_rows();
        if n == 0 {
            return Ok(None);
        }
        let (rows, res) = self.convert_keys_reserved(
            &batch.slice(n - 1, 1),
            memory_pool,
            "bifrost-bulk-rollover-keys",
        )?;
        let key = ReservedKey::from_row(rows.row(0), memory_pool, "bifrost-bulk-rollover-keys")?;
        drop(rows);
        drop(res);
        Ok(Some(key))
    }

    /// Returns the first row index in a non-decreasing sorted `batch` whose
    /// sort key is strictly greater than `boundary`, reserving converted-key
    /// bytes in `memory_pool` before conversion.
    ///
    /// Returns `0` when the entire batch is already strictly greater than
    /// `boundary`, `batch.num_rows()` when every row has `key <= boundary`, or
    /// the exact transition index inside `1..batch.num_rows()` when an
    /// equal-key run ends mid-batch.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// the key reservation, or [`BulkIngestError::Internal`] if sort-key
    /// conversion fails.
    pub(crate) fn first_row_strictly_greater_than(
        &self,
        batch: &RecordBatch,
        boundary: &ReservedKey,
        memory_pool: &Arc<dyn MemoryPool>,
    ) -> Result<usize, BulkIngestError> {
        let n = batch.num_rows();
        if n == 0 {
            return Ok(0);
        }
        // O(1) fast path: check first row.
        let (first_rows, first_res) = self.convert_keys_reserved(
            &batch.slice(0, 1),
            memory_pool,
            "bifrost-bulk-rollover-keys",
        )?;
        let first_gt = first_rows.row(0) > boundary.row();
        drop(first_rows);
        drop(first_res);
        if first_gt {
            return Ok(0);
        }
        // O(1) fast path: check last row.
        if n == 1 {
            return Ok(1);
        }
        let (last_rows, last_res) = self.convert_keys_reserved(
            &batch.slice(n - 1, 1),
            memory_pool,
            "bifrost-bulk-rollover-keys",
        )?;
        let last_le = last_rows.row(0) <= boundary.row();
        drop(last_rows);
        drop(last_res);
        if last_le {
            return Ok(n);
        }
        // Transition lies strictly inside `1..n`; reserve full-batch converted
        // keys in `memory_pool` before converting and binary-searching.
        let (rows, _rows_res) =
            self.convert_keys_reserved(batch, memory_pool, "bifrost-bulk-rollover-keys")?;
        let mut lo = 1_usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if rows.row(mid) <= boundary.row() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}

/// Key-only metadata for one `8,192`-row Arrow IPC block inside a spilled run.
pub(crate) struct BlockKeyRange {
    /// Zero-based Arrow IPC record-batch index inside the run file.
    block_idx: usize,
    /// First (minimum) sort key in this sorted block, retaining its memory
    /// reservation until the owning run drops.
    min_key: ReservedKey,
    /// Last (maximum) sort key in this sorted block, retaining its memory
    /// reservation until the owning run drops.
    max_key: ReservedKey,
    /// Exact row count of this block (`<= SPILL_BLOCK_ROWS`).
    row_count: usize,
    /// Conservative decoded byte bound for reading and decompressing this
    /// block from the serialized LZ4_FRAME Arrow IPC spill file (including
    /// encoded body/metadata read buffer, alignment, and decoded buffers).
    decoded_bound_bytes: usize,
}

/// One spilled temporary Arrow IPC run file written in `8,192`-row blocks with
/// a key-only block index, deleted automatically when all references drop.
///
/// Both the per-block keys in `blocks` and the separately allocated run
/// endpoint aliases (`min_key`, `max_key`) retain their [`MemoryReservation`]
/// through the lifetime of this run.
pub(crate) struct SpilledBlockRun {
    /// Temporary IPC file path on local scratch disk.
    path: PathBuf,
    /// Minimum sort key across the entire run (separately charged alias).
    min_key: ReservedKey,
    /// Maximum sort key across the entire run (separately charged alias).
    max_key: ReservedKey,
    /// Conservative byte bound for `IpcFileReader::try_new` (footer, metadata,
    /// retained dictionary batches, and `BufReader` buffer).
    reader_init_bytes: usize,
    /// Buffered reader window capacity (in bytes) accounted inside
    /// `reader_init_bytes`.
    reader_buf_bytes: usize,
    /// Maximum conservative decoded + key bytes of any single block in this run.
    max_block_bytes: usize,
    /// Key-only index of every `8,192`-row block in this run.
    blocks: Vec<BlockKeyRange>,
}

impl SpilledBlockRun {
    /// Returns the minimum sort key across this spilled run.
    #[must_use]
    pub(crate) fn min_key(&self) -> &ReservedKey {
        &self.min_key
    }

    /// Returns the maximum sort key across this spilled run.
    #[must_use]
    pub(crate) fn max_key(&self) -> &ReservedKey {
        &self.max_key
    }
}

impl Drop for SpilledBlockRun {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One strictly disjoint key-range shard produced by [`ResidencyPlan`] for
/// parallel k-way merge into concurrent Vortex file sealers.
///
/// Adjacent shards satisfy `shard[i].hi == shard[i + 1].lo`, so every key
/// belongs to strictly one shard and `file[i].max_key < file[i + 1].min_key`.
#[derive(Clone)]
pub(crate) struct KeyRangeShard {
    /// Inclusive lower bound (`None` = `-infinity`).
    pub(crate) lo: Option<OwnedRow>,
    /// Exclusive upper bound (`None` = `+infinity`).
    pub(crate) hi: Option<OwnedRow>,
}

impl KeyRangeShard {
    /// Returns `true` when `[min_key, max_key]` overlaps `[self.lo, self.hi)`.
    fn overlaps(&self, min_key: &ReservedKey, max_key: &ReservedKey) -> bool {
        if let Some(lo) = &self.lo
            && max_key.as_owned_row() < lo
        {
            return false;
        }
        if let Some(hi) = &self.hi
            && min_key.as_owned_row() >= hi
        {
            return false;
        }
        true
    }

    /// Returns `true` when `key` falls inside `[self.lo, self.hi)`.
    fn contains(&self, key: arrow::row::Row<'_>) -> bool {
        if let Some(lo) = &self.lo
            && key < lo.row()
        {
            return false;
        }
        if let Some(hi) = &self.hi
            && key >= hi.row()
        {
            return false;
        }
        true
    }
}

/// Interval-depth memory-bounded residency plan computed from the key-only
/// block indices of all spilled runs.
pub(crate) struct ResidencyPlan {
    /// Exact maximum number of simultaneously overlapping runs at any key.
    pub(crate) max_interval_depth: usize,
    /// Maximum concurrent runs permitted per merge worker within the memory
    /// budget (`0` or `1` when 2 blocks exceed budget; never forced above the
    /// actual budget).
    pub(crate) max_fan_in: usize,
    /// Strictly disjoint key-range shards for parallel merge + concurrent
    /// Vortex file sealing.
    pub(crate) shards: Vec<KeyRangeShard>,
}

/// Computes the exact maximum number of simultaneously overlapping runs at any
/// key across `runs` via a sweep-line over `[min_key, max_key]` intervals.
///
/// Touching endpoints (`run_a.max_key == run_b.min_key`) count as overlap
/// because equal keys must be merged together to preserve strict disjointness.
#[must_use]
fn interval_overlap_depth(runs: &[Arc<SpilledBlockRun>]) -> usize {
    if runs.is_empty() {
        return 0;
    }
    let mut events: Vec<(&OwnedRow, u8)> = Vec::with_capacity(runs.len() * 2);
    for run in runs {
        events.push((run.min_key.as_owned_row(), 0));
        events.push((run.max_key.as_owned_row(), 1));
    }
    events.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));

    let mut depth = 0_usize;
    let mut max_interval_depth = 0_usize;
    for (_, kind) in events {
        if kind == 0 {
            depth += 1;
            max_interval_depth = max_interval_depth.max(depth);
        } else {
            depth = depth.saturating_sub(1);
        }
    }
    max_interval_depth
}

impl ResidencyPlan {
    /// Computes the exact interval overlap depth, memory-bounded per-worker
    /// fan-in, and strictly disjoint key-range shards from the key-only
    /// metadata of `runs`.
    ///
    /// Bounds concurrent shards and per-worker fan-in so that
    /// `concurrent_workers * max_fan_in * max_block_bytes <= memory_budget_bytes`
    /// without unconditionally forcing `max_fan_in >= 2` when the budget cannot
    /// fit two blocks.
    #[must_use]
    pub(crate) fn compute(
        runs: &[Arc<SpilledBlockRun>],
        memory_budget_bytes: usize,
        max_shards: usize,
    ) -> Self {
        if runs.is_empty() {
            return Self {
                max_interval_depth: 0,
                max_fan_in: 0,
                shards: Vec::new(),
            };
        }

        let max_interval_depth = interval_overlap_depth(runs);
        let mut max_cursor_bytes = 1_usize;
        let mut max_block_bytes = 1_usize;
        for run in runs {
            max_block_bytes = max_block_bytes.max(run.max_block_bytes);
            max_cursor_bytes =
                max_cursor_bytes.max(run.reader_init_bytes.saturating_add(run.max_block_bytes));
        }
        // Account for one merge emit output workspace per worker alongside
        // active run cursors (payloads + keys + reader init).
        let per_worker_emit_bytes = max_block_bytes;

        let mut samples: Vec<(&OwnedRow, u64)> = Vec::new();
        let mut total_rows = 0_u64;
        for run in runs {
            for blk in &run.blocks {
                let rows = u64::try_from(blk.row_count).unwrap_or(0);
                total_rows = total_rows.saturating_add(rows);
                samples.push((blk.min_key.as_owned_row(), rows));
            }
        }

        // Minimum blocks one worker needs simultaneously: 1 for disjoint
        // depth-1 runs, or at least 2 when overlapping runs must be merged,
        // plus one emit output workspace per worker.
        let min_cursors_per_worker = if max_interval_depth > 1 {
            2_usize
        } else {
            1_usize
        };
        let min_bytes_per_worker = max_cursor_bytes
            .saturating_mul(min_cursors_per_worker)
            .saturating_add(per_worker_emit_bytes);
        let budget_capped_workers = (memory_budget_bytes / min_bytes_per_worker.max(1)).max(1);

        let desired_by_rows = usize::try_from(total_rows / MIN_ROWS_PER_SHARD)
            .unwrap_or(max_shards)
            .max(1);
        let shard_count = desired_by_rows
            .min(max_shards.max(1))
            .min(budget_capped_workers);

        if shard_count <= 1
            || total_rows < (SPILL_BLOCK_ROWS as u64) * 2
            || samples.len() < shard_count
        {
            let cursor_budget = memory_budget_bytes.saturating_sub(per_worker_emit_bytes);
            let max_fan_in = cursor_budget / max_cursor_bytes.max(1);
            return Self {
                max_interval_depth,
                max_fan_in,
                shards: vec![KeyRangeShard { lo: None, hi: None }],
            };
        }

        samples.sort_unstable_by(|a, b| a.0.cmp(b.0));

        let mut split_keys: Vec<OwnedRow> = Vec::with_capacity(shard_count - 1);
        let mut cumulative = 0_u64;
        let mut next_target_idx = 1_usize;
        for (key, rows) in samples {
            let target = total_rows.saturating_mul(next_target_idx as u64) / (shard_count as u64);
            if cumulative >= target && split_keys.last().is_none_or(|prev| prev < key) {
                split_keys.push(key.clone());
                next_target_idx += 1;
                if next_target_idx >= shard_count {
                    break;
                }
            }
            cumulative = cumulative.saturating_add(rows);
        }

        let mut shards = Vec::with_capacity(split_keys.len() + 1);
        let mut prev_lo: Option<OwnedRow> = None;
        for split in split_keys {
            shards.push(KeyRangeShard {
                lo: prev_lo,
                hi: Some(split.clone()),
            });
            prev_lo = Some(split);
        }
        shards.push(KeyRangeShard {
            lo: prev_lo,
            hi: None,
        });

        let concurrent_workers = shards.len().min(max_shards.max(1)).max(1);
        let per_worker_budget = memory_budget_bytes / concurrent_workers;
        let cursor_budget = per_worker_budget.saturating_sub(per_worker_emit_bytes);
        let max_fan_in = cursor_budget / max_cursor_bytes.max(1);

        Self {
            max_interval_depth,
            max_fan_in,
            shards,
        }
    }
}

/// Finalized work produced by [`PartitionSortBuffer::into_finish_plan`].
pub(crate) enum PartitionFinishPlan {
    /// Small load stayed 100% in memory (zero disk spill); emit these strictly
    /// sorted, memory-reserved batches directly into Vortex files while
    /// preserving equal-key groups across roll boundaries via `spec`.
    Direct {
        /// Compiled sort specification for boundary-key inspection when rolling
        /// output files.
        spec: SortKeySpec,
        /// Strictly sorted in-memory batches carrying their live pool
        /// reservations.
        batches: Vec<ReservedBatch>,
    },
    /// Spilled `8,192`-row block-indexed runs require parallel strictly disjoint
    /// key-range sealing across `shards` (each shard streams directly when only
    /// 1 run overlaps, or runs an on-demand block-decode k-way merge when
    /// multiple runs overlap).
    ParallelDisjoint {
        /// Compiled sort specification for cloning onto merge workers.
        spec: SortKeySpec,
        /// Stamped Arrow schema of the partition.
        schema: SchemaRef,
        /// Spilled sorted runs (already reduced to `max_interval_depth <= max_fan_in`).
        runs: Vec<Arc<SpilledBlockRun>>,
        /// Strictly disjoint key-range shards (`file[i].max < file[i+1].min`).
        shards: Vec<KeyRangeShard>,
        /// Milliseconds spent flushing the final buffered run and draining
        /// in-flight background spill workers.
        spill_drain_ms: u64,
        /// Milliseconds spent computing [`ResidencyPlan`] and running any
        /// bounded fan-in reduction passes.
        plan_ms: u64,
    },
}

/// Background join handle for one in-flight spill worker owned by
/// [`PartitionSortBuffer`].
type SpillWorkerHandle =
    std::thread::JoinHandle<Result<Option<Arc<SpilledBlockRun>>, BulkIngestError>>;

/// Per-partition strictly disjoint sort coordinator supporting both `O(N)`
/// already-sorted verification and interval-depth memory-bounded on-demand
/// `8,192`-row block-decode parallel k-way merge.
pub(crate) struct PartitionSortBuffer {
    /// Compiled sort specification.
    spec: SortKeySpec,
    /// Schema of batches in this partition.
    schema: SchemaRef,
    /// Shared memory pool governing retained batches, sort/concat workspace,
    /// and active merge cursors.
    memory_pool: Arc<dyn MemoryPool>,
    /// Memory ceiling before spilling an in-memory run to `8,192`-row blocks.
    max_buffer_bytes: usize,
    /// Memory ceiling for concurrent resident blocks during k-way merge.
    merge_residency_bytes: usize,
    /// In-memory sorted batches accumulated in the active run buffer, each
    /// retaining its live [`MemoryReservation`].
    buffered: Vec<ReservedBatch>,
    /// Approximate heap bytes currently held in `buffered`.
    buffered_bytes: usize,
    /// Spilled `8,192`-row block-indexed sorted Arrow IPC runs.
    spilled_runs: Vec<Arc<SpilledBlockRun>>,
    /// Highest key observed in `buffered` for O(1) cross-batch inversion
    /// detection, retaining its memory reservation until cleared or dropped.
    window_last_key: Option<ReservedKey>,
    /// Whether any cross-batch inversion was observed inside `buffered`.
    window_had_inversion: bool,
    /// Shared cancellation flag signalling in-flight background spill workers to
    /// abort promptly on error, cancellation, or drop.
    spill_cancel: Arc<AtomicBool>,
    /// Effective CPU budget scaling concurrent background spill workers.
    effective_cpu: usize,
    /// Bounded queue of in-flight background spill workers
    /// (`<= max_inflight_spill_workers(self.effective_cpu)`).
    inflight_spills: Vec<SpillWorkerHandle>,
}

impl PartitionSortBuffer {
    /// Creates a new [`PartitionSortBuffer`] with explicit `max_buffer_bytes`
    /// run cap and default merge residency budget backed by `memory_pool`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(
        spec: SortKeySpec,
        schema: SchemaRef,
        memory_pool: Arc<dyn MemoryPool>,
        max_buffer_bytes: usize,
    ) -> Self {
        Self {
            spec,
            schema,
            memory_pool,
            max_buffer_bytes: max_buffer_bytes.max(1 << 20),
            merge_residency_bytes: DEFAULT_MERGE_RESIDENCY_BYTES,
            buffered: Vec::new(),
            buffered_bytes: 0,
            spilled_runs: Vec::new(),
            window_last_key: None,
            window_had_inversion: false,
            spill_cancel: Arc::new(AtomicBool::new(false)),
            effective_cpu: 4,
            inflight_spills: Vec::new(),
        }
    }

    /// Creates a new [`PartitionSortBuffer`] whose run-buffer and merge
    /// residency budgets scale from `memory_pool.memory_limit()` via
    /// [`scaled_sort_budgets`] and whose background spill workers scale from
    /// `effective_cpu` and observe `spill_cancel`.
    #[must_use]
    pub(crate) fn for_memory_pool(
        spec: SortKeySpec,
        schema: SchemaRef,
        memory_pool: Arc<dyn MemoryPool>,
        spill_cancel: Arc<AtomicBool>,
        effective_cpu: usize,
    ) -> Self {
        let (max_buffer_bytes, merge_residency_bytes) = scaled_sort_budgets(&memory_pool);
        Self {
            spec,
            schema,
            memory_pool,
            max_buffer_bytes: max_buffer_bytes.max(1),
            merge_residency_bytes,
            buffered: Vec::new(),
            buffered_bytes: 0,
            spilled_runs: Vec::new(),
            window_last_key: None,
            window_had_inversion: false,
            spill_cancel,
            effective_cpu: effective_cpu.max(1),
            inflight_spills: Vec::new(),
        }
    }

    /// Overrides the merge residency memory budget (used by bounded-memory
    /// multi-pass merge and budget-refusal tests).
    #[cfg(test)]
    pub(crate) fn with_merge_residency_bytes(mut self, bytes: usize) -> Self {
        self.merge_residency_bytes = bytes;
        self
    }

    /// Reaps any already-completed background spill workers without blocking.
    ///
    /// If any completed worker failed or panicked, cancels and joins every
    /// remaining in-flight spill worker before returning the error.
    ///
    /// # Errors
    ///
    /// Propagates the failed worker's [`BulkIngestError`] or returns
    /// [`BulkIngestError::Internal`] if a spill worker panicked.
    fn collect_finished_spills(&mut self) -> Result<(), BulkIngestError> {
        let mut idx = 0_usize;
        while idx < self.inflight_spills.len() {
            if self.inflight_spills[idx].is_finished() {
                let handle = self.inflight_spills.remove(idx);
                self.harvest_spill_handle(handle)?;
            } else {
                idx += 1;
            }
        }
        Ok(())
    }

    /// Joins the oldest in-flight background spill worker and appends its
    /// [`SpilledBlockRun`] to `self.spilled_runs`.
    ///
    /// On error or panic, cancels and joins all remaining sibling spill workers
    /// before returning so no background worker outlives teardown.
    ///
    /// # Errors
    ///
    /// Propagates the worker's [`BulkIngestError`] or returns
    /// [`BulkIngestError::Internal`] if the worker thread panicked.
    fn join_oldest_spill(&mut self) -> Result<(), BulkIngestError> {
        if self.inflight_spills.is_empty() {
            return Ok(());
        }
        let handle = self.inflight_spills.remove(0);
        self.harvest_spill_handle(handle)
    }

    /// Joins one removed [`SpillWorkerHandle`], cancelling and joining all
    /// remaining sibling spill workers on error or panic.
    fn harvest_spill_handle(&mut self, handle: SpillWorkerHandle) -> Result<(), BulkIngestError> {
        match handle.join() {
            Ok(Ok(Some(run))) => {
                self.spilled_runs.push(run);
                Ok(())
            }
            Ok(Ok(None)) => Ok(()),
            Ok(Err(error)) => {
                self.cancel_and_join_all_spills();
                Err(error)
            }
            Err(_) => {
                self.cancel_and_join_all_spills();
                Err(BulkIngestError::Internal {
                    detail: "background spill worker thread panicked".to_owned(),
                })
            }
        }
    }

    /// Signals cancellation and joins every remaining in-flight background
    /// spill worker.
    fn cancel_and_join_all_spills(&mut self) {
        self.spill_cancel.store(true, AtomicOrdering::Release);
        for handle in self.inflight_spills.drain(..) {
            let _ = handle.join();
        }
    }

    /// Joins all in-flight background spill workers, aborting and settling
    /// every worker promptly if `cancel` is signalled.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled, or
    /// propagates any background spill worker error.
    fn drain_all_spills(&mut self, cancel: &AtomicBool) -> Result<(), BulkIngestError> {
        while !self.inflight_spills.is_empty() {
            if cancel.load(AtomicOrdering::Acquire) {
                self.cancel_and_join_all_spills();
                return Err(BulkIngestError::ShuttingDown);
            }
            self.join_oldest_spill()?;
        }
        Ok(())
    }

    /// Dispatches `self.buffered` to a core-scaled background spill worker
    /// thread (`<= max_inflight_spill_workers()` in flight) so LZ4 compression
    /// and disk writes overlap with incoming batch conformance and sorting.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] when cancellation is active,
    /// propagates errors from completed background spill workers, or returns
    /// [`BulkIngestError::Internal`] if cloning `RowConverter` or spawning the
    /// spill thread fails.
    fn spawn_background_spill(&mut self) -> Result<(), BulkIngestError> {
        if self.buffered.is_empty() {
            return Ok(());
        }
        self.collect_finished_spills()?;
        let max_workers = max_inflight_spill_workers(self.effective_cpu);
        while self.inflight_spills.len() >= max_workers {
            self.join_oldest_spill()?;
        }
        if self.spill_cancel.load(AtomicOrdering::Acquire) {
            self.cancel_and_join_all_spills();
            return Err(BulkIngestError::ShuttingDown);
        }

        let batches = std::mem::take(&mut self.buffered);
        let had_inv = self.window_had_inversion;
        self.buffered_bytes = 0;
        self.window_last_key = None;
        self.window_had_inversion = false;

        let worker_spec = self.spec.clone_for_worker()?;
        let schema = Arc::clone(&self.schema);
        let memory_pool = Arc::clone(&self.memory_pool);
        let cancel = Arc::clone(&self.spill_cancel);
        let handle = std::thread::Builder::new()
            .name("bifrost-bulk-spill".to_owned())
            .spawn(move || {
                spill_batches_to_run(
                    &worker_spec,
                    &schema,
                    &memory_pool,
                    batches,
                    had_inv,
                    &cancel,
                )
            })
            .map_err(|error| BulkIngestError::Internal {
                detail: format!("spawn background spill worker thread: {error}"),
            })?;
        self.inflight_spills.push(handle);
        Ok(())
    }

    /// Feeds one non-empty conformed [`ReservedBatch`], transferring ownership
    /// of its [`MemoryReservation`] into the sort buffer, verifying local order
    /// in `O(N)`, splitting single-wraparound batches into two clean monotonic
    /// runs without full-buffer inversion sorting, and dispatching an
    /// `8,192`-row block-indexed spill run whenever `buffered_bytes` reaches
    /// `max_buffer_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when sort workspace or
    /// output reservations fail, [`BulkIngestError::ShuttingDown`] on
    /// cancellation, or [`BulkIngestError::Internal`] on sort or spill failure.
    pub(crate) fn push(&mut self, reserved: ReservedBatch) -> Result<(), BulkIngestError> {
        self.collect_finished_spills()?;
        if reserved.batch.num_rows() == 0 {
            return Ok(());
        }
        // Once the active window has any inversion, skip per-batch order
        // inspection and synchronous sorting on the single writer thread; the
        // background spill worker (or `into_finish_plan` for small loads) will
        // sort the window once in parallel.
        if self.window_had_inversion {
            let batch_bytes = reserved
                .reserved_bytes()
                .max(batch_buffer_bytes(&reserved.batch));
            self.buffered.push(reserved);
            self.buffered_bytes = self.buffered_bytes.saturating_add(batch_bytes);
            if self.buffered_bytes >= self.max_buffer_bytes {
                self.spawn_background_spill()?;
            }
            return Ok(());
        }
        let order = loop {
            match self
                .spec
                .inspect_batch_order_reserved(&reserved.batch, &self.memory_pool)
            {
                Ok(order) => break order,
                Err(BulkIngestError::CapacityExceeded { .. })
                    if !self.inflight_spills.is_empty() =>
                {
                    self.join_oldest_spill()?;
                }
                Err(error) => return Err(error),
            }
        };
        let Some(order) = order else {
            return Ok(());
        };
        match order {
            BatchOrder::SingleWraparound {
                split_at,
                head_first_key,
                head_last_key,
                tail_first_key,
                tail_last_key,
            } => {
                let (head, tail) = reserved.split_at(split_at);
                if self
                    .window_last_key
                    .as_ref()
                    .is_some_and(|prev| head_first_key < *prev)
                    && !self.buffered.is_empty()
                {
                    self.spawn_background_spill()?;
                }
                let head_bytes = batch_slice_buffer_bytes(&head.batch);
                self.window_last_key = Some(head_last_key);
                self.buffered.push(head);
                self.buffered_bytes = self.buffered_bytes.saturating_add(head_bytes);
                // Flush the monotonic head run cleanly (`had_inv = false`)
                // and start a fresh monotonic run with `tail`.
                self.spawn_background_spill()?;

                let tail_bytes = tail
                    .reserved_bytes()
                    .max(batch_slice_buffer_bytes(&tail.batch));
                self.window_last_key = Some(tail_last_key);
                self.buffered.push(tail);
                self.buffered_bytes = self.buffered_bytes.saturating_add(tail_bytes);
                if self.buffered_bytes >= self.max_buffer_bytes {
                    self.spawn_background_spill()?;
                }
                let _ = tail_first_key;
                Ok(())
            }
            BatchOrder::Monotonic {
                first_key,
                last_key,
            } => {
                if self
                    .window_last_key
                    .as_ref()
                    .is_some_and(|prev| first_key < *prev)
                {
                    if self.buffered_bytes >= self.max_buffer_bytes / 4 {
                        self.spawn_background_spill()?;
                    } else {
                        self.window_had_inversion = true;
                        self.window_last_key = None;
                    }
                }
                if !self.window_had_inversion {
                    self.window_last_key = Some(match self.window_last_key.take() {
                        Some(prev) if prev > last_key => prev,
                        _ => last_key,
                    });
                }
                let batch_bytes = reserved
                    .reserved_bytes()
                    .max(batch_buffer_bytes(&reserved.batch));
                self.buffered.push(reserved);
                self.buffered_bytes = self.buffered_bytes.saturating_add(batch_bytes);

                if self.buffered_bytes >= self.max_buffer_bytes {
                    self.spawn_background_spill()?;
                }
                Ok(())
            }
            BatchOrder::Unsorted => {
                self.window_had_inversion = true;
                self.window_last_key = None;
                let batch_bytes = reserved
                    .reserved_bytes()
                    .max(batch_buffer_bytes(&reserved.batch));
                self.buffered.push(reserved);
                self.buffered_bytes = self.buffered_bytes.saturating_add(batch_bytes);

                if self.buffered_bytes >= self.max_buffer_bytes {
                    self.spawn_background_spill()?;
                }
                Ok(())
            }
        }
    }

    /// Produces a [`PartitionFinishPlan`] guaranteeing strictly disjoint sorted
    /// output files across up to `max_shards` concurrent Vortex file sealers.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when the merge residency
    /// budget cannot fit the minimum active cursors or when concat/sort
    /// workspace reservations fail, [`BulkIngestError::ShuttingDown`] when
    /// `cancel` is signalled, or [`BulkIngestError::Internal`] on sort, spill,
    /// or intermediate bounded fan-in merge failure.
    pub(crate) fn into_finish_plan(
        mut self,
        max_shards: usize,
        cancel: &AtomicBool,
    ) -> Result<PartitionFinishPlan, BulkIngestError> {
        if cancel.load(AtomicOrdering::Acquire) {
            self.cancel_and_join_all_spills();
            return Err(BulkIngestError::ShuttingDown);
        }

        // Small-load in-memory fast path: zero disk spill.
        if self.spilled_runs.is_empty() && self.inflight_spills.is_empty() {
            if self.buffered.is_empty() {
                return Ok(PartitionFinishPlan::Direct {
                    spec: self.spec.clone_for_worker()?,
                    batches: Vec::new(),
                });
            }
            if !self.window_had_inversion {
                return Ok(PartitionFinishPlan::Direct {
                    spec: self.spec.clone_for_worker()?,
                    batches: std::mem::take(&mut self.buffered),
                });
            }
            let batches = std::mem::take(&mut self.buffered);
            self.buffered_bytes = 0;
            let combined = concat_reserved_batches(&self.schema, batches, &self.memory_pool)?;
            let sorted = self
                .spec
                .sort_batch_reserved(&combined.batch, &self.memory_pool)?;
            drop(combined);
            return Ok(PartitionFinishPlan::Direct {
                spec: self.spec.clone_for_worker()?,
                batches: vec![sorted],
            });
        }

        let spill_drain_start = Instant::now();
        if !self.buffered.is_empty()
            && let Err(error) = self.spill_buffered_run_cancellable(cancel)
        {
            self.cancel_and_join_all_spills();
            return Err(error);
        }
        self.drain_all_spills(cancel)?;
        let spill_drain_ms =
            u64::try_from(spill_drain_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        let plan_start = Instant::now();
        // Compute interval-depth residency plan and verify the budget can hold
        // the minimum required concurrent cursors before reducing or merging.
        let mut plan =
            ResidencyPlan::compute(&self.spilled_runs, self.merge_residency_bytes, max_shards);
        if plan.max_fan_in == 0 || (plan.max_interval_depth > 1 && plan.max_fan_in < 2) {
            return Err(BulkIngestError::CapacityExceeded {
                detail: format!(
                    "merge residency budget ({} bytes) cannot fit required concurrent run cursors (depth={}, max_fan_in={})",
                    self.merge_residency_bytes, plan.max_interval_depth, plan.max_fan_in
                ),
            });
        }
        while plan.max_interval_depth > plan.max_fan_in && self.spilled_runs.len() > 1 {
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            let reduction_plan =
                ResidencyPlan::compute(&self.spilled_runs, self.merge_residency_bytes, 1);
            if reduction_plan.max_fan_in < 2 {
                return Err(BulkIngestError::CapacityExceeded {
                    detail: format!(
                        "merge residency budget ({} bytes) cannot fit sequential reduction cursors (depth={}, reduction_fan_in={})",
                        self.merge_residency_bytes,
                        plan.max_interval_depth,
                        reduction_plan.max_fan_in
                    ),
                });
            }
            self.reduce_spilled_runs(plan.max_fan_in, reduction_plan.max_fan_in, cancel)?;
            plan =
                ResidencyPlan::compute(&self.spilled_runs, self.merge_residency_bytes, max_shards);
            if plan.max_fan_in == 0 || (plan.max_interval_depth > 1 && plan.max_fan_in < 2) {
                return Err(BulkIngestError::CapacityExceeded {
                    detail: format!(
                        "merge residency budget ({} bytes) cannot fit required concurrent run cursors (depth={}, max_fan_in={})",
                        self.merge_residency_bytes, plan.max_interval_depth, plan.max_fan_in
                    ),
                });
            }
        }

        let plan_ms = u64::try_from(plan_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(PartitionFinishPlan::ParallelDisjoint {
            spec: self.spec.clone_for_worker()?,
            schema: Arc::clone(&self.schema),
            runs: std::mem::take(&mut self.spilled_runs),
            shards: plan.shards,
            spill_drain_ms,
            plan_ms,
        })
    }

    /// Flushes any remaining in-memory batches to a spilled run, joins all
    /// in-flight background spill workers, and returns all [`SpilledBlockRun`]s
    /// for participation in interval-local overlap repair alongside staged
    /// provisional Vortex files.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled,
    /// [`BulkIngestError::CapacityExceeded`] when sort/spill reservations fail,
    /// or [`BulkIngestError::Internal`] on spill I/O or worker failure.
    pub(crate) fn into_spilled_runs(
        mut self,
        cancel: &AtomicBool,
    ) -> Result<Vec<Arc<SpilledBlockRun>>, BulkIngestError> {
        if cancel.load(AtomicOrdering::Acquire) {
            self.cancel_and_join_all_spills();
            return Err(BulkIngestError::ShuttingDown);
        }
        if !self.buffered.is_empty()
            && let Err(error) = self.spill_buffered_run_cancellable(cancel)
        {
            self.cancel_and_join_all_spills();
            return Err(error);
        }
        self.drain_all_spills(cancel)?;
        Ok(std::mem::take(&mut self.spilled_runs))
    }

    /// Synchronously spills `self.buffered` to one `8,192`-row block-indexed
    /// Arrow IPC run and releases all buffered batch reservations on completion.
    ///
    /// On the `O(N)` verify-only fast path (`!self.window_had_inversion`),
    /// skips `concat_batches` and `lexsort_to_indices` completely and writes
    /// blocks directly from the already-monotonic batches.
    #[cfg(test)]
    fn spill_buffered_run(&mut self) -> Result<(), BulkIngestError> {
        let cancel = AtomicBool::new(false);
        self.spill_buffered_run_cancellable(&cancel)
    }

    /// Synchronously spills `self.buffered` to one `8,192`-row block-indexed
    /// Arrow IPC run while polling `cancel` between blocks.
    fn spill_buffered_run_cancellable(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<(), BulkIngestError> {
        if self.buffered.is_empty() {
            return Ok(());
        }
        let batches = std::mem::take(&mut self.buffered);
        let had_inv = self.window_had_inversion;
        self.buffered_bytes = 0;
        self.window_last_key = None;
        self.window_had_inversion = false;

        if let Some(run) = spill_batches_to_run(
            &self.spec,
            &self.schema,
            &self.memory_pool,
            batches,
            had_inv,
            cancel,
        )? {
            self.spilled_runs.push(run);
        }
        Ok(())
    }

    /// Writes an already-sorted `sorted` batch as `8,192`-row Arrow IPC blocks
    /// with a key-only [`BlockKeyRange`] index.
    #[cfg(test)]
    fn spill_sorted_batch(&mut self, sorted: &RecordBatch) -> Result<(), BulkIngestError> {
        if sorted.num_rows() == 0 {
            return Ok(());
        }
        let total_rows = sorted.num_rows();
        let total_bytes = batch_buffer_bytes(sorted);
        let run =
            write_block_indexed_run(&self.spec, &self.schema, &self.memory_pool, |write_block| {
                let mut offset = 0;
                while offset < total_rows {
                    let len = SPILL_BLOCK_ROWS.min(total_rows - offset);
                    let est_bytes = total_bytes
                        .saturating_mul(len)
                        .div_ceil(total_rows.max(1))
                        .max(1);
                    write_block(sorted.slice(offset, len), est_bytes)?;
                    offset += len;
                }
                Ok(())
            })?;
        if let Some(run) = run {
            self.spilled_runs.push(Arc::new(run));
        }
        Ok(())
    }

    /// Reduces only overlapping interval components whose overlap depth exceeds
    /// `target_max_fan_in`, merging chunks of up to `reduction_fan_in` runs
    /// sequentially and dropping each consumed input chunk immediately after
    /// writing its merged run.
    ///
    /// Disjoint runs and connected components whose overlap depth is already
    /// `<= target_max_fan_in` are carried forward untouched with zero disk I/O.
    fn reduce_spilled_runs(
        &mut self,
        target_max_fan_in: usize,
        reduction_fan_in: usize,
        cancel: &AtomicBool,
    ) -> Result<(), BulkIngestError> {
        let mut old_runs = std::mem::take(&mut self.spilled_runs);
        old_runs.sort_unstable_by(|a, b| {
            a.min_key
                .cmp(&b.min_key)
                .then_with(|| a.max_key.cmp(&b.max_key))
        });

        // Partition sorted runs into connected interval components (touching
        // endpoints count as overlap, matching `interval_overlap_depth`).
        let mut components: Vec<Vec<Arc<SpilledBlockRun>>> = Vec::new();
        for run in old_runs {
            let overlaps_prev =
                components
                    .last()
                    .is_some_and(|comp: &Vec<Arc<SpilledBlockRun>>| {
                        comp.iter().any(|existing| run.min_key <= existing.max_key)
                    });
            if overlaps_prev {
                components
                    .last_mut()
                    .expect("non-empty components")
                    .push(run);
            } else {
                components.push(vec![run]);
            }
        }

        let mut next_runs = Vec::with_capacity(components.len());
        let full_range = KeyRangeShard { lo: None, hi: None };

        for mut component in components {
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            if component.len() <= target_max_fan_in
                || interval_overlap_depth(&component) <= target_max_fan_in
            {
                next_runs.extend(component);
                continue;
            }
            while !component.is_empty() {
                if cancel.load(AtomicOrdering::Acquire) {
                    return Err(BulkIngestError::ShuttingDown);
                }
                let take_len = component.len().min(reduction_fan_in);
                let chunk: Vec<Arc<SpilledBlockRun>> = component.drain(..take_len).collect();
                if chunk.len() == 1 {
                    next_runs.extend(chunk);
                    continue;
                }
                let merged = write_block_indexed_run(
                    &self.spec,
                    &self.schema,
                    &self.memory_pool,
                    |write_block| {
                        merge_key_range(
                            &chunk,
                            &full_range,
                            &self.spec,
                            &self.schema,
                            &self.memory_pool,
                            cancel,
                            |reserved| {
                                let batch = &reserved.batch;
                                let total_rows = batch.num_rows();
                                let total_bytes = batch_buffer_bytes(batch);
                                let mut offset = 0;
                                while offset < total_rows {
                                    let len = SPILL_BLOCK_ROWS.min(total_rows - offset);
                                    let est_bytes = total_bytes
                                        .saturating_mul(len)
                                        .div_ceil(total_rows.max(1))
                                        .max(1);
                                    write_block(batch.slice(offset, len), est_bytes)?;
                                    offset += len;
                                }
                                Ok(())
                            },
                        )
                    },
                )?;
                // Drop consumed input runs immediately so their temporary spill
                // files and retained key reservations are reclaimed before the
                // next chunk runs.
                drop(chunk);
                if let Some(run) = merged {
                    next_runs.push(Arc::new(run));
                }
            }
        }
        self.spilled_runs = next_runs;
        Ok(())
    }
}

impl Drop for PartitionSortBuffer {
    fn drop(&mut self) {
        if !self.inflight_spills.is_empty() {
            self.cancel_and_join_all_spills();
        }
    }
}

/// Spills `batches` (either already monotonic when `!had_inv` or requiring
/// concat+sort when `had_inv`) to one `8,192`-row block-indexed Arrow IPC run
/// while polling `cancel` between blocks and releasing all input batch
/// reservations immediately on completion or error.
///
/// # Errors
///
/// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled,
/// [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses sort,
/// concat, spill writer, scratch, or inspection reservations, or
/// [`BulkIngestError::Internal`] / [`BulkIngestError::InvalidStream`] on IPC
/// I/O or encoding failure.
fn spill_batches_to_run(
    spec: &SortKeySpec,
    schema: &SchemaRef,
    memory_pool: &Arc<dyn MemoryPool>,
    batches: Vec<ReservedBatch>,
    had_inv: bool,
    cancel: &AtomicBool,
) -> Result<Option<Arc<SpilledBlockRun>>, BulkIngestError> {
    if batches.is_empty() {
        return Ok(None);
    }
    if cancel.load(AtomicOrdering::Acquire) {
        return Err(BulkIngestError::ShuttingDown);
    }

    if !had_inv {
        let block_rows = monotonic_spill_block_rows(memory_pool);
        let run = write_block_indexed_run(spec, schema, memory_pool, |write_block| {
            for reserved in &batches {
                if cancel.load(AtomicOrdering::Acquire) {
                    return Err(BulkIngestError::ShuttingDown);
                }
                let batch = &reserved.batch;
                let total_rows = batch.num_rows();
                let total_bytes = batch_buffer_bytes(batch);
                let mut offset = 0;
                while offset < total_rows {
                    if cancel.load(AtomicOrdering::Acquire) {
                        return Err(BulkIngestError::ShuttingDown);
                    }
                    let len = block_rows.min(total_rows - offset);
                    let est_bytes = total_bytes
                        .saturating_mul(len)
                        .div_ceil(total_rows.max(1))
                        .max(1);
                    write_block(batch.slice(offset, len), est_bytes)?;
                    offset += len;
                }
            }
            Ok(())
        })?;
        drop(batches);
        return Ok(run.map(Arc::new));
    }

    let combined = concat_reserved_batches(schema, batches, memory_pool)?;
    if cancel.load(AtomicOrdering::Acquire) {
        return Err(BulkIngestError::ShuttingDown);
    }
    let sorted = spec.sort_batch_reserved(&combined.batch, memory_pool)?;
    drop(combined);
    let total_rows = sorted.batch.num_rows();
    if total_rows == 0 {
        return Ok(None);
    }
    let total_bytes = batch_buffer_bytes(&sorted.batch);
    let run = write_block_indexed_run(spec, schema, memory_pool, |write_block| {
        let mut offset = 0;
        while offset < total_rows {
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            let len = SPILL_BLOCK_ROWS.min(total_rows - offset);
            let est_bytes = total_bytes
                .saturating_mul(len)
                .div_ceil(total_rows.max(1))
                .max(1);
            write_block(sorted.batch.slice(offset, len), est_bytes)?;
            offset += len;
        }
        Ok(())
    })?;
    drop(sorted);
    Ok(run.map(Arc::new))
}

/// Concatenates `batches` into one [`ReservedBatch`], reserving the output
/// buffer in `memory_pool` **before** calling `concat_batches` and dropping the
/// input batches (and their reservations) immediately afterward.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
/// the concatenation workspace reservation, or [`BulkIngestError::Internal`] on
/// Arrow concatenation failure.
fn concat_reserved_batches(
    schema: &SchemaRef,
    batches: Vec<ReservedBatch>,
    memory_pool: &Arc<dyn MemoryPool>,
) -> Result<ReservedBatch, BulkIngestError> {
    let concat_estimate: usize = batches
        .iter()
        .map(|rb| batch_buffer_bytes(&rb.batch))
        .fold(0_usize, usize::saturating_add);
    let concat_res = reserve_pool_bytes(memory_pool, "bifrost-bulk-sort-concat", concat_estimate)?;
    let raw: Vec<RecordBatch> = batches.iter().map(|rb| rb.batch.clone()).collect();
    let combined = concat_batches(schema, &raw).map_err(|error| BulkIngestError::Internal {
        detail: format!("concat buffered batches for sort: {error}"),
    })?;
    drop(raw);
    drop(batches);
    ReservedBatch::try_new_from_workspace(
        combined,
        memory_pool,
        "bifrost-bulk-sort-concat",
        concat_res,
    )
}

/// Builds IPC write options with LZ4 frame compression when supported by the
/// compiled `arrow-ipc` crate, along with the conservative retained encoder
/// byte budget held by `IpcWriteContext` for the writer's full lifetime.
fn spill_ipc_write_options() -> (IpcWriteOptions, usize) {
    match IpcWriteOptions::default().try_with_compression(Some(CompressionType::LZ4_FRAME)) {
        Ok(options) => (options, SPILL_WRITER_LZ4_ENCODER_BYTES),
        Err(_) => (IpcWriteOptions::default(), 0),
    }
}

/// Test-only convenience wrapper around
/// [`inspect_spilled_ipc_bounds_with_known_decoded`] that inspects a completed
/// Arrow IPC spill file on disk without pre-computed per-block decoded sizes.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
/// metadata inspection reservations, or [`BulkIngestError::Internal`] /
/// [`BulkIngestError::InvalidStream`] on I/O or framing errors.
#[cfg(test)]
fn inspect_spilled_ipc_bounds(
    path: &Path,
    memory_pool: &Arc<dyn MemoryPool>,
) -> Result<(usize, Vec<usize>), BulkIngestError> {
    inspect_spilled_ipc_bounds_with_known_decoded(path, memory_pool, None)
}

/// Inspects a completed Arrow IPC spill file on disk to derive conservative
/// reader-initialization and per-block decoded bounds from its serialized
/// FlatBuffer metadata.
///
/// When `known_decoded_bytes` is `Some`, skips the per-buffer
/// `seek + read_exact(8)` compressed-header scan while still reserving and
/// validating footer and per-block FlatBuffer metadata against `memory_pool`.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
/// the footer or metadata inspection scratch reservation, or
/// [`BulkIngestError::Internal`] / [`BulkIngestError::InvalidStream`] when the
/// written spill file cannot be read or has malformed IPC framing.
#[cfg(test)]
fn inspect_spilled_ipc_bounds_with_known_decoded(
    path: &Path,
    memory_pool: &Arc<dyn MemoryPool>,
    known_decoded_bytes: Option<&[usize]>,
) -> Result<(usize, Vec<usize>), BulkIngestError> {
    const IPC_ALIGNMENT_PAD_PER_BUFFER: usize = 64;
    const MIN_READER_INIT_BYTES: usize = 1024;
    const IPC_CONTINUATION: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

    let mut file = File::open(path).map_err(|error| BulkIngestError::Internal {
        detail: format!(
            "open spill run for bound inspection {}: {error}",
            path.display()
        ),
    })?;
    let file_len = file
        .metadata()
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("stat spill run {}: {error}", path.display()),
        })?
        .len();
    if file_len < 10 {
        return Err(BulkIngestError::InvalidStream {
            detail: "spill run Arrow IPC file truncated before footer".to_owned(),
        });
    }

    let mut trailer = [0u8; 10];
    file.seek(SeekFrom::End(-10))
        .and_then(|_| file.read_exact(&mut trailer))
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("read spill run IPC trailer: {error}"),
        })?;
    if &trailer[4..10] != b"ARROW1" {
        return Err(BulkIngestError::InvalidStream {
            detail: "spill run Arrow IPC file missing trailing ARROW1 magic".to_owned(),
        });
    }
    let footer_len = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]) as usize;
    let footer_offset = file_len
        .checked_sub(10 + footer_len as u64)
        .ok_or_else(|| BulkIngestError::InvalidStream {
            detail: "spill run Arrow IPC footer length exceeds file size".to_owned(),
        })?;
    let _footer_res = reserve_pool_bytes(memory_pool, "bifrost-bulk-spill-inspect", footer_len)?;
    let mut footer_buf = vec![0u8; footer_len];
    file.seek(SeekFrom::Start(footer_offset))
        .and_then(|_| file.read_exact(&mut footer_buf))
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("read spill run IPC footer: {error}"),
        })?;
    let footer = arrow::ipc::root_as_footer(&footer_buf).map_err(|error| {
        BulkIngestError::InvalidStream {
            detail: format!("parse spill run IPC footer: {error}"),
        }
    })?;

    let mut inspect_block = |block: &arrow::ipc::Block,
                             known_decoded: Option<usize>|
     -> Result<usize, BulkIngestError> {
        let offset = u64::try_from(block.offset()).map_err(|_| BulkIngestError::InvalidStream {
            detail: "negative spill IPC block offset".to_owned(),
        })?;
        let meta_len = usize::try_from(block.metaDataLength()).map_err(|_| {
            BulkIngestError::InvalidStream {
                detail: "negative spill IPC metadata length".to_owned(),
            }
        })?;
        let body_len =
            usize::try_from(block.bodyLength()).map_err(|_| BulkIngestError::InvalidStream {
                detail: "negative spill IPC body length".to_owned(),
            })?;
        let _meta_res =
            reserve_pool_bytes(memory_pool, "bifrost-bulk-spill-inspect-meta", meta_len)?;
        let mut meta_buf = vec![0u8; meta_len];
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.read_exact(&mut meta_buf))
            .map_err(|error| BulkIngestError::Internal {
                detail: format!("read spill IPC block metadata: {error}"),
            })?;
        let meta_slice = if meta_buf.len() >= 8 && meta_buf[..4] == IPC_CONTINUATION {
            &meta_buf[8..]
        } else if meta_buf.len() >= 4 {
            &meta_buf[4..]
        } else {
            return Err(BulkIngestError::InvalidStream {
                detail: "spill IPC block metadata shorter than framing prefix".to_owned(),
            });
        };
        let msg = arrow::ipc::root_as_message(meta_slice).map_err(|error| {
            BulkIngestError::InvalidStream {
                detail: format!("parse spill IPC block message: {error}"),
            }
        })?;

        let rb = msg
            .header_as_record_batch()
            .or_else(|| msg.header_as_dictionary_batch().and_then(|d| d.data()));
        let (decoded_bytes, num_buffers) = if let Some(record_batch) = rb {
            let nbufs = record_batch.buffers().map_or(0, |b| b.len());
            let decoded = if let Some(known) = known_decoded {
                if record_batch.compression().is_none() {
                    known.max(uncompressed_buffer_bytes(&record_batch, body_len)?)
                } else {
                    known
                }
            } else if record_batch.compression().is_none() {
                uncompressed_buffer_bytes(&record_batch, body_len)?
            } else if let Some(buffers) = record_batch.buffers() {
                let body_start = offset
                    .checked_add(u64::try_from(meta_len).map_err(|_| {
                        BulkIngestError::InvalidStream {
                            detail: "spill IPC metadata length overflow".to_owned(),
                        }
                    })?)
                    .ok_or_else(|| BulkIngestError::InvalidStream {
                        detail: "spill IPC body offset overflow".to_owned(),
                    })?;
                let mut total = 0_usize;
                for buf in buffers {
                    let (buf_off, buf_len) =
                        validate_ipc_buffer_range(buf.offset(), buf.length(), body_len)?;
                    if buf_len == 0 {
                        continue;
                    }
                    if buf_len < 8 {
                        return Err(BulkIngestError::InvalidStream {
                            detail: format!(
                                "compressed Arrow IPC buffer length ({buf_len}) smaller than 8-byte header"
                            ),
                        });
                    }
                    let hdr_pos = body_start
                        .checked_add(u64::try_from(buf_off).map_err(|_| {
                            BulkIngestError::InvalidStream {
                                detail: "spill IPC buffer offset overflow".to_owned(),
                            }
                        })?)
                        .ok_or_else(|| BulkIngestError::InvalidStream {
                            detail: "spill IPC buffer seek position overflow".to_owned(),
                        })?;
                    let mut header = [0_u8; 8];
                    file.seek(SeekFrom::Start(hdr_pos))
                        .and_then(|_| file.read_exact(&mut header))
                        .map_err(|error| BulkIngestError::Internal {
                            detail: format!("read spill IPC compressed buffer header: {error}"),
                        })?;
                    let decoded_len = parse_compressed_ipc_buffer_len(header, buf_len, usize::MAX)?;
                    total = total.saturating_add(decoded_len);
                }
                total
            } else {
                0
            };
            (decoded, nbufs)
        } else {
            (0, 0)
        };
        let alignment = num_buffers.saturating_mul(IPC_ALIGNMENT_PAD_PER_BUFFER);
        // Bound simultaneous encoded read buffer + metadata + decoded buffers + alignment.
        Ok(meta_len
            .saturating_add(body_len)
            .saturating_add(decoded_bytes)
            .saturating_add(alignment))
    };

    let mut reader_init_bytes = footer_len.max(MIN_READER_INIT_BYTES);
    if let Some(dicts) = footer.dictionaries() {
        for dict in dicts {
            let dict_bound = inspect_block(dict, None)?;
            reader_init_bytes = reader_init_bytes.saturating_add(dict_bound);
        }
    }

    let mut block_decoded_bounds = Vec::new();
    if let Some(record_batches) = footer.recordBatches() {
        block_decoded_bounds.reserve(record_batches.len());
        for (idx, rb) in record_batches.iter().enumerate() {
            let known = known_decoded_bytes.and_then(|slice| slice.get(idx).copied());
            block_decoded_bounds.push(inspect_block(rb, known)?);
        }
    }

    Ok((reader_init_bytes, block_decoded_bounds))
}

/// `std::io::Write` adapter that counts exact cumulative bytes written through
/// it without flushing, seeking, or reopening the underlying file.
struct CountingWriter<W> {
    /// Underlying buffered writer.
    inner: W,
    /// Total bytes written through [`std::io::Write::write`].
    bytes_written: usize,
}

impl<W> CountingWriter<W> {
    /// Wraps `inner` with an initial byte count of `0`.
    const fn new(inner: W) -> Self {
        Self {
            inner,
            bytes_written: 0,
        }
    }

    /// Returns the cumulative byte count written through this adapter.
    const fn bytes_written(&self) -> usize {
        self.bytes_written
    }

    /// Consumes this adapter and returns the underlying writer.
    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: std::io::Write> std::io::Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.bytes_written = self.bytes_written.saturating_add(written);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Counts total Arrow buffers (data buffers, null bitmaps, and child buffers)
/// in `data` for exact IPC 64-byte alignment bound accounting.
fn count_array_data_buffers(data: &ArrayData) -> usize {
    let own = data.buffers().len();
    let nulls = usize::from(data.nulls().is_some());
    let children: usize = data.child_data().iter().map(count_array_data_buffers).sum();
    own.saturating_add(nulls).saturating_add(children)
}

/// Counts total Arrow buffers across all columns of `batch`.
fn count_batch_buffers(batch: &RecordBatch) -> usize {
    batch
        .columns()
        .iter()
        .map(|col| count_array_data_buffers(&col.to_data()))
        .fold(0_usize, usize::saturating_add)
}

/// Streams sorted `8,192`-row blocks produced by `producer` into a temporary
/// buffered Arrow IPC file (`BufWriter` over [`CountingWriter`]), reserving
/// spill writer metadata, I/O buffer, per-block encode scratch, spill sort
/// keys, and footer/metadata bounds in `memory_pool` prior to allocation, and
/// recording exact per-block pre-decode bounds during write with zero
/// post-write seeks.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
/// spill writer, encode scratch, key conversion, or bound accounting
/// reservations, or [`BulkIngestError::Internal`] /
/// [`BulkIngestError::InvalidStream`] on IPC I/O or encoding failure.
fn write_block_indexed_run(
    spec: &SortKeySpec,
    schema: &SchemaRef,
    memory_pool: &Arc<dyn MemoryPool>,
    producer: impl FnOnce(
        &mut dyn FnMut(RecordBatch, usize) -> Result<(), BulkIngestError>,
    ) -> Result<(), BulkIngestError>,
) -> Result<Option<SpilledBlockRun>, BulkIngestError> {
    const SPILL_WRITER_INIT_BYTES: usize = 4096;
    const SPILL_WRITER_PER_BLOCK_BYTES: usize = 128;
    const IPC_ALIGNMENT_PAD_PER_BUFFER: usize = 64;
    const MIN_READER_INIT_BYTES: usize = 1024;

    let (ipc_options, retained_encoder_bytes) = spill_ipc_write_options();
    let io_buf_bytes = spill_io_buf_capacity(memory_pool);
    let writer_res = reserve_pool_bytes(
        memory_pool,
        "bifrost-bulk-spill-writer",
        SPILL_WRITER_INIT_BYTES
            .saturating_add(retained_encoder_bytes)
            .saturating_add(io_buf_bytes),
    )?;
    let path =
        std::env::temp_dir().join(format!("wyrd-bulk-sort-run-{}.arrow", uuid::Uuid::now_v7()));
    let file = File::create(&path).map_err(|error| BulkIngestError::Internal {
        detail: format!("create spill run {}: {error}", path.display()),
    })?;
    #[cfg(test)]
    SPILL_FILES_CREATED.fetch_add(1, AtomicOrdering::AcqRel);
    let buffered_writer = CountingWriter::new(BufWriter::with_capacity(io_buf_bytes, file));
    let mut writer = IpcFileWriter::try_new_with_options(buffered_writer, schema, ipc_options)
        .map_err(|error| {
            let _ = std::fs::remove_file(&path);
            BulkIngestError::Internal {
                detail: format!("open IPC writer for spill run: {error}"),
            }
        })?;
    let schema_header_bytes = writer.get_ref().bytes_written();

    let mut blocks = Vec::new();
    let mut max_block_bytes = 1_usize;

    let write_result = producer(&mut |block: RecordBatch, est_bytes: usize| {
        if block.num_rows() == 0 {
            return Ok(());
        }
        let n = block.num_rows();
        let slice_bytes = batch_slice_buffer_bytes(&block);
        let block_write_bytes = slice_bytes
            .max(est_bytes)
            .saturating_add(block.num_columns().saturating_mul(128))
            .saturating_add(512);
        let _block_write_ws =
            reserve_pool_bytes(memory_pool, "bifrost-bulk-spill-write", block_write_bytes)?;
        let _block_meta_ws = reserve_pool_bytes(
            memory_pool,
            "bifrost-bulk-spill-inspect-meta",
            SPILL_WRITER_PER_BLOCK_BYTES,
        )?;
        let (first_key, last_key) = spec
            .first_and_last_key_reserved(&block, memory_pool, "bifrost-bulk-spill-keys")?
            .expect("non-empty block");
        let key_bound_bytes = spec.estimate_converted_keys_bytes(&block);
        writer_res
            .try_grow(SPILL_WRITER_PER_BLOCK_BYTES)
            .map_err(|error| BulkIngestError::CapacityExceeded {
                detail: format!("bifrost-bulk-spill-writer memory limit reached: {error}"),
            })?;
        let before_bytes = writer.get_ref().bytes_written();
        writer
            .write(&block)
            .map_err(|error| BulkIngestError::Internal {
                detail: format!("write spill run block: {error}"),
            })?;
        let after_bytes = writer.get_ref().bytes_written();
        let encoded_block_bytes = after_bytes.saturating_sub(before_bytes);
        let alignment = count_batch_buffers(&block).saturating_mul(IPC_ALIGNMENT_PAD_PER_BUFFER);
        // Bound simultaneous encoded read buffer + metadata + decoded buffers + alignment.
        let decoded_bound_bytes = encoded_block_bytes
            .saturating_add(slice_bytes)
            .saturating_add(alignment);
        max_block_bytes = max_block_bytes.max(decoded_bound_bytes.saturating_add(key_bound_bytes));
        blocks.push(BlockKeyRange {
            block_idx: blocks.len(),
            min_key: first_key,
            max_key: last_key,
            row_count: n,
            decoded_bound_bytes,
        });
        Ok(())
    });

    if let Err(error) = write_result {
        drop(writer);
        drop(writer_res);
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }

    let footer_est = blocks
        .len()
        .saturating_mul(SPILL_WRITER_PER_BLOCK_BYTES)
        .max(MIN_READER_INIT_BYTES);
    let footer_res = match reserve_pool_bytes(memory_pool, "bifrost-bulk-spill-inspect", footer_est)
    {
        Ok(res) => res,
        Err(error) => {
            drop(writer);
            drop(writer_res);
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
    };
    let pre_finish_bytes = writer.get_ref().bytes_written();
    if let Err(error) = writer.finish() {
        drop(footer_res);
        drop(writer);
        drop(writer_res);
        let _ = std::fs::remove_file(&path);
        return Err(BulkIngestError::Internal {
            detail: format!("finish spill run IPC file: {error}"),
        });
    }
    let post_finish_bytes = writer.get_ref().bytes_written();
    let footer_bytes = post_finish_bytes.saturating_sub(pre_finish_bytes);
    let counting = match writer.into_inner() {
        Ok(inner) => inner,
        Err(error) => {
            drop(footer_res);
            drop(writer_res);
            let _ = std::fs::remove_file(&path);
            return Err(BulkIngestError::Internal {
                detail: format!("finalize spill run IPC writer: {error}"),
            });
        }
    };
    let mut buf_writer = counting.into_inner();
    if let Err(error) = buf_writer.flush() {
        drop(buf_writer);
        drop(footer_res);
        drop(writer_res);
        let _ = std::fs::remove_file(&path);
        return Err(BulkIngestError::Internal {
            detail: format!("flush spill run buffered writer: {error}"),
        });
    }
    drop(buf_writer);
    drop(footer_res);
    drop(writer_res);

    if blocks.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }

    let reader_buf_bytes = post_finish_bytes.min(io_buf_bytes).max(8 * 1024);
    let reader_init_bytes = footer_bytes
        .max(MIN_READER_INIT_BYTES)
        .saturating_add(schema_header_bytes)
        .saturating_add(reader_buf_bytes);

    let min_key = blocks[0]
        .min_key
        .try_clone(memory_pool, "bifrost-bulk-spill-keys")
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&path);
        })?;
    let max_key = blocks
        .last()
        .expect("non-empty blocks")
        .max_key
        .try_clone(memory_pool, "bifrost-bulk-spill-keys")
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&path);
        })?;
    Ok(Some(SpilledBlockRun {
        path,
        min_key,
        max_key,
        reader_init_bytes,
        reader_buf_bytes,
        max_block_bytes,
        blocks,
    }))
}

/// Maximum number of contiguous `(batch_idx, start_row, end_row)` slices in
/// one merge emit window that [`flush_interleaved_window`] concatenates via
/// [`concat_batches`] before falling back to row-by-row
/// [`interleave_record_batch`].
const MAX_CONCAT_CONTIGUOUS_SLICES: usize = 64;

/// Test-only counters observing which emit and key-conversion fast paths
/// [`merge_key_range_with_stats`] executed.
#[cfg(test)]
#[derive(Default)]
struct MergeTestStats {
    /// Number of blocks emitted directly via the depth-1 zero-copy fast path.
    direct_emits: AtomicUsize,
    /// Number of windows emitted via `concat_batches`.
    concat_emits: AtomicUsize,
    /// Number of windows emitted via `interleave_record_batch`.
    interleave_emits: AtomicUsize,
    /// Number of interior blocks whose `convert_keys_reserved` call was skipped.
    skipped_key_conversions: AtomicUsize,
}

/// Shared immutable inputs for [`merge_key_range_with_stats`].
struct MergeRangeContext<'a> {
    /// Spilled sorted runs to scan.
    runs: &'a [Arc<SpilledBlockRun>],
    /// Target key-range shard `[lo, hi)`.
    shard: &'a KeyRangeShard,
    /// Compiled sort specification for key conversion and comparisons.
    spec: &'a SortKeySpec,
    /// Shared memory pool governing cursor blocks and emit buffers.
    memory_pool: &'a Arc<dyn MemoryPool>,
    /// Shared cancellation flag polled promptly during merge execution.
    cancel: &'a AtomicBool,
    /// Optional high-water mark tracker for simultaneously open cursors.
    peak_open_cursors: Option<&'a AtomicUsize>,
    /// Optional test-only fast-path execution counters.
    #[cfg(test)]
    test_stats: Option<&'a MergeTestStats>,
}

/// Executes an exact on-demand `8,192`-row block-decode k-way merge across all
/// `runs` intersecting `shard`, emitting `65,536`-row memory-reserved sorted
/// batches to `emit`.
///
/// Intersecting runs are sorted by their shard-clamped `min_key` and activated
/// **lazily** along the interval frontier: a run's [`BlockRunCursor`] is opened
/// only when its `min_key` enters the active heap frontier and is dropped
/// immediately upon exhaustion. Every active cursor block and output
/// concatenation buffer is reserved against `memory_pool` before allocation,
/// and `cancel` is polled promptly to abort in-flight merges.
///
/// # Errors
///
/// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled,
/// [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses a cursor
/// block or merge workspace reservation, or [`BulkIngestError::Internal`] on
/// IPC read, key comparison, concatenation, or downstream `emit` failure.
pub(crate) fn merge_key_range(
    runs: &[Arc<SpilledBlockRun>],
    shard: &KeyRangeShard,
    spec: &SortKeySpec,
    _schema: &SchemaRef,
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: &AtomicBool,
    emit: impl FnMut(ReservedBatch) -> Result<(), BulkIngestError>,
) -> Result<(), BulkIngestError> {
    let ctx = MergeRangeContext {
        runs,
        shard,
        spec,
        memory_pool,
        cancel,
        peak_open_cursors: None,
        #[cfg(test)]
        test_stats: None,
    };
    merge_key_range_with_stats(&ctx, emit)
}

/// One spilled run intersecting a shard, queued for lazy frontier activation.
struct PendingRun {
    /// Spilled run file metadata.
    run: Arc<SpilledBlockRun>,
    /// Ordered list of IPC block indices intersecting the target shard.
    matching_blocks: Vec<usize>,
    /// Shard-clamped lower bound key for frontier ordering
    /// (`max(first_block.min_key, shard.lo)`), retaining its memory charge
    /// while queued in the frontier.
    effective_min_key: ReservedKey,
}

/// Core implementation of [`merge_key_range`] with optional peak-open-cursor
/// instrumentation for unit tests.
///
/// # Errors
///
/// Returns the same error variants as [`merge_key_range`].
fn merge_key_range_with_stats(
    ctx: &MergeRangeContext<'_>,
    mut emit: impl FnMut(ReservedBatch) -> Result<(), BulkIngestError>,
) -> Result<(), BulkIngestError> {
    let MergeRangeContext {
        runs,
        shard,
        spec,
        memory_pool,
        cancel,
        peak_open_cursors,
        #[cfg(test)]
        test_stats,
    } = *ctx;
    if cancel.load(AtomicOrdering::Acquire) {
        return Err(BulkIngestError::ShuttingDown);
    }

    let mut pending_vec: Vec<PendingRun> = Vec::new();
    for run in runs {
        if !shard.overlaps(&run.min_key, &run.max_key) {
            continue;
        }
        let mut matching_blocks = Vec::new();
        let mut first_block_min: Option<&ReservedKey> = None;
        for blk in &run.blocks {
            if shard.overlaps(&blk.min_key, &blk.max_key) {
                if first_block_min.is_none() {
                    first_block_min = Some(&blk.min_key);
                }
                matching_blocks.push(blk.block_idx);
            }
        }
        let Some(first_min) = first_block_min else {
            continue;
        };
        let effective_min_key = match &shard.lo {
            Some(lo) if lo > first_min.as_owned_row() => {
                ReservedKey::from_row(lo.row(), memory_pool, "bifrost-bulk-merge-cursor-keys")?
            }
            _ => first_min.try_clone(memory_pool, "bifrost-bulk-merge-cursor-keys")?,
        };
        pending_vec.push(PendingRun {
            run: Arc::clone(run),
            matching_blocks,
            effective_min_key,
        });
    }
    pending_vec.sort_unstable_by(|a, b| a.effective_min_key.cmp(&b.effective_min_key));
    let mut pending_runs = std::collections::VecDeque::from(pending_vec);

    let mut cursors: Vec<Option<BlockRunCursor>> = Vec::new();
    let mut free_slots: Vec<usize> = Vec::new();
    let mut open_cursors = 0_usize;
    let mut heap = CursorMinHeap::new();

    let mut window_batches: Vec<(RecordBatch, usize)> = Vec::new();
    let mut window_row_counts: Vec<usize> = Vec::new();
    let mut indices: Vec<(usize, usize)> = Vec::with_capacity(MERGE_EMIT_ROWS);
    let mut contiguous_slices: Option<Vec<(usize, usize, usize)>> = Some(Vec::new());

    loop {
        if cancel.load(AtomicOrdering::Acquire) {
            return Err(BulkIngestError::ShuttingDown);
        }

        // Lazily activate pending runs whose shard-clamped min_key has entered
        // the active merge frontier (or the next run whenever the heap is empty).
        while let Some(front) = pending_runs.front() {
            let due = heap.peek().is_none_or(|top_idx| {
                let top_key = cursors[top_idx]
                    .as_ref()
                    .expect("heap run_idx refers to live cursor")
                    .current_key();
                front.effective_min_key.row() <= top_key
            });
            if !due {
                break;
            }
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            let next_run = pending_runs
                .pop_front()
                .expect("front checked immediately above");
            // Admit reader initialization + retained dictionaries BEFORE
            // `IpcFileReader::try_new` allocates footer/dictionary buffers.
            let reader_reservation = reserve_pool_bytes(
                memory_pool,
                "bifrost-bulk-merge-reader-init",
                next_run.run.reader_init_bytes,
            )?;
            let file =
                File::open(&next_run.run.path).map_err(|error| BulkIngestError::Internal {
                    detail: format!("open spill run {}: {error}", next_run.run.path.display()),
                })?;
            let buffered_reader = BufReader::with_capacity(next_run.run.reader_buf_bytes, file);
            let reader = IpcFileReader::try_new(buffered_reader, None).map_err(|error| {
                BulkIngestError::Internal {
                    detail: format!("read spill run IPC header: {error}"),
                }
            })?;
            let mut cursor = BlockRunCursor::new(
                reader,
                reader_reservation,
                next_run.run,
                next_run.matching_blocks,
                shard.clone(),
                Arc::clone(memory_pool),
            );
            #[cfg(test)]
            let skipped_counter = test_stats.map(|s| &s.skipped_key_conversions);
            if cursor.advance(
                spec,
                cancel,
                #[cfg(test)]
                skipped_counter,
            )? {
                let run_idx = if let Some(slot) = free_slots.pop() {
                    cursors[slot] = Some(cursor);
                    slot
                } else {
                    let slot = cursors.len();
                    cursors.push(Some(cursor));
                    slot
                };
                open_cursors += 1;
                if let Some(peak) = peak_open_cursors {
                    peak.fetch_max(open_cursors, AtomicOrdering::AcqRel);
                }
                heap.push(run_idx, &cursors);
            }
        }

        let Some(run_idx) = heap.pop(&cursors) else {
            break;
        };

        let whole_block_clear = {
            let cursor = cursors[run_idx]
                .as_ref()
                .expect("heap run_idx refers to live cursor");
            let max_key = cursor.current_block_max_key();
            let heap_clear = heap.peek().is_none_or(|top_idx| {
                let top_key = cursors[top_idx]
                    .as_ref()
                    .expect("heap run_idx refers to live cursor")
                    .current_key();
                max_key <= top_key
            });
            let pend_clear = pending_runs
                .front()
                .is_none_or(|pend| max_key <= pend.effective_min_key.row());
            heap_clear && pend_clear
        };

        // Depth-1 / non-overlapping block zero-copy direct emit: bypasses
        // `indices`, `window_batches`, `concat_batches`, and
        // `interleave_record_batch` completely, and avoids decoding the next
        // block until after `emit` consumes the current governed batch.
        if whole_block_clear && indices.is_empty() {
            let cursor = cursors[run_idx]
                .as_mut()
                .expect("heap run_idx refers to live cursor");
            let start_row = cursor.row_idx;
            let batch_end = cursor.current_batch_end;
            let len = batch_end.saturating_sub(start_row);
            if len > 0 && len <= MERGE_EMIT_ROWS {
                let (batch, backing_bytes) = cursor.take_current_batch();
                let slice = if start_row == 0 && batch_end == batch.num_rows() {
                    batch
                } else {
                    batch.slice(start_row, len)
                };
                #[cfg(test)]
                if let Some(stats) = test_stats {
                    stats.direct_emits.fetch_add(1, AtomicOrdering::AcqRel);
                }
                emit(ReservedBatch::from_already_governed(slice, backing_bytes))?;
                #[cfg(test)]
                let skipped_counter = test_stats.map(|s| &s.skipped_key_conversions);
                if cursor.advance(
                    spec,
                    cancel,
                    #[cfg(test)]
                    skipped_counter,
                )? {
                    heap.push(run_idx, &cursors);
                } else {
                    cursors[run_idx] = None;
                    free_slots.push(run_idx);
                    open_cursors = open_cursors.saturating_sub(1);
                }
                continue;
            }
        }

        if !whole_block_clear {
            cursors[run_idx]
                .as_mut()
                .expect("heap run_idx refers to live cursor")
                .ensure_keys(spec)?;
        }

        let (start_row, end_row) = {
            let cursor = cursors[run_idx]
                .as_ref()
                .expect("heap run_idx refers to live cursor");
            let start_row = cursor.row_idx;
            let batch_end = cursor.current_batch_end;
            let max_end = batch_end.min(start_row + (MERGE_EMIT_ROWS - indices.len()));

            if whole_block_clear {
                (start_row, max_end)
            } else {
                // Never advance past either the next active heap head OR the
                // next unactivated pending run's effective_min_key.
                let stop_key = match (heap.peek(), pending_runs.front()) {
                    (Some(top_idx), Some(pend)) => {
                        let top_key = cursors[top_idx]
                            .as_ref()
                            .expect("heap run_idx refers to live cursor")
                            .current_key();
                        let pend_key = pend.effective_min_key.row();
                        if top_key <= pend_key {
                            Some(top_key)
                        } else {
                            Some(pend_key)
                        }
                    }
                    (Some(top_idx), None) => Some(
                        cursors[top_idx]
                            .as_ref()
                            .expect("heap run_idx refers to live cursor")
                            .current_key(),
                    ),
                    (None, Some(pend)) => Some(pend.effective_min_key.row()),
                    (None, None) => None,
                };

                let mut end_row = start_row + 1;
                if let Some(bound) = stop_key {
                    while end_row < max_end && cursor.key_at(end_row) <= bound {
                        end_row += 1;
                    }
                } else {
                    end_row = max_end;
                }
                (start_row, end_row)
            }
        };

        let cursor = cursors[run_idx]
            .as_mut()
            .expect("heap run_idx refers to live cursor");
        let batch_idx = if let Some(idx) = cursor.window_batch_idx {
            idx
        } else {
            let idx = window_batches.len();
            window_batches.push(cursor.clone_current_batch());
            window_row_counts.push(0);
            cursor.window_batch_idx = Some(idx);
            idx
        };

        if let Some(slices) = contiguous_slices.as_mut() {
            if let Some((prev_batch, _prev_start, prev_end)) = slices.last_mut()
                && *prev_batch == batch_idx
                && *prev_end == start_row
            {
                *prev_end = end_row;
            } else if slices.len() < MAX_CONCAT_CONTIGUOUS_SLICES {
                slices.push((batch_idx, start_row, end_row));
            } else {
                contiguous_slices = None;
            }
        }

        window_row_counts[batch_idx] =
            window_row_counts[batch_idx].saturating_add(end_row - start_row);
        for row in start_row..end_row {
            indices.push((batch_idx, row));
        }

        cursor.row_idx = end_row;
        #[cfg(test)]
        let skipped_counter = test_stats.map(|s| &s.skipped_key_conversions);
        if cursor.advance(
            spec,
            cancel,
            #[cfg(test)]
            skipped_counter,
        )? {
            heap.push(run_idx, &cursors);
        } else {
            // Drop exhausted cursor immediately to release file handle and block memory.
            cursors[run_idx] = None;
            free_slots.push(run_idx);
            open_cursors = open_cursors.saturating_sub(1);
        }

        if indices.len() >= MERGE_EMIT_ROWS {
            let emitted = flush_interleaved_window(
                &mut window_batches,
                &mut window_row_counts,
                &mut indices,
                contiguous_slices.take(),
                memory_pool,
                #[cfg(test)]
                test_stats,
            )?;
            contiguous_slices = Some(Vec::new());
            for cursor in cursors.iter_mut().flatten() {
                cursor.window_batch_idx = None;
            }
            emit(emitted)?;
        }
    }

    if !indices.is_empty() {
        let emitted = flush_interleaved_window(
            &mut window_batches,
            &mut window_row_counts,
            &mut indices,
            contiguous_slices.take(),
            memory_pool,
            #[cfg(test)]
            test_stats,
        )?;
        emit(emitted)?;
    }
    Ok(())
}

/// Emits the accumulated merge window as one [`ReservedBatch`]:
/// 1. Zero-copy fast path when all rows form a single contiguous range from one
///    active block.
/// 2. Columnar [`concat_batches`] fast path when rows form a bounded number of
///    non-interleaved contiguous slices (`<= MAX_CONCAT_CONTIGUOUS_SLICES`).
/// 3. Row-by-row [`interleave_record_batch`] across active resident
///    `window_batches` for heavily interleaved windows.
///
/// Pre-reserves the output workspace in `memory_pool` before any allocation.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
/// the output workspace reservation, or [`BulkIngestError::Internal`] on Arrow
/// concat or interleave failure.
fn flush_interleaved_window(
    window_batches: &mut Vec<(RecordBatch, usize)>,
    window_row_counts: &mut Vec<usize>,
    indices: &mut Vec<(usize, usize)>,
    contiguous_slices: Option<Vec<(usize, usize, usize)>>,
    memory_pool: &Arc<dyn MemoryPool>,
    #[cfg(test)] test_stats: Option<&MergeTestStats>,
) -> Result<ReservedBatch, BulkIngestError> {
    if let Some(slices) = contiguous_slices {
        if slices.len() == 1 {
            let (batch_idx, start_row, end_row) = slices[0];
            let (batch, backing_bytes) = window_batches.swap_remove(batch_idx);
            let slice = if start_row == 0 && end_row == batch.num_rows() {
                batch
            } else {
                batch.slice(start_row, end_row - start_row)
            };
            window_batches.clear();
            window_row_counts.clear();
            indices.clear();
            #[cfg(test)]
            if let Some(stats) = test_stats {
                stats.direct_emits.fetch_add(1, AtomicOrdering::AcqRel);
            }
            return Ok(ReservedBatch::from_already_governed(slice, backing_bytes));
        }
        if slices.len() > 1 {
            let estimated_bytes: usize = window_batches
                .iter()
                .zip(window_row_counts.iter())
                .map(|((batch, backing_bytes), &picked)| {
                    let total_rows = batch.num_rows().max(1);
                    let base_bytes = batch_buffer_bytes(batch).max(*backing_bytes);
                    base_bytes.saturating_mul(picked).div_ceil(total_rows)
                })
                .fold(0_usize, usize::saturating_add)
                .max(1);
            let emit_ws =
                reserve_pool_bytes(memory_pool, "bifrost-bulk-merge-emit", estimated_bytes)?;
            let schema = window_batches[0].0.schema();
            let sliced: Vec<RecordBatch> = slices
                .into_iter()
                .map(|(batch_idx, start_row, end_row)| {
                    let batch = &window_batches[batch_idx].0;
                    if start_row == 0 && end_row == batch.num_rows() {
                        batch.clone()
                    } else {
                        batch.slice(start_row, end_row - start_row)
                    }
                })
                .collect();
            let merged =
                concat_batches(&schema, &sliced).map_err(|error| BulkIngestError::Internal {
                    detail: format!("concat contiguous k-way merged slices: {error}"),
                })?;
            drop(sliced);
            window_batches.clear();
            window_row_counts.clear();
            indices.clear();
            #[cfg(test)]
            if let Some(stats) = test_stats {
                stats.concat_emits.fetch_add(1, AtomicOrdering::AcqRel);
            }
            return ReservedBatch::try_new_from_workspace(
                merged,
                memory_pool,
                "bifrost-bulk-merge-emit",
                emit_ws,
            );
        }
    }

    let estimated_bytes: usize = window_batches
        .iter()
        .zip(window_row_counts.iter())
        .map(|((batch, backing_bytes), &picked)| {
            let total_rows = batch.num_rows().max(1);
            let base_bytes = batch_buffer_bytes(batch).max(*backing_bytes);
            base_bytes.saturating_mul(picked).div_ceil(total_rows)
        })
        .fold(0_usize, usize::saturating_add)
        .max(1);
    let emit_ws = reserve_pool_bytes(memory_pool, "bifrost-bulk-merge-emit", estimated_bytes)?;
    let batch_refs: Vec<&RecordBatch> = window_batches.iter().map(|(batch, _)| batch).collect();
    let merged = interleave_record_batch(&batch_refs, indices.as_slice()).map_err(|error| {
        BulkIngestError::Internal {
            detail: format!("interleave k-way merged batches: {error}"),
        }
    })?;
    drop(batch_refs);
    window_batches.clear();
    window_row_counts.clear();
    indices.clear();
    #[cfg(test)]
    if let Some(stats) = test_stats {
        stats.interleave_emits.fetch_add(1, AtomicOrdering::AcqRel);
    }
    ReservedBatch::try_new_from_workspace(merged, memory_pool, "bifrost-bulk-merge-emit", emit_ws)
}

/// Index-based binary min-heap of active `run_idx` slots ordered by
/// `(cursors[run_idx].current_key(), run_idx)` in-place without copying or
/// reserving sort keys on every heap operation.
struct CursorMinHeap {
    /// Binary min-heap storing indices into the active `cursors` slice.
    slots: Vec<usize>,
}

impl CursorMinHeap {
    /// Constructs an empty [`CursorMinHeap`].
    const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    /// Returns the smallest active `run_idx` without removing it.
    fn peek(&self) -> Option<usize> {
        self.slots.first().copied()
    }

    /// Inserts `run_idx` into the heap and restores the min-heap invariant.
    fn push(&mut self, run_idx: usize, cursors: &[Option<BlockRunCursor>]) {
        let mut idx = self.slots.len();
        self.slots.push(run_idx);
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if Self::is_less(self.slots[idx], self.slots[parent], cursors) {
                self.slots.swap(idx, parent);
                idx = parent;
            } else {
                break;
            }
        }
    }

    /// Removes and returns the smallest active `run_idx`, restoring the
    /// min-heap invariant.
    fn pop(&mut self, cursors: &[Option<BlockRunCursor>]) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let min_slot = self.slots.swap_remove(0);
        let len = self.slots.len();
        let mut idx = 0_usize;
        loop {
            let left = 2 * idx + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let smallest =
                if right < len && Self::is_less(self.slots[right], self.slots[left], cursors) {
                    right
                } else {
                    left
                };
            if Self::is_less(self.slots[smallest], self.slots[idx], cursors) {
                self.slots.swap(idx, smallest);
                idx = smallest;
            } else {
                break;
            }
        }
        Some(min_slot)
    }

    /// Compares two live cursor slots by `(current_key, run_idx)`.
    fn is_less(a: usize, b: usize, cursors: &[Option<BlockRunCursor>]) -> bool {
        let key_a = cursors[a]
            .as_ref()
            .expect("heap run_idx refers to live cursor")
            .current_key();
        let key_b = cursors[b]
            .as_ref()
            .expect("heap run_idx refers to live cursor")
            .current_key();
        match key_a.cmp(&key_b) {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => a < b,
        }
    }
}

/// On-demand `8,192`-row block reader over one spilled run restricted to a
/// [`KeyRangeShard`].
///
/// Holds a live reader-initialization reservation for `reader` (covering footer
/// and retained dictionaries), pre-reserves each block's serialized decoded
/// bound before reading/decompressing it, attaches shared backing-allocation
/// ownership to every decoded block so downstream slices retain the backing
/// charge after cursor advance, and reserves converted sort keys separately.
struct BlockRunCursor {
    /// Buffered random-access Arrow IPC file reader.
    reader: IpcFileReader<BufReader<File>>,
    /// Live reservation covering `reader`'s footer, metadata, dictionaries, and
    /// buffered I/O window.
    _reader_reservation: MemoryReservation,
    /// Shared run metadata providing per-block `[min_key, max_key]` and decoded
    /// byte bounds without copying keys.
    run: Arc<SpilledBlockRun>,
    /// Ordered list of IPC block indices intersecting `shard`.
    matching_blocks: Vec<usize>,
    /// Next position into `matching_blocks` to decode on demand.
    next_block_pos: usize,
    /// Block index of `current_batch` inside `self.run.blocks`.
    current_block_idx: usize,
    /// Active key-range filter `[lo, hi)`.
    shard: KeyRangeShard,
    /// Shared memory pool governing decoded blocks and converted sort keys.
    memory_pool: Arc<dyn MemoryPool>,
    /// Currently resident governed block (at most one per active run).
    current_batch: Option<RecordBatch>,
    /// Cached deduplicated backing-allocation bytes for `current_batch`.
    current_batch_backing_bytes: usize,
    /// Converted sort keys for `current_batch` (`None` on interior blocks
    /// until row-level comparison is actually needed).
    current_keys: Option<arrow::row::Rows>,
    /// Live reservation covering `current_keys`.
    keys_reservation: Option<MemoryReservation>,
    /// Next unconsumed row index inside `current_batch`.
    row_idx: usize,
    /// Exclusive upper row index inside `current_batch` whose keys `< shard.hi`.
    current_batch_end: usize,
    /// Index of `current_batch` inside the active merge emit window, or `None`
    /// if the current block has not yet been registered in the current window.
    window_batch_idx: Option<usize>,
}

impl BlockRunCursor {
    /// Constructs a lazily-positioned [`BlockRunCursor`] over `reader` for the
    /// `matching_blocks` intersecting `shard`, retaining `reader_reservation`
    /// until the cursor drops.
    fn new(
        reader: IpcFileReader<BufReader<File>>,
        reader_reservation: MemoryReservation,
        run: Arc<SpilledBlockRun>,
        matching_blocks: Vec<usize>,
        shard: KeyRangeShard,
        memory_pool: Arc<dyn MemoryPool>,
    ) -> Self {
        Self {
            reader,
            _reader_reservation: reader_reservation,
            run,
            matching_blocks,
            next_block_pos: 0,
            current_block_idx: 0,
            shard,
            memory_pool,
            current_batch: None,
            current_batch_backing_bytes: 0,
            current_keys: None,
            keys_reservation: None,
            row_idx: 0,
            current_batch_end: 0,
            window_batch_idx: None,
        }
    }

    /// Lazily converts and reserves sort keys for `current_batch` if deferred
    /// on an interior block.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `self.memory_pool`
    /// refuses the key reservation, or [`BulkIngestError::Internal`] if key
    /// conversion fails.
    fn ensure_keys(&mut self, spec: &SortKeySpec) -> Result<(), BulkIngestError> {
        if self.current_keys.is_some() {
            return Ok(());
        }
        let batch = self.current_batch.as_ref().expect("current_batch loaded");
        let (keys, keys_res) =
            spec.convert_keys_reserved(batch, &self.memory_pool, "bifrost-bulk-merge-cursor-keys")?;
        self.current_keys = Some(keys);
        self.keys_reservation = Some(keys_res);
        Ok(())
    }

    /// Returns the converted sort key at `row` inside the currently resident
    /// block.
    ///
    /// # Panics
    ///
    /// Panics if called before [`Self::ensure_keys`] has populated
    /// `current_keys` or if `row` is out of bounds for the resident block.
    fn key_at(&self, row: usize) -> arrow::row::Row<'_> {
        self.current_keys
            .as_ref()
            .expect("current_keys loaded")
            .row(row)
    }

    /// Returns the converted sort key at the cursor's current `row_idx`, using
    /// the pre-indexed block `min_key` when `row_idx == 0` and full-block key
    /// conversion was deferred.
    ///
    /// # Panics
    ///
    /// Panics if called before [`Self::advance`] has loaded a resident block.
    fn current_key(&self) -> arrow::row::Row<'_> {
        if let Some(keys) = self.current_keys.as_ref() {
            keys.row(self.row_idx)
        } else {
            debug_assert_eq!(self.row_idx, 0);
            self.run.blocks[self.current_block_idx].min_key.row()
        }
    }

    /// Returns the maximum sort key within `[self.row_idx, self.current_batch_end)`
    /// of the currently resident block, using the pre-indexed block `max_key`
    /// when full-block key conversion was deferred.
    ///
    /// # Panics
    ///
    /// Panics if called before [`Self::advance`] has loaded a resident block.
    fn current_block_max_key(&self) -> arrow::row::Row<'_> {
        if let Some(keys) = self.current_keys.as_ref() {
            keys.row(self.current_batch_end - 1)
        } else {
            self.run.blocks[self.current_block_idx].max_key.row()
        }
    }

    /// Clones the currently resident governed `RecordBatch` (Arc-cheap) paired
    /// with its cached deduplicated backing-allocation byte size for
    /// registration in the active merge emit window.
    ///
    /// # Panics
    ///
    /// Panics if called before [`Self::advance`] has loaded a resident block.
    fn clone_current_batch(&self) -> (RecordBatch, usize) {
        (
            self.current_batch
                .as_ref()
                .expect("current_batch loaded")
                .clone(),
            self.current_batch_backing_bytes,
        )
    }

    /// Moves ownership of the currently resident governed `RecordBatch` and its
    /// cached backing byte size out of the cursor for zero-copy direct emit,
    /// marking the current block exhausted.
    ///
    /// # Panics
    ///
    /// Panics if called before [`Self::advance`] has loaded a resident block.
    fn take_current_batch(&mut self) -> (RecordBatch, usize) {
        let batch = self.current_batch.take().expect("current_batch loaded");
        let backing_bytes = self.current_batch_backing_bytes;
        self.current_batch_backing_bytes = 0;
        self.current_keys = None;
        self.keys_reservation = None;
        self.row_idx = self.current_batch_end;
        self.window_batch_idx = None;
        (batch, backing_bytes)
    }

    /// Releases the currently resident block and converted sort keys.
    ///
    /// Any active merge window entry still holding a clone of `current_batch`
    /// keeps its shared backing charge alive until flushed.
    fn clear_current_block(&mut self) {
        self.current_batch = None;
        self.current_batch_backing_bytes = 0;
        self.current_keys = None;
        self.keys_reservation = None;
        self.row_idx = 0;
        self.current_batch_end = 0;
        self.window_batch_idx = None;
    }

    /// Ensures a valid row inside `shard` is positioned at `self.row_idx`,
    /// decoding the next block on demand when needed after pre-reserving its
    /// serialized decoded bound in `self.memory_pool`.
    ///
    /// For blocks strictly interior to `self.shard`
    /// (`blk.min_key >= shard.lo && blk.max_key < shard.hi`), skips
    /// `convert_keys_reserved` until row-level comparison is actually required.
    ///
    /// Returns `Ok(true)` when a valid row is positioned at `self.row_idx`, or
    /// `Ok(false)` once the run is exhausted for `self.shard`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled,
    /// [`BulkIngestError::CapacityExceeded`] when `self.memory_pool` refuses
    /// the block decode or key reservation, or [`BulkIngestError::Internal`] on
    /// IPC seek, decode, or sort-key conversion failure.
    fn advance(
        &mut self,
        spec: &SortKeySpec,
        cancel: &AtomicBool,
        #[cfg(test)] skipped_key_conversions: Option<&AtomicUsize>,
    ) -> Result<bool, BulkIngestError> {
        loop {
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            if self.row_idx < self.current_batch_end {
                if self.row_idx > 0 && self.current_keys.is_none() {
                    self.ensure_keys(spec)?;
                }
                return Ok(true);
            }
            self.clear_current_block();

            let Some(&block_idx) = self.matching_blocks.get(self.next_block_pos) else {
                return Ok(false);
            };
            self.next_block_pos += 1;

            let decoded_bound = self
                .run
                .blocks
                .get(block_idx)
                .map_or(self.run.max_block_bytes, |b| b.decoded_bound_bytes);

            // Admit the full serialized decoded bound BEFORE reading or
            // decompressing the LZ4_FRAME Arrow IPC block.
            let decode_ws = reserve_pool_bytes(
                &self.memory_pool,
                "bifrost-bulk-merge-cursor-decode",
                decoded_bound.max(1),
            )?;

            self.reader
                .set_index(block_idx)
                .map_err(|error| BulkIngestError::Internal {
                    detail: format!("seek spill run block {block_idx}: {error}"),
                })?;
            let Some(batch_result) = self.reader.next() else {
                drop(decode_ws);
                return Ok(false);
            };
            let raw_batch = batch_result.map_err(|error| BulkIngestError::Internal {
                detail: format!("read spill run block {block_idx}: {error}"),
            })?;
            if raw_batch.num_rows() == 0 {
                drop(decode_ws);
                continue;
            }
            // Transfer retained backing ownership from `decode_ws` onto the
            // decoded block's buffers and release unused decode workspace.
            let (batch, backing_bytes) = govern_batch_with_size_from_workspace(
                raw_batch,
                &self.memory_pool,
                "bifrost-bulk-merge-cursor-block",
                Some(decode_ws),
            )?;
            let n = batch.num_rows();

            let is_interior = self.run.blocks.get(block_idx).is_some_and(|blk| {
                let lo_ok = self
                    .shard
                    .lo
                    .as_ref()
                    .is_none_or(|lo| blk.min_key.row() >= lo.row());
                let hi_ok = self
                    .shard
                    .hi
                    .as_ref()
                    .is_none_or(|hi| blk.max_key.row() < hi.row());
                lo_ok && hi_ok
            });
            if is_interior {
                #[cfg(test)]
                if let Some(counter) = skipped_key_conversions {
                    counter.fetch_add(1, AtomicOrdering::AcqRel);
                }
                self.current_block_idx = block_idx;
                self.row_idx = 0;
                self.current_batch_end = n;
                self.current_keys = None;
                self.keys_reservation = None;
                self.current_batch = Some(batch);
                self.current_batch_backing_bytes = backing_bytes;
                return Ok(true);
            }

            let (keys, keys_res) = spec.convert_keys_reserved(
                &batch,
                &self.memory_pool,
                "bifrost-bulk-merge-cursor-keys",
            )?;

            let start = if let Some(lo) = &self.shard.lo {
                let mut l = 0_usize;
                let mut r = n;
                while l < r {
                    let mid = l + (r - l) / 2;
                    if keys.row(mid) < lo.row() {
                        l = mid + 1;
                    } else {
                        r = mid;
                    }
                }
                l
            } else {
                0
            };

            let end = if let Some(hi) = &self.shard.hi {
                let mut l = start;
                let mut r = n;
                while l < r {
                    let mid = l + (r - l) / 2;
                    if keys.row(mid) < hi.row() {
                        l = mid + 1;
                    } else {
                        r = mid;
                    }
                }
                l
            } else {
                n
            };

            if start >= end {
                drop(keys);
                drop(keys_res);
                drop(batch);
                continue;
            }
            debug_assert!(self.shard.contains(keys.row(start)));
            self.current_block_idx = block_idx;
            self.row_idx = start;
            self.current_batch_end = end;
            self.current_keys = Some(keys);
            self.keys_reservation = Some(keys_res);
            self.current_batch = Some(batch);
            self.current_batch_backing_bytes = backing_bytes;
            return Ok(true);
        }
    }
}

/// Metadata for one staged provisional Vortex file participating in
/// interval-local overlap repair.
pub(crate) struct VortexMergeInput {
    /// Object store holding the provisional Vortex object.
    pub(crate) objects: Arc<dyn ObjectStore>,
    /// Tokio runtime handle driving async object-store reads.
    pub(crate) runtime: tokio::runtime::Handle,
    /// Object-store key relative to the warehouse prefix.
    pub(crate) object_key: String,
    /// Encoded Vortex file size in bytes.
    pub(crate) file_size: u64,
    /// Minimum sort key in this file, retaining its memory reservation.
    pub(crate) min_key: ReservedKey,
    /// Maximum sort key in this file, retaining its memory reservation.
    pub(crate) max_key: ReservedKey,
    /// Exact upper bound on decoded Arrow bytes for any `SPILL_BLOCK_ROWS`-row
    /// chunk read from this file, recorded while streaming batches into the
    /// provisional Vortex sealer. Includes both logical Arrow buffers and any
    /// nested Vortex storage-schema expansion overhead (such as
    /// `FixedSizeBinary` -> `Binary` offsets at any depth).
    pub(crate) max_chunk_decoded_bytes: usize,
}

/// One sorted input participating in interval-local overlap repair.
pub(crate) enum OverlapMergeInput {
    /// Spilled `8,192`-row block-indexed Arrow IPC run on local scratch disk.
    Spill(Arc<SpilledBlockRun>),
    /// Staged provisional Vortex file in object storage.
    Vortex(VortexMergeInput),
}

impl OverlapMergeInput {
    /// Returns the minimum sort key of this input.
    #[must_use]
    pub(crate) fn min_key(&self) -> &ReservedKey {
        match self {
            Self::Spill(run) => &run.min_key,
            Self::Vortex(v) => &v.min_key,
        }
    }

    /// Returns the maximum sort key of this input.
    #[must_use]
    pub(crate) fn max_key(&self) -> &ReservedKey {
        match self {
            Self::Spill(run) => &run.max_key,
            Self::Vortex(v) => &v.max_key,
        }
    }

    /// Returns the trustworthy per-block decoded byte bound for one resident
    /// block from this input.
    #[must_use]
    fn block_bytes(&self) -> usize {
        match self {
            Self::Spill(run) => run.max_block_bytes,
            Self::Vortex(v) => v.max_chunk_decoded_bytes,
        }
    }

    /// Returns the conservative total cursor memory bound (reader init + one
    /// resident block) for this input.
    #[must_use]
    fn cursor_memory_bytes(&self) -> usize {
        match self {
            Self::Spill(run) => run.reader_init_bytes.saturating_add(run.max_block_bytes),
            Self::Vortex(v) => VORTEX_READER_INIT_BYTES.saturating_add(v.max_chunk_decoded_bytes),
        }
    }
}

/// Computes the exact maximum interval overlap depth across `inputs` via a
/// sweep-line over `[min_key, max_key]` (touching endpoints count as overlap).
#[must_use]
fn interval_overlap_depth_inputs(inputs: &[OverlapMergeInput]) -> usize {
    if inputs.is_empty() {
        return 0;
    }
    let mut events: Vec<(&OwnedRow, u8)> = Vec::with_capacity(inputs.len() * 2);
    for input in inputs {
        events.push((input.min_key().as_owned_row(), 0));
        events.push((input.max_key().as_owned_row(), 1));
    }
    events.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));

    let mut depth = 0_usize;
    let mut max_depth = 0_usize;
    for (_, kind) in events {
        if kind == 0 {
            depth += 1;
            max_depth = max_depth.max(depth);
        } else {
            depth = depth.saturating_sub(1);
        }
    }
    max_depth
}

/// On-demand `8,192`-row ordered Vortex reader cursor for interval-local
/// overlap repair under [`MemoryPool`] governance.
struct VortexRunCursor {
    /// Ordered stream of decoded Arrow batches cast back to the logical table
    /// schema.
    stream: BoxStream<'static, Result<RecordBatch, BulkIngestError>>,
    /// Tokio runtime handle driving async object-store reads.
    runtime: tokio::runtime::Handle,
    /// Live reservation covering reader metadata/footer state until drop.
    _reader_reservation: MemoryReservation,
    /// Shared memory pool governing decoded blocks and converted sort keys.
    memory_pool: Arc<dyn MemoryPool>,
    /// Pre-decode workspace reservation bound covering Vortex chunk decode,
    /// Arrow conversion, and any storage-to-logical schema casts.
    decode_workspace_bytes: usize,
    /// Currently resident governed block (at most one per active cursor).
    current_batch: Option<RecordBatch>,
    /// Cached deduplicated backing-allocation bytes for `current_batch`.
    current_batch_backing_bytes: usize,
    /// Converted sort keys for `current_batch`.
    current_keys: Option<arrow::row::Rows>,
    /// Live reservation covering `current_keys`.
    keys_reservation: Option<MemoryReservation>,
    /// Next unconsumed row index inside `current_batch`.
    row_idx: usize,
    /// Exclusive upper row index inside `current_batch`.
    current_batch_end: usize,
    /// Index of `current_batch` inside the active merge emit window.
    window_batch_idx: Option<usize>,
}

impl VortexRunCursor {
    /// Opens one staged provisional Vortex file from `input.objects` for
    /// ordered `SPILL_BLOCK_ROWS`-row streaming under `memory_pool` governance.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled,
    /// [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses the
    /// reader initialization reservation, or [`BulkIngestError::Internal`] if
    /// opening or planning the Vortex scan fails.
    fn open(
        input: VortexMergeInput,
        schema: SchemaRef,
        memory_pool: Arc<dyn MemoryPool>,
        cancel: &AtomicBool,
    ) -> Result<Self, BulkIngestError> {
        if cancel.load(AtomicOrdering::Acquire) {
            return Err(BulkIngestError::ShuttingDown);
        }
        let reader_reservation = reserve_pool_bytes(
            &memory_pool,
            "bifrost-bulk-repair-vortex-reader",
            VORTEX_READER_INIT_BYTES,
        )?;
        let VortexMergeInput {
            objects,
            runtime,
            object_key,
            file_size,
            max_chunk_decoded_bytes,
            ..
        } = input;

        let storage = crate::vortex::storage_schema(&schema);
        let has_storage_cast = storage
            .fields()
            .iter()
            .zip(schema.fields())
            .any(|(stored, logical)| stored.data_type() != logical.data_type());
        // `max_chunk_decoded_bytes` already covers both logical Arrow buffers
        // and any nested storage-schema expansion (`FixedSizeBinary` ->
        // `Binary` offsets at any depth). Reserve 3x when storage-to-logical
        // casting runs (Vortex chunk + storage Arrow array + logical cast
        // output) and 2x otherwise (Vortex chunk + Arrow array).
        let decode_multiplier = if has_storage_cast { 3 } else { 2 };
        let decode_workspace_bytes = max_chunk_decoded_bytes
            .max(1)
            .saturating_mul(decode_multiplier);

        let stream_schema = Arc::clone(&schema);
        let stream: BoxStream<'static, Result<RecordBatch, BulkIngestError>> =
            runtime.block_on(async move {
                let session = crate::vortex::bifrost_session(
                    vortex::io::runtime::tokio::TokioRuntime::current(),
                );
                let path = object_store::path::Path::from(object_key.as_str());
                let vxf = session
                    .open_options()
                    .with_file_size(file_size)
                    .include_metadata()
                    .open_object_store(&objects, path)
                    .await
                    .map_err(|error| BulkIngestError::Internal {
                        detail: format!(
                            "open provisional Vortex file {object_key} for overlap repair: {error}"
                        ),
                    })?;

                if vxf.row_count() == 0 {
                    return Ok(futures_util::stream::empty().boxed());
                }

                let names: Vec<&str> = stream_schema
                    .fields()
                    .iter()
                    .map(|field| field.name().as_str())
                    .collect();
                let projection = vortex::expr::select(names, vortex::expr::root())
                    .bind(vxf.dtype())
                    .and_then(|expr| expr.optimize_recursive())
                    .map_err(|error| BulkIngestError::Internal {
                        detail: format!(
                            "plan Vortex projection for overlap repair {object_key}: {error}"
                        ),
                    })?;
                let layout_reader =
                    vxf.layout_reader()
                        .map_err(|error| BulkIngestError::Internal {
                            detail: format!(
                                "open Vortex layout reader for overlap repair {object_key}: {error}"
                            ),
                        })?;
                let array_stream = ScanBuilder::new(session.clone(), layout_reader)
                    .with_projection(projection)
                    .with_ordered(true)
                    .with_split_by(SplitBy::RowCount(SPILL_BLOCK_ROWS))
                    .into_array_stream()
                    .map_err(|error| BulkIngestError::Internal {
                        detail: format!(
                            "build Vortex scan stream for overlap repair {object_key}: {error}"
                        ),
                    })?;

                let batches = array_stream
                    .map(move |chunk| {
                        let array = chunk.map_err(|error| BulkIngestError::Internal {
                            detail: format!("decode provisional Vortex chunk: {error}"),
                        })?;
                        let struct_field = arrow::datatypes::Field::new_struct(
                            "",
                            storage.fields().clone(),
                            false,
                        );
                        let mut ctx = session.create_execution_ctx();
                        let arrow_array = array
                            .execute_arrow(Some(&struct_field), &mut ctx)
                            .map_err(|error| BulkIngestError::Internal {
                                detail: format!(
                                    "convert provisional Vortex array to Arrow: {error}"
                                ),
                            })?;
                        let struct_array = arrow_array.as_struct();
                        let columns = struct_array
                            .columns()
                            .iter()
                            .zip(stream_schema.fields())
                            .map(|(column, field)| {
                                if column.data_type() == field.data_type() {
                                    Ok(Arc::clone(column))
                                } else {
                                    arrow::compute::cast(column, field.data_type())
                                }
                            })
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|error| BulkIngestError::Internal {
                                detail: format!(
                                    "cast provisional Vortex column to logical schema: {error}"
                                ),
                            })?;
                        let opts =
                            RecordBatchOptions::new().with_row_count(Some(struct_array.len()));
                        RecordBatch::try_new_with_options(
                            Arc::clone(&stream_schema),
                            columns,
                            &opts,
                        )
                        .map_err(|error| BulkIngestError::Internal {
                            detail: format!("build provisional Vortex RecordBatch: {error}"),
                        })
                    })
                    .boxed();

                Ok::<_, BulkIngestError>(batches)
            })?;

        Ok(Self {
            stream,
            runtime,
            _reader_reservation: reader_reservation,
            memory_pool,
            decode_workspace_bytes,
            current_batch: None,
            current_batch_backing_bytes: 0,
            current_keys: None,
            keys_reservation: None,
            row_idx: 0,
            current_batch_end: 0,
            window_batch_idx: None,
        })
    }

    /// Returns the converted sort key at `row` inside the resident block.
    fn key_at(&self, row: usize) -> arrow::row::Row<'_> {
        self.current_keys
            .as_ref()
            .expect("vortex cursor keys loaded")
            .row(row)
    }

    /// Returns the converted sort key at `self.row_idx`.
    fn current_key(&self) -> arrow::row::Row<'_> {
        self.key_at(self.row_idx)
    }

    /// Returns the maximum sort key in the currently resident block.
    fn current_block_max_key(&self) -> arrow::row::Row<'_> {
        self.key_at(self.current_batch_end - 1)
    }

    /// Clones the resident governed batch paired with its cached backing bytes.
    fn clone_current_batch(&self) -> (RecordBatch, usize) {
        (
            self.current_batch
                .as_ref()
                .expect("vortex cursor batch loaded")
                .clone(),
            self.current_batch_backing_bytes,
        )
    }

    /// Moves ownership of the resident governed batch out of the cursor for
    /// zero-copy direct emit, marking the block exhausted.
    fn take_current_batch(&mut self) -> (RecordBatch, usize) {
        let batch = self
            .current_batch
            .take()
            .expect("vortex cursor batch loaded");
        let backing_bytes = self.current_batch_backing_bytes;
        self.current_batch_backing_bytes = 0;
        self.current_keys = None;
        self.keys_reservation = None;
        self.row_idx = self.current_batch_end;
        self.window_batch_idx = None;
        (batch, backing_bytes)
    }

    /// Releases the currently resident block and converted sort keys.
    fn clear_current_block(&mut self) {
        self.current_batch = None;
        self.current_batch_backing_bytes = 0;
        self.current_keys = None;
        self.keys_reservation = None;
        self.row_idx = 0;
        self.current_batch_end = 0;
        self.window_batch_idx = None;
    }

    /// Advances to the next available row, pulling the next ordered Vortex
    /// block on demand under `memory_pool` governance.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled,
    /// [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses the
    /// decode or key reservation, or [`BulkIngestError::Internal`] on Vortex
    /// read or decode failure.
    fn advance(
        &mut self,
        spec: &SortKeySpec,
        cancel: &AtomicBool,
    ) -> Result<bool, BulkIngestError> {
        loop {
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            if self.row_idx < self.current_batch_end {
                return Ok(true);
            }
            self.clear_current_block();

            let decode_ws = reserve_pool_bytes(
                &self.memory_pool,
                "bifrost-bulk-repair-vortex-decode",
                self.decode_workspace_bytes,
            )?;
            let next_item = self.runtime.block_on(self.stream.next());
            let Some(batch_result) = next_item else {
                drop(decode_ws);
                return Ok(false);
            };
            let raw_batch = batch_result?;
            if raw_batch.num_rows() == 0 {
                drop(decode_ws);
                continue;
            }
            let (batch, backing_bytes) = govern_batch_with_size_from_workspace(
                raw_batch,
                &self.memory_pool,
                "bifrost-bulk-repair-vortex-block",
                Some(decode_ws),
            )?;
            let (keys, keys_res) = spec.convert_keys_reserved(
                &batch,
                &self.memory_pool,
                "bifrost-bulk-repair-vortex-keys",
            )?;
            let n = batch.num_rows();
            self.row_idx = 0;
            self.current_batch_end = n;
            self.current_batch = Some(batch);
            self.current_batch_backing_bytes = backing_bytes;
            self.current_keys = Some(keys);
            self.keys_reservation = Some(keys_res);
            self.window_batch_idx = None;
            return Ok(true);
        }
    }
}

/// Unified sorted-run cursor over either a local Arrow IPC [`BlockRunCursor`]
/// or a remote provisional [`VortexRunCursor`].
enum OverlapCursor {
    /// On-demand Arrow IPC spill cursor.
    Spill(Box<BlockRunCursor>),
    /// On-demand provisional Vortex object cursor.
    Vortex(Box<VortexRunCursor>),
}

impl OverlapCursor {
    /// Returns the sort key at the cursor's current row.
    fn current_key(&self) -> arrow::row::Row<'_> {
        match self {
            Self::Spill(c) => c.current_key(),
            Self::Vortex(c) => c.current_key(),
        }
    }

    /// Returns the maximum sort key in the currently resident block.
    fn current_block_max_key(&self) -> arrow::row::Row<'_> {
        match self {
            Self::Spill(c) => c.current_block_max_key(),
            Self::Vortex(c) => c.current_block_max_key(),
        }
    }

    /// Ensures row-level keys are converted for the resident block.
    fn ensure_keys(&mut self, spec: &SortKeySpec) -> Result<(), BulkIngestError> {
        match self {
            Self::Spill(c) => c.ensure_keys(spec),
            Self::Vortex(_) => Ok(()),
        }
    }

    /// Returns the sort key at `row` inside the resident block.
    fn key_at(&self, row: usize) -> arrow::row::Row<'_> {
        match self {
            Self::Spill(c) => c.key_at(row),
            Self::Vortex(c) => c.key_at(row),
        }
    }

    /// Returns the current row index within the resident block.
    const fn row_idx(&self) -> usize {
        match self {
            Self::Spill(c) => c.row_idx,
            Self::Vortex(c) => c.row_idx,
        }
    }

    /// Updates the current row index within the resident block.
    fn set_row_idx(&mut self, idx: usize) {
        match self {
            Self::Spill(c) => c.row_idx = idx,
            Self::Vortex(c) => c.row_idx = idx,
        }
    }

    /// Returns the exclusive end row index of the resident block.
    const fn current_batch_end(&self) -> usize {
        match self {
            Self::Spill(c) => c.current_batch_end,
            Self::Vortex(c) => c.current_batch_end,
        }
    }

    /// Returns the active merge-window batch index, if registered.
    const fn window_batch_idx(&self) -> Option<usize> {
        match self {
            Self::Spill(c) => c.window_batch_idx,
            Self::Vortex(c) => c.window_batch_idx,
        }
    }

    /// Updates the active merge-window batch index.
    fn set_window_batch_idx(&mut self, idx: Option<usize>) {
        match self {
            Self::Spill(c) => c.window_batch_idx = idx,
            Self::Vortex(c) => c.window_batch_idx = idx,
        }
    }

    /// Clones the resident governed batch paired with its backing bytes.
    fn clone_current_batch(&self) -> (RecordBatch, usize) {
        match self {
            Self::Spill(c) => c.clone_current_batch(),
            Self::Vortex(c) => c.clone_current_batch(),
        }
    }

    /// Moves ownership of the resident governed batch out for zero-copy emit.
    fn take_current_batch(&mut self) -> (RecordBatch, usize) {
        match self {
            Self::Spill(c) => c.take_current_batch(),
            Self::Vortex(c) => c.take_current_batch(),
        }
    }

    /// Advances the cursor to the next available row.
    fn advance(
        &mut self,
        spec: &SortKeySpec,
        cancel: &AtomicBool,
    ) -> Result<bool, BulkIngestError> {
        match self {
            Self::Spill(c) => c.advance(
                spec,
                cancel,
                #[cfg(test)]
                None,
            ),
            Self::Vortex(c) => c.advance(spec, cancel),
        }
    }
}

/// Binary min-heap of active [`OverlapCursor`] indices ordered by
/// `(current_key, slot)`.
struct OverlapCursorMinHeap {
    /// Binary min-heap storing indices into the active `cursors` slice.
    slots: Vec<usize>,
}

impl OverlapCursorMinHeap {
    /// Constructs an empty [`OverlapCursorMinHeap`].
    const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    /// Returns the smallest active slot index without removing it.
    fn peek(&self) -> Option<usize> {
        self.slots.first().copied()
    }

    /// Inserts `slot` into the heap and restores the min-heap invariant.
    fn push(&mut self, slot: usize, cursors: &[Option<OverlapCursor>]) {
        let mut idx = self.slots.len();
        self.slots.push(slot);
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if Self::is_less(self.slots[idx], self.slots[parent], cursors) {
                self.slots.swap(idx, parent);
                idx = parent;
            } else {
                break;
            }
        }
    }

    /// Removes and returns the smallest active slot index.
    fn pop(&mut self, cursors: &[Option<OverlapCursor>]) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        let min_slot = self.slots.swap_remove(0);
        let len = self.slots.len();
        let mut idx = 0_usize;
        loop {
            let left = 2 * idx + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let smallest =
                if right < len && Self::is_less(self.slots[right], self.slots[left], cursors) {
                    right
                } else {
                    left
                };
            if Self::is_less(self.slots[smallest], self.slots[idx], cursors) {
                self.slots.swap(idx, smallest);
                idx = smallest;
            } else {
                break;
            }
        }
        Some(min_slot)
    }

    /// Compares two live cursor slots by `(current_key, slot)`.
    fn is_less(a: usize, b: usize, cursors: &[Option<OverlapCursor>]) -> bool {
        let key_a = cursors[a]
            .as_ref()
            .expect("overlap heap slot refers to live cursor")
            .current_key();
        let key_b = cursors[b]
            .as_ref()
            .expect("overlap heap slot refers to live cursor")
            .current_key();
        match key_a.cmp(&key_b) {
            Ordering::Less => true,
            Ordering::Greater => false,
            Ordering::Equal => a < b,
        }
    }
}

/// Opens one [`OverlapMergeInput`] into a live [`OverlapCursor`] under
/// `memory_pool` governance.
fn open_overlap_cursor(
    input: OverlapMergeInput,
    schema: &SchemaRef,
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: &AtomicBool,
) -> Result<OverlapCursor, BulkIngestError> {
    match input {
        OverlapMergeInput::Spill(run) => {
            let reader_reservation = reserve_pool_bytes(
                memory_pool,
                "bifrost-bulk-merge-reader-init",
                run.reader_init_bytes,
            )?;
            let file = File::open(&run.path).map_err(|error| BulkIngestError::Internal {
                detail: format!("open spill run {}: {error}", run.path.display()),
            })?;
            let buffered_reader = BufReader::with_capacity(run.reader_buf_bytes, file);
            let reader = IpcFileReader::try_new(buffered_reader, None).map_err(|error| {
                BulkIngestError::Internal {
                    detail: format!("read spill run IPC header: {error}"),
                }
            })?;
            let matching_blocks: Vec<usize> = run.blocks.iter().map(|b| b.block_idx).collect();
            let full_shard = KeyRangeShard { lo: None, hi: None };
            Ok(OverlapCursor::Spill(Box::new(BlockRunCursor::new(
                reader,
                reader_reservation,
                run,
                matching_blocks,
                full_shard,
                Arc::clone(memory_pool),
            ))))
        }
        OverlapMergeInput::Vortex(vortex_input) => {
            Ok(OverlapCursor::Vortex(Box::new(VortexRunCursor::open(
                vortex_input,
                Arc::clone(schema),
                Arc::clone(memory_pool),
                cancel,
            )?)))
        }
    }
}

/// Executes a bounded-memory k-way merge across an overlapping component of
/// [`OverlapMergeInput`]s (provisional Vortex files and/or spilled runs),
/// reducing excess interval overlap depth into intermediate runs whenever
/// needed so simultaneous open cursors strictly respect `merge_residency_bytes`,
/// and streaming `65,536`-row sorted [`ReservedBatch`]es to `emit`.
///
/// # Errors
///
/// Returns [`BulkIngestError::ShuttingDown`] when `cancel` is signalled,
/// [`BulkIngestError::CapacityExceeded`] when `merge_residency_bytes` or
/// `memory_pool` cannot fit the minimum required concurrent cursors, or
/// [`BulkIngestError::Internal`] on Vortex/IPC read, merge, or `emit` failure.
pub(crate) fn merge_overlap_inputs(
    mut inputs: Vec<OverlapMergeInput>,
    spec: &SortKeySpec,
    schema: &SchemaRef,
    memory_pool: &Arc<dyn MemoryPool>,
    merge_residency_bytes: usize,
    cancel: &AtomicBool,
    emit: impl FnMut(ReservedBatch) -> Result<(), BulkIngestError>,
) -> Result<(), BulkIngestError> {
    if inputs.is_empty() {
        return Ok(());
    }
    if cancel.load(AtomicOrdering::Acquire) {
        return Err(BulkIngestError::ShuttingDown);
    }

    loop {
        let max_depth = interval_overlap_depth_inputs(&inputs);
        let mut max_cursor_bytes = 1_usize;
        let mut max_block_bytes = 1_usize;
        for input in &inputs {
            max_block_bytes = max_block_bytes.max(input.block_bytes());
            max_cursor_bytes = max_cursor_bytes.max(input.cursor_memory_bytes());
        }
        let cursor_budget = merge_residency_bytes.saturating_sub(max_block_bytes);
        let max_fan_in = cursor_budget / max_cursor_bytes.max(1);
        if max_fan_in == 0 || (max_depth > 1 && max_fan_in < 2) {
            return Err(BulkIngestError::CapacityExceeded {
                detail: format!(
                    "overlap repair residency budget ({merge_residency_bytes} bytes) cannot fit required concurrent cursors (depth={max_depth}, max_fan_in={max_fan_in})"
                ),
            });
        }
        if max_depth <= max_fan_in || inputs.len() <= 1 {
            break;
        }

        inputs.sort_unstable_by(|a, b| {
            a.min_key()
                .cmp(b.min_key())
                .then_with(|| a.max_key().cmp(b.max_key()))
        });
        let mut reduced = Vec::new();
        while !inputs.is_empty() {
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            let take_len = inputs.len().min(max_fan_in);
            let chunk: Vec<OverlapMergeInput> = inputs.drain(..take_len).collect();
            if chunk.len() == 1 {
                reduced.extend(chunk);
                continue;
            }
            let merged = write_block_indexed_run(spec, schema, memory_pool, |write_block| {
                merge_overlap_inputs_direct(chunk, spec, schema, memory_pool, cancel, |reserved| {
                    let batch = &reserved.batch;
                    let total_rows = batch.num_rows();
                    let total_bytes = batch_buffer_bytes(batch);
                    let mut offset = 0;
                    while offset < total_rows {
                        let len = SPILL_BLOCK_ROWS.min(total_rows - offset);
                        let est_bytes = total_bytes
                            .saturating_mul(len)
                            .div_ceil(total_rows.max(1))
                            .max(1);
                        write_block(batch.slice(offset, len), est_bytes)?;
                        offset += len;
                    }
                    Ok(())
                })
            })?;
            if let Some(run) = merged {
                reduced.push(OverlapMergeInput::Spill(Arc::new(run)));
            }
        }
        inputs = reduced;
    }

    merge_overlap_inputs_direct(inputs, spec, schema, memory_pool, cancel, emit)
}

/// Lazily activates `inputs` sorted by `min_key` along the merge frontier and
/// runs an exact k-way merge emitting `65,536`-row sorted [`ReservedBatch`]es
/// to `emit`.
fn merge_overlap_inputs_direct(
    mut inputs: Vec<OverlapMergeInput>,
    spec: &SortKeySpec,
    schema: &SchemaRef,
    memory_pool: &Arc<dyn MemoryPool>,
    cancel: &AtomicBool,
    mut emit: impl FnMut(ReservedBatch) -> Result<(), BulkIngestError>,
) -> Result<(), BulkIngestError> {
    if cancel.load(AtomicOrdering::Acquire) {
        return Err(BulkIngestError::ShuttingDown);
    }

    inputs.sort_unstable_by(|a, b| {
        a.min_key()
            .cmp(b.min_key())
            .then_with(|| a.max_key().cmp(b.max_key()))
    });
    let mut pending = std::collections::VecDeque::from(inputs);

    let mut cursors: Vec<Option<OverlapCursor>> = Vec::new();
    let mut free_slots: Vec<usize> = Vec::new();
    let mut heap = OverlapCursorMinHeap::new();

    let mut window_batches: Vec<(RecordBatch, usize)> = Vec::new();
    let mut window_row_counts: Vec<usize> = Vec::new();
    let mut indices: Vec<(usize, usize)> = Vec::with_capacity(MERGE_EMIT_ROWS);
    let mut contiguous_slices: Option<Vec<(usize, usize, usize)>> = Some(Vec::new());

    loop {
        if cancel.load(AtomicOrdering::Acquire) {
            return Err(BulkIngestError::ShuttingDown);
        }

        while let Some(front) = pending.front() {
            let due = heap.peek().is_none_or(|top_idx| {
                let top_key = cursors[top_idx]
                    .as_ref()
                    .expect("overlap heap slot refers to live cursor")
                    .current_key();
                front.min_key().row() <= top_key
            });
            if !due {
                break;
            }
            if cancel.load(AtomicOrdering::Acquire) {
                return Err(BulkIngestError::ShuttingDown);
            }
            let next_input = pending
                .pop_front()
                .expect("front checked immediately above");
            let mut cursor = open_overlap_cursor(next_input, schema, memory_pool, cancel)?;
            if cursor.advance(spec, cancel)? {
                let slot = if let Some(free) = free_slots.pop() {
                    cursors[free] = Some(cursor);
                    free
                } else {
                    let s = cursors.len();
                    cursors.push(Some(cursor));
                    s
                };
                heap.push(slot, &cursors);
            }
        }

        let Some(run_idx) = heap.pop(&cursors) else {
            break;
        };

        let whole_block_clear = {
            let cursor = cursors[run_idx]
                .as_ref()
                .expect("overlap heap slot refers to live cursor");
            let max_key = cursor.current_block_max_key();
            let heap_clear = heap.peek().is_none_or(|top_idx| {
                let top_key = cursors[top_idx]
                    .as_ref()
                    .expect("overlap heap slot refers to live cursor")
                    .current_key();
                max_key <= top_key
            });
            let pend_clear = pending
                .front()
                .is_none_or(|pend| max_key <= pend.min_key().row());
            heap_clear && pend_clear
        };

        if whole_block_clear && indices.is_empty() {
            let cursor = cursors[run_idx]
                .as_mut()
                .expect("overlap heap slot refers to live cursor");
            let start_row = cursor.row_idx();
            let batch_end = cursor.current_batch_end();
            let len = batch_end.saturating_sub(start_row);
            if len > 0 && len <= MERGE_EMIT_ROWS {
                let (batch, backing_bytes) = cursor.take_current_batch();
                let slice = if start_row == 0 && batch_end == batch.num_rows() {
                    batch
                } else {
                    batch.slice(start_row, len)
                };
                emit(ReservedBatch::from_already_governed(slice, backing_bytes))?;
                if cursor.advance(spec, cancel)? {
                    heap.push(run_idx, &cursors);
                } else {
                    cursors[run_idx] = None;
                    free_slots.push(run_idx);
                }
                continue;
            }
        }

        if !whole_block_clear {
            cursors[run_idx]
                .as_mut()
                .expect("overlap heap slot refers to live cursor")
                .ensure_keys(spec)?;
        }

        let (start_row, end_row) = {
            let cursor = cursors[run_idx]
                .as_ref()
                .expect("overlap heap slot refers to live cursor");
            let start_row = cursor.row_idx();
            let batch_end = cursor.current_batch_end();
            let max_end = batch_end.min(start_row + (MERGE_EMIT_ROWS - indices.len()));

            if whole_block_clear {
                (start_row, max_end)
            } else {
                let stop_key = match (heap.peek(), pending.front()) {
                    (Some(top_idx), Some(pend)) => {
                        let top_key = cursors[top_idx]
                            .as_ref()
                            .expect("overlap heap slot refers to live cursor")
                            .current_key();
                        let pend_key = pend.min_key().row();
                        if top_key <= pend_key {
                            Some(top_key)
                        } else {
                            Some(pend_key)
                        }
                    }
                    (Some(top_idx), None) => Some(
                        cursors[top_idx]
                            .as_ref()
                            .expect("overlap heap slot refers to live cursor")
                            .current_key(),
                    ),
                    (None, Some(pend)) => Some(pend.min_key().row()),
                    (None, None) => None,
                };

                let mut end_row = start_row + 1;
                if let Some(bound) = stop_key {
                    while end_row < max_end && cursor.key_at(end_row) <= bound {
                        end_row += 1;
                    }
                } else {
                    end_row = max_end;
                }
                (start_row, end_row)
            }
        };

        let cursor = cursors[run_idx]
            .as_mut()
            .expect("overlap heap slot refers to live cursor");
        let batch_idx = if let Some(idx) = cursor.window_batch_idx() {
            idx
        } else {
            let idx = window_batches.len();
            window_batches.push(cursor.clone_current_batch());
            window_row_counts.push(0);
            cursor.set_window_batch_idx(Some(idx));
            idx
        };

        if let Some(slices) = contiguous_slices.as_mut() {
            if let Some((prev_batch, _prev_start, prev_end)) = slices.last_mut()
                && *prev_batch == batch_idx
                && *prev_end == start_row
            {
                *prev_end = end_row;
            } else if slices.len() < MAX_CONCAT_CONTIGUOUS_SLICES {
                slices.push((batch_idx, start_row, end_row));
            } else {
                contiguous_slices = None;
            }
        }

        window_row_counts[batch_idx] =
            window_row_counts[batch_idx].saturating_add(end_row - start_row);
        for row in start_row..end_row {
            indices.push((batch_idx, row));
        }

        cursor.set_row_idx(end_row);
        if cursor.advance(spec, cancel)? {
            heap.push(run_idx, &cursors);
        } else {
            cursors[run_idx] = None;
            free_slots.push(run_idx);
        }

        if indices.len() >= MERGE_EMIT_ROWS {
            let emitted = flush_interleaved_window(
                &mut window_batches,
                &mut window_row_counts,
                &mut indices,
                contiguous_slices.take(),
                memory_pool,
                #[cfg(test)]
                None,
            )?;
            contiguous_slices = Some(Vec::new());
            for c in cursors.iter_mut().flatten() {
                c.set_window_batch_idx(None);
            }
            emit(emitted)?;
        }
    }

    if !indices.is_empty() {
        let emitted = flush_interleaved_window(
            &mut window_batches,
            &mut window_row_counts,
            &mut indices,
            contiguous_slices.take(),
            memory_pool,
            #[cfg(test)]
            None,
        )?;
        emit(emitted)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int32Array, Int64Array};
    use arrow::datatypes::{DataType, Field, Schema};

    use super::*;
    use crate::resources::bounded_memory_pool;

    fn test_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("counter_id", DataType::Int32, false),
            Field::new("event_time", DataType::Int64, false),
        ]))
    }

    fn test_sort_keys() -> Vec<LayoutSortKey> {
        vec![
            LayoutSortKey {
                column: "counter_id".to_owned(),
                direction: SortDirection::Asc,
                null_order: NullOrder::Last,
            },
            LayoutSortKey {
                column: "event_time".to_owned(),
                direction: SortDirection::Asc,
                null_order: NullOrder::Last,
            },
        ]
    }

    fn make_batch(counter_ids: &[i32], event_times: &[i64]) -> RecordBatch {
        RecordBatch::try_new(
            test_schema(),
            vec![
                Arc::new(Int32Array::from(counter_ids.to_vec())),
                Arc::new(Int64Array::from(event_times.to_vec())),
            ],
        )
        .expect("valid test batch")
    }

    fn make_reserved(
        counter_ids: &[i32],
        event_times: &[i64],
        pool: &Arc<dyn MemoryPool>,
    ) -> ReservedBatch {
        ReservedBatch::try_new(make_batch(counter_ids, event_times), pool, "test-batch")
            .expect("reserve test batch")
    }

    #[test]
    fn already_sorted_small_load_stays_in_memory_without_spilling() {
        let pool = bounded_memory_pool(4 << 20);
        let schema = test_schema();
        let spec = SortKeySpec::try_new("test.hits", &schema, &test_sort_keys()).expect("spec");
        let mut buf = PartitionSortBuffer::new(spec, schema, Arc::clone(&pool), 1 << 20);

        buf.push(make_reserved(&[1, 1, 2], &[10, 20, 5], &pool))
            .expect("push 1");
        buf.push(make_reserved(&[2, 3, 4], &[15, 1, 9], &pool))
            .expect("push 2");
        assert!(buf.spilled_runs.is_empty());
        assert!(
            pool.reserved() > 0,
            "buffered batches must keep their MemoryReservation alive until drained"
        );

        let cancel = AtomicBool::new(false);
        let PartitionFinishPlan::Direct {
            batches: emitted, ..
        } = buf.into_finish_plan(4, &cancel).expect("plan")
        else {
            panic!("expected in-memory Direct plan");
        };
        assert!(
            pool.reserved() > 0,
            "Direct finish plan must retain reservations until caller drops batches"
        );

        let pairs: Vec<(i32, i64)> = emitted
            .iter()
            .flat_map(|rb| {
                let b = &rb.batch;
                let c = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .expect("i32");
                let t = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("i64");
                (0..b.num_rows())
                    .map(|i| (c.value(i), t.value(i)))
                    .collect::<Vec<_>>()
            })
            .collect();
        drop(emitted);
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after Direct batches drop"
        );
        assert_eq!(
            pairs,
            vec![(1, 10), (1, 20), (2, 5), (2, 15), (3, 1), (4, 9)]
        );
    }

    #[test]
    fn unsorted_multi_run_residency_plan_produces_strictly_disjoint_sorted_shards() {
        let pool = bounded_memory_pool(16 << 20);
        let schema = test_schema();
        let spec = SortKeySpec::try_new("test.hits", &schema, &test_sort_keys()).expect("spec");
        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 1 << 20)
                .with_merge_residency_bytes(1024 * 1024);

        let mut expected = Vec::new();
        for run in 0..6_i32 {
            let mut cids = Vec::with_capacity(4_000);
            let mut times = Vec::with_capacity(4_000);
            for i in 0..4_000_i32 {
                let cid = (i * 37 + run * 13) % 500;
                let ts = i64::from((i * 19 + run * 7) % 10_000);
                cids.push(cid);
                times.push(ts);
                expected.push((cid, ts));
            }
            let batch = make_batch(&cids, &times);
            let sorted = buf
                .spec
                .sort_batch_reserved(&batch, &pool)
                .expect("sort batch");
            buf.spill_sorted_batch(&sorted.batch).expect("spill run");
            drop(sorted);
        }
        expected.sort_unstable();
        let expected_run_key_bytes: usize = buf
            .spilled_runs
            .iter()
            .map(|run| {
                let endpoints = run.min_key.as_ref().len() + run.max_key.as_ref().len();
                let blocks: usize = run
                    .blocks
                    .iter()
                    .map(|b| b.min_key.as_ref().len() + b.max_key.as_ref().len())
                    .sum();
                endpoints + blocks
            })
            .sum();
        assert_eq!(
            pool.reserved(),
            expected_run_key_bytes,
            "spilled runs must release batch reservations while keeping retained key index bytes charged"
        );

        let cancel = AtomicBool::new(false);
        let PartitionFinishPlan::ParallelDisjoint {
            spec,
            schema,
            runs,
            shards,
            ..
        } = buf.into_finish_plan(4, &cancel).expect("finish plan")
        else {
            panic!("expected ParallelDisjoint plan");
        };
        assert!(!shards.is_empty());

        let mut actual = Vec::new();
        let mut prev_shard_max: Option<(i32, i64)> = None;
        for shard in &shards {
            let mut shard_rows = Vec::new();
            merge_key_range(&runs, shard, &spec, &schema, &pool, &cancel, |reserved| {
                let batch = &reserved.batch;
                let c = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .expect("i32");
                let t = batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("i64");
                for i in 0..batch.num_rows() {
                    shard_rows.push((c.value(i), t.value(i)));
                }
                Ok(())
            })
            .expect("merge shard");
            if let Some(first) = shard_rows.first().copied()
                && let Some(prev_max) = prev_shard_max
            {
                assert!(
                    prev_max < first,
                    "shards must be strictly disjoint: {prev_max:?} < {first:?}"
                );
            }
            if let Some(last) = shard_rows.last().copied() {
                prev_shard_max = Some(last);
            }
            actual.extend(shard_rows);
        }

        assert_eq!(actual, expected);
        drop(runs);
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after spill/merge completion and run drop"
        );
    }

    #[test]
    fn disjoint_depth_one_runs_keep_at_most_one_cursor_open() {
        let pool = bounded_memory_pool(16 << 20);
        let schema = test_schema();
        let spec = SortKeySpec::try_new("test.hits", &schema, &test_sort_keys()).expect("spec");
        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 1 << 20);

        // Spill 8 strictly disjoint sorted runs (depth = 1) in reverse order so
        // frontier sorting + lazy activation are both exercised.
        let mut expected = Vec::new();
        for run_idx in (0..8_i32).rev() {
            let base = run_idx * 1_000;
            let cids: Vec<i32> = (0..500_i32).map(|i| base + i).collect();
            let times: Vec<i64> = (0..500_i64).collect();
            for (&c, &t) in cids.iter().zip(&times) {
                expected.push((c, t));
            }
            let batch = make_batch(&cids, &times);
            buf.spill_sorted_batch(&batch).expect("spill disjoint run");
        }
        expected.sort_unstable();

        let plan = ResidencyPlan::compute(&buf.spilled_runs, 256 * 1024, 4);
        assert_eq!(plan.max_interval_depth, 1);

        let full_shard = KeyRangeShard { lo: None, hi: None };
        let cancel = AtomicBool::new(false);
        let peak_open = AtomicUsize::new(0);
        let mut actual = Vec::new();
        let ctx = MergeRangeContext {
            runs: &buf.spilled_runs,
            shard: &full_shard,
            spec: &buf.spec,
            memory_pool: &pool,
            cancel: &cancel,
            peak_open_cursors: Some(&peak_open),
            test_stats: None,
        };
        merge_key_range_with_stats(&ctx, |reserved| {
            let batch = &reserved.batch;
            let c = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .expect("i32");
            let t = batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            for i in 0..batch.num_rows() {
                actual.push((c.value(i), t.value(i)));
            }
            Ok(())
        })
        .expect("lazy frontier merge succeeds");

        assert_eq!(actual, expected);
        assert_eq!(
            peak_open.load(AtomicOrdering::Acquire),
            1,
            "disjoint depth-1 runs inside one shard must keep at most 1 open BlockRunCursor at a time"
        );
        drop(buf);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn residency_plan_respects_budget_and_oom_paths_release_all_reservations() {
        let schema = test_schema();

        // 1. Overlapping runs whose 2 blocks exceed merge_residency_bytes must
        //    NOT force max_fan_in >= 2; into_finish_plan returns CapacityExceeded
        //    and leaves pool.reserved() == 0.
        let pool = bounded_memory_pool(16 << 20);
        let spec = SortKeySpec::try_new("test.hits", &schema, &test_sort_keys()).expect("spec");
        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 1 << 20)
                .with_merge_residency_bytes(8 * 1024);
        for run in 0..2_i32 {
            let cids: Vec<i32> = (0..2_000_i32).map(|i| i + run).collect();
            let times: Vec<i64> = (0..2_000_i64).collect();
            let batch = make_batch(&cids, &times);
            buf.spill_sorted_batch(&batch)
                .expect("spill overlapping run");
        }
        let plan = ResidencyPlan::compute(&buf.spilled_runs, 8 * 1024, 4);
        assert_eq!(plan.max_interval_depth, 2);
        assert!(
            plan.max_fan_in < 2,
            "max_fan_in must not be forced >= 2 when 2 blocks exceed budget; got {}",
            plan.max_fan_in
        );
        let cancel = AtomicBool::new(false);
        let err = buf
            .into_finish_plan(4, &cancel)
            .err()
            .expect("must fail over budget");
        assert!(
            matches!(err, BulkIngestError::CapacityExceeded { .. }),
            "expected CapacityExceeded, got {err:?}"
        );
        assert_eq!(pool.reserved(), 0);

        // 2. Tight memory pool failing during unsorted push / sort workspace
        //    reservation must return CapacityExceeded and release all bytes.
        let tiny_pool = bounded_memory_pool(16 * 1024);
        let spec = SortKeySpec::try_new("test.hits", &schema, &test_sort_keys()).expect("spec");
        let mut tiny_buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&tiny_pool), 1 << 20);
        let unsorted_cids: Vec<i32> = (0..1_000_i32).rev().collect();
        let unsorted_times: Vec<i64> = (0..1_000_i64).collect();
        let reserved = make_reserved(&unsorted_cids, &unsorted_times, &tiny_pool);
        let sort_err = tiny_buf
            .push(reserved)
            .and_then(|()| tiny_buf.into_finish_plan(4, &cancel).map(|_| ()))
            .expect_err("sort workspace must fail under tiny pool");
        assert!(matches!(sort_err, BulkIngestError::CapacityExceeded { .. }));
        assert_eq!(
            tiny_pool.reserved(),
            0,
            "pool.reserved() must return to 0 after OOM during sort"
        );
    }

    /// Skewed-string spilled runs record conservative LZ4_FRAME decoded bounds
    /// and key bounds from the serialized file, refuse merge under a too-small
    /// pool before allocation, and retain backing charges across cursor advance
    /// and emitted batch lifetimes until released.
    #[test]
    fn skewed_string_spill_bounds_refuse_before_allocation_and_retain_charges() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("sort_key", DataType::Utf8, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let sort_keys = vec![LayoutSortKey {
            column: "sort_key".to_owned(),
            direction: SortDirection::Asc,
            null_order: NullOrder::Last,
        }];
        let pool = bounded_memory_pool(16 << 20);
        let spec = SortKeySpec::try_new("test.skew", &schema, &sort_keys).expect("spec");
        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 1 << 20);

        // Two overlapping runs with highly compressible long strings so
        // LZ4_FRAME wire size is tiny while decoded size is > 512 KiB per run.
        for run_idx in 0..2_usize {
            let keys: Vec<String> = (0..128_usize)
                .map(|i| format!("k-{:04}-{run_idx}-{}", i * 2 + run_idx, "a".repeat(2048)))
                .collect();
            let payloads: Vec<String> = (0..128_usize)
                .map(|i| format!("p-{i:04}-{}", "b".repeat(2048)))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(arrow::array::StringArray::from(keys)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build skewed batch");
            buf.spill_sorted_batch(&batch).expect("spill skewed run");
        }

        // Serialized decoded bounds must reflect actual uncompressed payload +
        // key bounds (> 500 KiB), NOT compressed LZ4_FRAME wire bytes (< 20 KiB).
        for run in &buf.spilled_runs {
            assert!(
                run.reader_init_bytes >= 1024,
                "reader_init_bytes must be recorded"
            );
            assert!(
                run.max_block_bytes >= 512 * 1024,
                "max_block_bytes ({}) must reflect decoded + key bounds, not compressed size",
                run.max_block_bytes
            );
        }

        // Refusal before allocation under a tiny pool (smaller than decoded bound).
        let tiny_pool = bounded_memory_pool(64 * 1024);
        let cancel = AtomicBool::new(false);
        let full_shard = KeyRangeShard { lo: None, hi: None };
        let oom = merge_key_range(
            &buf.spilled_runs,
            &full_shard,
            &buf.spec,
            &schema,
            &tiny_pool,
            &cancel,
            |_| Ok(()),
        )
        .expect_err("tiny pool must refuse before decompressing skewed LZ4 spill block");
        assert!(matches!(oom, BulkIngestError::CapacityExceeded { .. }));
        assert_eq!(tiny_pool.reserved(), 0);

        // Normal merge retains governed charge on emitted batches until dropped.
        let mut retained = Vec::new();
        let mut peak_reserved = 0_usize;
        merge_key_range(
            &buf.spilled_runs,
            &full_shard,
            &buf.spec,
            &schema,
            &pool,
            &cancel,
            |reserved| {
                peak_reserved = peak_reserved.max(pool.reserved());
                retained.push(reserved);
                Ok(())
            },
        )
        .expect("skewed string merge succeeds");
        assert!(
            peak_reserved >= 512 * 1024,
            "peak reserved ({peak_reserved}) must cover live merge payload + key + output"
        );
        assert!(
            pool.reserved() >= 512 * 1024,
            "retained emitted batches must stay charged until dropped"
        );
        drop(retained);
        drop(buf);
        assert_eq!(pool.reserved(), 0);
    }

    /// Drives actual spill write/read, sorted rollover, and multi-partition
    /// scatter routes with skewed strings, verifying pre-allocation admission
    /// and simultaneous live reservation of outputs and scratch.
    #[test]
    fn r3_spill_admits_before_work() {
        use std::sync::Mutex;

        use datafusion::execution::memory_pool::{MemoryConsumer, MemoryLimit};
        use object_store::ObjectStore;
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;
        use wyrd_spec::auth::Attribution;
        use wyrd_spec::ids::DataTenantId;
        use wyrd_spec::request_id::RequestId;
        use wyrd_spec::vala::WYRD_INGESTED_AT;
        use wyrd_spec::vala::api::{
            NullOrderWire, PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire,
            SortDirectionWire, SortKeyWire,
        };
        use wyrd_spec::vala::ids::TableVersion;

        use super::super::writer::{BulkWriterParams, run_bulk_writer};
        use crate::catalog::PartitionScheme;
        use crate::catalog::TableDefinition;
        use crate::catalog::layout::PhysicalLayout;

        /// Recorded memory pool operation for verifying admission order and
        /// retained reservation lifetimes.
        #[derive(Debug, Clone)]
        struct PoolOp {
            /// Memory consumer label that issued the operation.
            consumer: String,
            /// Signed byte delta (`> 0` grow, `< 0` shrink).
            delta: isize,
            /// Whether the operation succeeded.
            ok: bool,
        }

        /// Instrumentation wrapper around a bounded [`MemoryPool`] that records
        /// every grow/shrink event, tracks peak reservation, and supports
        /// tightening the admission limit on the same pool instance without
        /// dropping live reservations.
        #[derive(Debug)]
        struct RecordingPool {
            /// Underlying bounded memory pool.
            inner: Arc<dyn MemoryPool>,
            /// Dynamic admission ceiling enforced before delegating `try_grow`.
            limit: AtomicUsize,
            /// Recorded reservation operations in chronological order.
            ops: Mutex<Vec<PoolOp>>,
            /// High-water mark of reserved bytes observed on this pool.
            peak: AtomicUsize,
        }

        impl RecordingPool {
            /// Creates a [`RecordingPool`] backed by a bounded pool with `limit`
            /// bytes of capacity.
            fn new(limit: usize) -> Arc<Self> {
                Arc::new(Self {
                    inner: bounded_memory_pool(limit),
                    limit: AtomicUsize::new(limit),
                    ops: Mutex::new(Vec::new()),
                    peak: AtomicUsize::new(0),
                })
            }

            /// Adjusts the admission ceiling enforced by future `try_grow` calls
            /// on this same pool while keeping all existing reservations live.
            fn set_limit(&self, new_limit: usize) {
                self.limit.store(new_limit, AtomicOrdering::Release);
            }

            /// Returns a cloned snapshot of all recorded pool operations.
            fn snapshot_ops(&self) -> Vec<PoolOp> {
                self.ops.lock().expect("ops lock").clone()
            }

            /// Drains and returns all recorded pool operations so far.
            fn take_ops(&self) -> Vec<PoolOp> {
                std::mem::take(&mut *self.ops.lock().expect("ops lock"))
            }

            /// Returns the peak reserved byte count observed on this pool.
            fn peak(&self) -> usize {
                self.peak.load(AtomicOrdering::Acquire)
            }
        }

        impl std::fmt::Display for RecordingPool {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("RecordingPool")
            }
        }

        impl MemoryPool for RecordingPool {
            fn name(&self) -> &'static str {
                "recording-pool"
            }

            fn register(&self, consumer: &MemoryConsumer) {
                self.inner.register(consumer);
            }

            fn unregister(&self, consumer: &MemoryConsumer) {
                self.inner.unregister(consumer);
            }

            fn grow(&self, reservation: &MemoryReservation, additional: usize) {
                self.inner.grow(reservation, additional);
                let after = self.inner.reserved();
                self.peak.fetch_max(after, AtomicOrdering::AcqRel);
                self.ops.lock().expect("ops lock").push(PoolOp {
                    consumer: reservation.consumer().name().to_owned(),
                    delta: isize::try_from(additional).unwrap_or(isize::MAX),
                    ok: true,
                });
            }

            fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
                self.inner.shrink(reservation, shrink);
                self.ops.lock().expect("ops lock").push(PoolOp {
                    consumer: reservation.consumer().name().to_owned(),
                    delta: -isize::try_from(shrink).unwrap_or(isize::MAX),
                    ok: true,
                });
            }

            fn try_grow(
                &self,
                reservation: &MemoryReservation,
                additional: usize,
            ) -> datafusion::error::Result<()> {
                let cap = self.limit.load(AtomicOrdering::Acquire);
                let current = self.inner.reserved();
                let res = if current.saturating_add(additional) > cap {
                    Err(datafusion::error::DataFusionError::ResourcesExhausted(
                        format!(
                            "recording pool limit {cap} exceeded (reserved={current}, additional={additional})"
                        ),
                    ))
                } else {
                    self.inner.try_grow(reservation, additional)
                };
                let after = self.inner.reserved();
                if res.is_ok() {
                    self.peak.fetch_max(after, AtomicOrdering::AcqRel);
                }
                self.ops.lock().expect("ops lock").push(PoolOp {
                    consumer: reservation.consumer().name().to_owned(),
                    delta: isize::try_from(additional).unwrap_or(isize::MAX),
                    ok: res.is_ok(),
                });
                res
            }

            fn reserved(&self) -> usize {
                self.inner.reserved()
            }

            fn memory_limit(&self) -> MemoryLimit {
                self.inner.memory_limit()
            }
        }

        let mut failures: Vec<String> = Vec::new();

        // Skewed string schema: small rows mixed with giant 64 KiB rows.
        let skew_schema = Arc::new(Schema::new(vec![
            Field::new("sort_key", DataType::Utf8, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let skew_sort_keys = vec![LayoutSortKey {
            column: "sort_key".to_owned(),
            direction: SortDirection::Asc,
            null_order: NullOrder::Last,
        }];
        let make_skew_batch = |prefix: &str, giant_rows: usize| -> RecordBatch {
            let mut keys = Vec::new();
            let mut payloads = Vec::new();
            for i in 0..giant_rows {
                keys.push(format!("{prefix}-{i:04}-{}", "k".repeat(32 * 1024)));
                payloads.push(format!("p-{i:04}-{}", "v".repeat(32 * 1024)));
            }
            for i in 0..32_usize {
                keys.push(format!("{prefix}-small-{i:04}"));
                payloads.push("tiny".to_owned());
            }
            RecordBatch::try_new(
                Arc::clone(&skew_schema),
                vec![
                    Arc::new(arrow::array::StringArray::from(keys)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("skew batch builds")
        };

        // Case 1: Spill write + bound inspection with skewed strings must reserve
        // spill writer/scratch/keys/footer/metadata alongside live input batches,
        // and refuse before spill work when headroom is insufficient.
        let batch_a = make_skew_batch("a", 8);
        let input_bytes = batch_buffer_bytes(&batch_a);
        assert!(input_bytes >= 512 * 1024);

        let normal_rec = RecordingPool::new(32 << 20);
        let normal_pool: Arc<dyn MemoryPool> = normal_rec.clone();
        let spec = SortKeySpec::try_new("test.skew", &skew_schema, &skew_sort_keys).expect("spec");
        let mut buf = PartitionSortBuffer::new(
            spec,
            Arc::clone(&skew_schema),
            Arc::clone(&normal_pool),
            1 << 20,
        );
        let rb_a = ReservedBatch::try_new(batch_a.clone(), &normal_pool, "input-a")
            .expect("reserve batch_a");
        buf.push(rb_a).expect("push batch_a");
        let _ = normal_rec.take_ops();
        buf.spill_buffered_run().expect("normal spill succeeds");
        let spill_ops = normal_rec.snapshot_ops();
        let spill_grows: Vec<&PoolOp> = spill_ops
            .iter()
            .filter(|op| op.delta > 0 && op.ok && op.consumer.contains("spill"))
            .collect();
        if spill_grows.is_empty() {
            failures.push(
                "Case 1a: spill_buffered_run performed zero memory_pool reservations for spill writer/scratch/footer/metadata"
                    .to_owned(),
            );
        }
        if !spill_ops
            .iter()
            .any(|op| op.consumer == "bifrost-bulk-spill-inspect" && op.ok)
            || !spill_ops
                .iter()
                .any(|op| op.consumer == "bifrost-bulk-spill-inspect-meta" && op.ok)
        {
            failures.push(
                "Case 1a-inspect: spill bound inspector did not reserve footer and per-block metadata"
                    .to_owned(),
            );
        }
        if normal_rec.peak() <= input_bytes {
            failures.push(format!(
                "Case 1b: spill peak ({}) did not exceed input batch bytes ({input_bytes}); scratch and live input must be charged together",
                normal_rec.peak()
            ));
        }
        let spilled_path = buf.spilled_runs[0].path.clone();
        let zero_inspect_pool = bounded_memory_pool(16);
        let inspect_err = inspect_spilled_ipc_bounds(&spilled_path, &zero_inspect_pool);
        if !matches!(inspect_err, Err(BulkIngestError::CapacityExceeded { .. })) {
            failures.push(format!(
                "Case 1b-refuse: expected CapacityExceeded from inspect_spilled_ipc_bounds on 16-byte pool, got {inspect_err:?}"
            ));
        }
        if zero_inspect_pool.reserved() != 0 {
            failures.push(format!(
                "Case 1b-refuse: zero_inspect_pool.reserved() = {} after refusal",
                zero_inspect_pool.reserved()
            ));
        }
        drop(buf);
        if normal_pool.reserved() != 0 {
            failures.push(format!(
                "Case 1c: normal_pool.reserved() = {} after spill drop",
                normal_pool.reserved()
            ));
        }

        // Tight spill pool: allows reserving the input batch + 4 KiB headroom,
        // far less than the skewed block write/inspect workspace (~512 KiB).
        let tight_limit = input_bytes + 4096;
        let tight_rec = RecordingPool::new(tight_limit);
        let tight_pool: Arc<dyn MemoryPool> = tight_rec.clone();
        let spec_tight =
            SortKeySpec::try_new("test.skew", &skew_schema, &skew_sort_keys).expect("spec");
        let mut tight_buf = PartitionSortBuffer::new(
            spec_tight,
            Arc::clone(&skew_schema),
            Arc::clone(&tight_pool),
            1 << 20,
        );
        let rb_tight = ReservedBatch::try_new(batch_a, &tight_pool, "tight-input")
            .expect("input batch fits tight limit");
        // Verify sorted order won't trigger sort workspace; push succeeds then
        // spill_buffered_run must refuse BEFORE spill scratch/body/footer/meta.
        tight_buf.buffered.push(rb_tight);
        let spill_err = tight_buf.spill_buffered_run();
        match spill_err {
            Err(BulkIngestError::CapacityExceeded { .. }) => {}
            other => {
                failures.push(format!(
                    "Case 1d: tight spill_buffered_run expected CapacityExceeded, got {other:?}"
                ));
            }
        }
        drop(tight_buf);
        if tight_pool.reserved() != 0 {
            failures.push(format!(
                "Case 1e: tight_pool.reserved() = {} after spill refusal",
                tight_pool.reserved()
            ));
        }

        // Case 1f: Multiple actual spills with long Utf8 sort keys must retain
        // charges for all copied block keys AND separately allocated run
        // endpoint aliases after source inputs drop before merge, refuse a
        // distinct input that fits only if those retained charges are omitted,
        // and return all charges to 0 on cleanup.
        let long_key_batch = |prefix: &str, rows: usize, key_len: usize| -> RecordBatch {
            let keys: Vec<String> = (0..rows)
                .map(|i| format!("{prefix}-{i:04}-{}", "k".repeat(key_len)))
                .collect();
            let payloads: Vec<String> = (0..rows).map(|i| format!("p-{i:04}")).collect();
            RecordBatch::try_new(
                Arc::clone(&skew_schema),
                vec![
                    Arc::new(arrow::array::StringArray::from(keys)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("long key batch builds")
        };
        let multi_rec = RecordingPool::new(8 << 20);
        let multi_pool: Arc<dyn MemoryPool> = multi_rec.clone();
        let multi_spec =
            SortKeySpec::try_new("test.skew", &skew_schema, &skew_sort_keys).expect("spec");
        let mut multi_buf = PartitionSortBuffer::new(
            multi_spec,
            Arc::clone(&skew_schema),
            Arc::clone(&multi_pool),
            1 << 20,
        );
        for run_idx in 0..3_usize {
            let src = long_key_batch(&format!("run{run_idx}"), 2, 64 * 1024);
            let rb = ReservedBatch::try_new(src, &multi_pool, "multi-spill-src")
                .expect("reserve multi spill input");
            multi_buf.push(rb).expect("push multi spill input");
            multi_buf
                .spill_buffered_run()
                .expect("multi spill run succeeds");
        }
        assert_eq!(multi_buf.spilled_runs.len(), 3);
        let (expected_endpoint_bytes, expected_block_key_bytes): (usize, usize) = multi_buf
            .spilled_runs
            .iter()
            .fold((0, 0), |(ep, blk), run| {
                let run_ep = run.min_key.as_ref().len() + run.max_key.as_ref().len();
                let run_blk: usize = run
                    .blocks
                    .iter()
                    .map(|b| b.min_key.as_ref().len() + b.max_key.as_ref().len())
                    .sum();
                (ep + run_ep, blk + run_blk)
            });
        let expected_retained_run_keys = expected_endpoint_bytes + expected_block_key_bytes;
        assert!(expected_endpoint_bytes > 0 && expected_block_key_bytes > 0);
        let reserved_with_live_runs = multi_pool.reserved();
        if reserved_with_live_runs < expected_retained_run_keys {
            failures.push(format!(
                "Case 1f-retained: live spilled runs must retain >= {expected_retained_run_keys} bytes \
                 (blocks={expected_block_key_bytes} + endpoint_aliases={expected_endpoint_bytes}) \
                 after source inputs drop, got {reserved_with_live_runs}"
            ));
        }
        // Distinct input whose key conversion fits ONLY if the retained run-key
        // charges are omitted, and must fail with typed CapacityExceeded before
        // conversion/allocation when those charges are accounted.
        let distinct_batch = long_key_batch("distinct", 6, 64 * 1024);
        let distinct_key_est = multi_buf
            .spec
            .estimate_converted_keys_bytes(&distinct_batch);
        let tightened_multi_limit = distinct_key_est + expected_retained_run_keys / 2;
        multi_rec.set_limit(tightened_multi_limit);
        let _ = multi_rec.take_ops();
        let distinct_res = multi_buf
            .spec
            .inspect_batch_order_reserved(&distinct_batch, &multi_pool);
        match distinct_res {
            Err(BulkIngestError::CapacityExceeded { .. }) => {
                let refused = multi_rec
                    .snapshot_ops()
                    .iter()
                    .any(|op| op.consumer == "bifrost-bulk-inspect-keys" && !op.ok);
                if !refused {
                    failures.push(
                        "Case 1f-refuse: distinct input did not record pre-conversion pool refusal"
                            .to_owned(),
                    );
                }
            }
            other => {
                failures.push(format!(
                    "Case 1f-refuse: distinct input (est={distinct_key_est}, limit={tightened_multi_limit}, \
                     expected_retained={expected_retained_run_keys}) expected CapacityExceeded, got {:?}",
                    other.map(|_| "Ok(..)")
                ));
            }
        }
        drop(multi_buf);
        if multi_pool.reserved() != 0 {
            failures.push(format!(
                "Case 1f-cleanup: multi_pool.reserved() = {} after dropping spilled runs",
                multi_pool.reserved()
            ));
        }

        // Case 1g: Spill writer must admit its retained LZ4 encoder context
        // (~512 KiB) BEFORE the first compressed block, keep that charge alive
        // after a block's scratch and input batch drop while the writer is still
        // open, refuse admission on a constrained pool that fits only the former
        // one-block scratch allowance, and return all charges to 0 on cleanup.
        let enc_spec =
            SortKeySpec::try_new("test.skew", &skew_schema, &skew_sort_keys).expect("spec");
        let enc_rec = RecordingPool::new(8 << 20);
        let enc_pool: Arc<dyn MemoryPool> = enc_rec.clone();
        let mut reserved_before_first_block = 0_usize;
        let mut reserved_after_block_and_input_drop = 0_usize;
        let enc_run = write_block_indexed_run(&enc_spec, &skew_schema, &enc_pool, |write_block| {
            reserved_before_first_block = enc_pool.reserved();
            let small_input =
                ReservedBatch::try_new(long_key_batch("enc", 2, 128), &enc_pool, "enc-small-input")
                    .expect("reserve small input");
            let est = batch_buffer_bytes(&small_input.batch);
            write_block(small_input.batch.clone(), est)?;
            drop(small_input);
            reserved_after_block_and_input_drop = enc_pool.reserved();
            Ok(())
        })
        .expect("encoder observation spill succeeds");
        if reserved_before_first_block < 512 * 1024 {
            failures.push(format!(
                "Case 1g-before: spill writer reserved only {reserved_before_first_block} bytes before \
                 first compressed block (expected >= 524288 for retained LZ4 encoder context)"
            ));
        }
        if reserved_after_block_and_input_drop < 512 * 1024 {
            failures.push(format!(
                "Case 1g-retained: spill writer retained only {reserved_after_block_and_input_drop} bytes \
                 after block scratch and input dropped while writer remained open (expected >= 524288)"
            ));
        }
        drop(enc_run);
        if enc_pool.reserved() != 0 {
            failures.push(format!(
                "Case 1g-cleanup: enc_pool.reserved() = {} after spill writer cleanup",
                enc_pool.reserved()
            ));
        }
        // Constrained pool (128 KiB) fits the former one-block scratch allowance
        // for a tiny block (~2 KiB + 4 KiB writer init) but must refuse admission
        // of the retained LZ4 encoder context before the producer runs.
        let constrained_enc_pool = bounded_memory_pool(128 * 1024);
        let mut constrained_producer_ran = false;
        let constrained_enc_err = write_block_indexed_run(
            &enc_spec,
            &skew_schema,
            &constrained_enc_pool,
            |write_block| {
                constrained_producer_ran = true;
                let tiny = long_key_batch("tiny", 2, 64);
                let est = batch_buffer_bytes(&tiny);
                write_block(tiny, est)
            },
        );
        if !matches!(
            constrained_enc_err,
            Err(BulkIngestError::CapacityExceeded { .. })
        ) {
            failures.push(format!(
                "Case 1g-constrained: 128 KiB pool expected CapacityExceeded admitting retained LZ4 encoder context, got {:?}",
                constrained_enc_err.map(|_| "Ok(..)")
            ));
        }
        if constrained_producer_ran {
            failures.push(
                "Case 1g-constrained: producer callback ran despite insufficient retained encoder capacity"
                    .to_owned(),
            );
        }
        if constrained_enc_pool.reserved() != 0 {
            failures.push(format!(
                "Case 1g-constrained: constrained_enc_pool.reserved() = {} after refusal",
                constrained_enc_pool.reserved()
            ));
        }

        // Case 2: Direct sorted rollover with skewed string sort keys must
        // reserve converted keys in memory_pool before converting them.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let roll_wire = PhysicalLayoutWire {
            time_column: None,
            partition_by: vec![PartitionFieldWire {
                column: WYRD_INGESTED_AT.to_owned(),
                transform: PartitionTransformWire::Day,
                buckets: None,
                width: None,
            }],
            sort_keys: vec![SortKeyWire {
                column: "sort_key".to_owned(),
                direction: SortDirectionWire::Asc,
                null_order: NullOrderWire::Last,
            }],
            bloom_columns: Vec::new(),
        };
        let roll_iceberg = Arc::new(
            crate::tables::iceberg_schema_for(&Schema::new(
                crate::tables::managed_columns::ensure_managed_columns(vec![
                    Field::new("sort_key", DataType::Utf8, false),
                    Field::new("payload", DataType::Utf8, false),
                ]),
            ))
            .expect("iceberg schema"),
        );
        let roll_arrow =
            iceberg::arrow::schema_to_arrow_schema(&roll_iceberg).expect("arrow schema");
        let roll_layout =
            PhysicalLayout::resolve("bifrost.datasets.r3_roll", &roll_arrow, Some(&roll_wire))
                .expect("layout");
        let roll_scheme = PartitionScheme::of_wire(&roll_wire, 0).expect("scheme");
        let roll_def = Arc::new(TableDefinition {
            table_version: TableVersion::INITIAL,
            spec_id: 0,
            sort_order_id: 1,
            schema: roll_iceberg,
            layout: roll_layout,
            partition_scheme: roll_scheme,
        });

        let roll_rec = RecordingPool::new(128 << 20);
        let roll_pool: Arc<dyn MemoryPool> = roll_rec.clone();
        let warehouse = format!("file://{}", dir.path().display());
        let roll_params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.r3_roll".to_owned(),
            table_location: format!("{warehouse}/tables/r3_roll"),
            warehouse_prefix: warehouse.clone(),
            definition: Arc::clone(&roll_def),
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&roll_pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };
        let (roll_tx, roll_rx) = mpsc::channel(4);
        // Granule 1 establishes a long-key rollover boundary (`64 KiB` Utf8),
        // Granule 2 continues that equal-key run so the copied boundary must
        // survive with its charge across the granule, and Granule 3 advances
        // past the boundary to trigger the real file roll.
        let shared_roll_key = format!("a-0000-{}", "k".repeat(64 * 1024));
        let next_roll_key = format!("b-0001-{}", "k".repeat(64 * 1024));
        let rb_r1 = ReservedBatch::try_new(
            RecordBatch::try_new(
                Arc::clone(&skew_schema),
                vec![
                    Arc::new(arrow::array::StringArray::from(vec![
                        shared_roll_key.clone(),
                        shared_roll_key.clone(),
                    ])),
                    Arc::new(arrow::array::StringArray::from(vec!["p1", "p2"])),
                ],
            )
            .expect("roll-1"),
            &roll_pool,
            "roll-1",
        )
        .expect("reserve roll-1");
        let rb_r2 = ReservedBatch::try_new(
            RecordBatch::try_new(
                Arc::clone(&skew_schema),
                vec![
                    Arc::new(arrow::array::StringArray::from(vec![
                        shared_roll_key.clone(),
                        shared_roll_key,
                    ])),
                    Arc::new(arrow::array::StringArray::from(vec!["p3", "p4"])),
                ],
            )
            .expect("roll-2"),
            &roll_pool,
            "roll-2",
        )
        .expect("reserve roll-2");
        let rb_r3 = ReservedBatch::try_new(
            RecordBatch::try_new(
                Arc::clone(&skew_schema),
                vec![
                    Arc::new(arrow::array::StringArray::from(vec![next_roll_key])),
                    Arc::new(arrow::array::StringArray::from(vec!["p5"])),
                ],
            )
            .expect("roll-3"),
            &roll_pool,
            "roll-3",
        )
        .expect("reserve roll-3");
        roll_tx.blocking_send(rb_r1).expect("send roll-1");
        roll_tx.blocking_send(rb_r2).expect("send roll-2");
        roll_tx.blocking_send(rb_r3).expect("send roll-3");
        drop(roll_tx);

        run_bulk_writer(roll_rx, roll_params).expect("rollover bulk write succeeds");
        let roll_ops = roll_rec.snapshot_ops();
        let has_rollover_key_res = roll_ops
            .iter()
            .any(|op| op.delta > 0 && op.ok && op.consumer.contains("rollover"));
        if !has_rollover_key_res {
            failures.push(
                "Case 2a: Direct sorted rollover converted keys without reserving in memory_pool (expected bifrost-bulk-rollover-keys)"
                    .to_owned(),
            );
        }
        // Observe that the copied rollover boundary stayed charged on the same
        // pool across Granule 1 -> Granule 2 (equal-key continuation) -> Granule 3
        // (strictly greater key), rather than dropping to 0 after every
        // `last_key` / `first_row_strictly_greater_than` call. With 3 granules
        // where Granule 2 continues Granule 1's key, the rollover-key balance
        // may return to 0 at most twice (when Granule 3 retires Granule 1's
        // boundary and when `write_direct_sorted_batches` finishes).
        let mut rollover_balance = 0_isize;
        let mut rollover_zero_crossings = 0_usize;
        for op in &roll_ops {
            if op.consumer == "bifrost-bulk-rollover-keys" && op.ok {
                let prev = rollover_balance;
                rollover_balance += op.delta;
                if prev > 0 && rollover_balance == 0 {
                    rollover_zero_crossings += 1;
                }
            }
        }
        if rollover_zero_crossings > 2 {
            failures.push(format!(
                "Case 2a-retained: direct ordered rollover boundary dropped its charge to 0 \
                 between granules ({rollover_zero_crossings} zero-crossings across 3 granules, expected <= 2)"
            ));
        }
        if roll_pool.reserved() != 0 {
            failures.push(format!(
                "Case 2b: roll_pool.reserved() = {} after rollover completion",
                roll_pool.reserved()
            ));
        }
        // Same-pool rollover boundary retention & refusal: extract the copied
        // boundary key on `same_roll_pool`, assert it survives with its charge
        // after the source batch drops, then tighten `same_roll_pool`'s limit so
        // the next granule's `first_row_strictly_greater_than` fits ONLY if the
        // retained boundary charge is ignored.
        let same_roll_rec = RecordingPool::new(8 << 20);
        let same_roll_pool: Arc<dyn MemoryPool> = same_roll_rec.clone();
        let roll_spec =
            SortKeySpec::try_new("test.skew", &skew_schema, &skew_sort_keys).expect("spec");
        let granule_1 = long_key_batch("a", 2, 64 * 1024);
        let boundary_row = roll_spec
            .last_key(&granule_1, &same_roll_pool)
            .expect("boundary")
            .expect("non-empty");
        drop(granule_1);
        let boundary_len = boundary_row.as_ref().len();
        assert!(boundary_len >= 64 * 1024);
        let reserved_for_boundary = same_roll_pool.reserved();
        if reserved_for_boundary < boundary_len {
            failures.push(format!(
                "Case 2c-retained: copied rollover boundary must retain >= {boundary_len} bytes \
                 on the same pool after source drops, got {reserved_for_boundary}"
            ));
        }
        let next_granule = long_key_batch("b", 1, 64 * 1024);
        let next_granule_key_est = roll_spec.estimate_converted_keys_bytes(&next_granule);
        let same_roll_limit = next_granule_key_est + boundary_len / 2;
        same_roll_rec.set_limit(same_roll_limit);
        let roll_refusal = roll_spec.first_row_strictly_greater_than(
            &next_granule,
            &boundary_row,
            &same_roll_pool,
        );
        if !matches!(roll_refusal, Err(BulkIngestError::CapacityExceeded { .. })) {
            failures.push(format!(
                "Case 2c-refuse: same-pool rollover next granule (est={next_granule_key_est}, \
                 boundary={boundary_len}, limit={same_roll_limit}) expected CapacityExceeded, got {roll_refusal:?}"
            ));
        }
        drop(boundary_row);
        if same_roll_pool.reserved() != 0 {
            failures.push(format!(
                "Case 2c-cleanup: same_roll_pool.reserved() = {} after boundary drop",
                same_roll_pool.reserved()
            ));
        }

        // Case 3: Multi-partition scatter with skewed strings must NOT drop
        // `bifrost-bulk-writer-partition` remainder while sibling outputs are
        // still live and ungoverned, and must reserve before partition output.
        let part_wire = PhysicalLayoutWire {
            time_column: None,
            partition_by: vec![
                PartitionFieldWire {
                    column: WYRD_INGESTED_AT.to_owned(),
                    transform: PartitionTransformWire::Day,
                    buckets: None,
                    width: None,
                },
                PartitionFieldWire {
                    column: "part_col".to_owned(),
                    transform: PartitionTransformWire::Identity,
                    buckets: None,
                    width: None,
                },
            ],
            sort_keys: vec![SortKeyWire {
                column: "sort_key".to_owned(),
                direction: SortDirectionWire::Asc,
                null_order: NullOrderWire::Last,
            }],
            bloom_columns: Vec::new(),
        };
        let part_iceberg = Arc::new(
            crate::tables::iceberg_schema_for(&Schema::new(
                crate::tables::managed_columns::ensure_managed_columns(vec![
                    Field::new("part_col", DataType::Utf8, false),
                    Field::new("sort_key", DataType::Utf8, false),
                    Field::new("payload", DataType::Utf8, false),
                ]),
            ))
            .expect("part iceberg schema"),
        );
        let part_arrow =
            iceberg::arrow::schema_to_arrow_schema(&part_iceberg).expect("part arrow schema");
        let part_layout =
            PhysicalLayout::resolve("bifrost.datasets.r3_part", &part_arrow, Some(&part_wire))
                .expect("part layout");
        let part_scheme = PartitionScheme::of_wire(&part_wire, 0).expect("part scheme");
        let part_def = Arc::new(TableDefinition {
            table_version: TableVersion::INITIAL,
            spec_id: 0,
            sort_order_id: 1,
            schema: part_iceberg,
            layout: part_layout,
            partition_scheme: part_scheme,
        });
        let part_user_schema = Arc::new(Schema::new(vec![
            Field::new("part_col", DataType::Utf8, false),
            Field::new("sort_key", DataType::Utf8, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let mut p_cols = Vec::new();
        let mut s_cols = Vec::new();
        let mut v_cols = Vec::new();
        for p in ["p0", "p1", "p2"] {
            for i in 0..4_usize {
                p_cols.push(p.to_owned());
                s_cols.push(format!("{p}-{i:02}"));
                v_cols.push(format!("val-{p}-{i:02}-{}", "x".repeat(32 * 1024)));
            }
        }
        let part_batch = RecordBatch::try_new(
            part_user_schema,
            vec![
                Arc::new(arrow::array::StringArray::from(p_cols)),
                Arc::new(arrow::array::StringArray::from(s_cols)),
                Arc::new(arrow::array::StringArray::from(v_cols)),
            ],
        )
        .expect("part batch");

        let part_rec = RecordingPool::new(128 << 20);
        let part_pool: Arc<dyn MemoryPool> = part_rec.clone();
        let part_params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.r3_part".to_owned(),
            table_location: format!("{warehouse}/tables/r3_part"),
            warehouse_prefix: warehouse.clone(),
            definition: Arc::clone(&part_def),
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1 << 20,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&part_pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };
        let (part_tx, part_rx) = mpsc::channel(2);
        let rb_part = ReservedBatch::try_new(part_batch, &part_pool, "part-input")
            .expect("reserve part input");
        part_tx.blocking_send(rb_part).expect("send part batch");
        drop(part_tx);
        run_bulk_writer(part_rx, part_params).expect("partition scatter bulk write succeeds");

        let part_ops = part_rec.snapshot_ops();
        // Look at the sequence around `bifrost-bulk-writer-partition` shrink/drop:
        // On R2 baseline, `bifrost-bulk-writer-partition` drops its remainder
        // right after governing slice 0, and subsequent siblings then grow a
        // fresh `bifrost-bulk-writer-slice` reservation from 0.
        if let Some(first_part_shrink_idx) = part_ops
            .iter()
            .position(|op| op.consumer == "bifrost-bulk-writer-partition" && op.delta < 0)
        {
            let slice_grows_after_shrink = part_ops[first_part_shrink_idx + 1..]
                .iter()
                .filter(|op| op.consumer == "bifrost-bulk-writer-slice" && op.delta > 0)
                .count();
            if slice_grows_after_shrink > 0 {
                failures.push(format!(
                    "Case 3a: partition scatter released bifrost-bulk-writer-partition balance while {slice_grows_after_shrink} sibling slice(s) remained to be governed"
                ));
            }
        }
        if part_pool.reserved() != 0 {
            failures.push(format!(
                "Case 3b: part_pool.reserved() = {} after partition scatter completion",
                part_pool.reserved()
            ));
        }

        // Tight partition-scatter refusal BEFORE `take` allocates sibling outputs:
        // pool fits the input batch + transform/stamping + `groups` index scratch,
        // but NOT the multi-partition `take` output workspace.
        let part_input_bytes = batch_buffer_bytes(
            &RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new("part_col", DataType::Utf8, false),
                    Field::new("sort_key", DataType::Utf8, false),
                    Field::new("payload", DataType::Utf8, false),
                ])),
                vec![
                    Arc::new(arrow::array::StringArray::from(vec![
                        "p0", "p1", "p2", "p3",
                    ])),
                    Arc::new(arrow::array::StringArray::from(vec![
                        "s0", "s1", "s2", "s3",
                    ])),
                    Arc::new(arrow::array::StringArray::from(vec![
                        "v".repeat(64 * 1024),
                        "v".repeat(64 * 1024),
                        "v".repeat(64 * 1024),
                        "v".repeat(64 * 1024),
                    ])),
                ],
            )
            .expect("tight part template"),
        );
        let tight_part_rec = RecordingPool::new(part_input_bytes * 2 + 2048);
        let tight_part_pool: Arc<dyn MemoryPool> = tight_part_rec.clone();
        let tight_part_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("part_col", DataType::Utf8, false),
                Field::new("sort_key", DataType::Utf8, false),
                Field::new("payload", DataType::Utf8, false),
            ])),
            vec![
                Arc::new(arrow::array::StringArray::from(vec![
                    "p0", "p1", "p2", "p3",
                ])),
                Arc::new(arrow::array::StringArray::from(vec![
                    "s0", "s1", "s2", "s3",
                ])),
                Arc::new(arrow::array::StringArray::from(vec![
                    "v".repeat(64 * 1024),
                    "v".repeat(64 * 1024),
                    "v".repeat(64 * 1024),
                    "v".repeat(64 * 1024),
                ])),
            ],
        )
        .expect("tight part batch");
        let tight_part_params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.r3_part_tight".to_owned(),
            table_location: format!("{warehouse}/tables/r3_part_tight"),
            warehouse_prefix: warehouse,
            definition: Arc::clone(&part_def),
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1 << 20,
            max_open_partitions: 8,
            objects: store,
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&tight_part_pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };
        let (tight_tx, tight_rx) = mpsc::channel(2);
        let rb_tight_part = ReservedBatch::try_new(tight_part_batch, &tight_part_pool, "tight-p")
            .expect("reserve tight part input");
        tight_tx.blocking_send(rb_tight_part).expect("send");
        drop(tight_tx);
        let tight_part_err = run_bulk_writer(tight_rx, tight_part_params);
        if !matches!(
            tight_part_err,
            Err(BulkIngestError::CapacityExceeded { .. })
        ) {
            failures.push(format!(
                "Case 3c: tight partition scatter expected CapacityExceeded, got {tight_part_err:?}"
            ));
        }
        let refused_partition_grow = tight_part_rec
            .snapshot_ops()
            .iter()
            .any(|op| op.consumer == "bifrost-bulk-writer-partition" && !op.ok);
        if !refused_partition_grow {
            failures.push(
                "Case 3c: tight partition scatter did not refuse at bifrost-bulk-writer-partition before sibling allocation"
                    .to_owned(),
            );
        }
        if tight_part_pool.reserved() != 0 {
            failures.push(format!(
                "Case 3c: tight_part_pool.reserved() = {} after refusal",
                tight_part_pool.reserved()
            ));
        }

        assert!(
            failures.is_empty(),
            "r3_spill_admits_before_work failures:\n{}",
            failures.join("\n")
        );
    }

    /// Verifies that [`scaled_sort_budgets`] and
    /// [`PartitionSortBuffer::for_memory_pool`] scale proportionally with
    /// `MemoryLimit::Finite` (with no arbitrary upper ceiling on 32 GiB /
    /// 64 GiB pods), never exceed `limit` on tight pools, fall back to
    /// defaults on unbounded pools, and leave explicit constructors
    /// deterministic.
    #[test]
    fn scaled_sort_budgets_scales_proportionally_from_finite_memory_pool() {
        let pool_31g = bounded_memory_pool(31_usize << 30);
        let (buf_31g, merge_31g) = scaled_sort_budgets(&pool_31g);
        assert_eq!(buf_31g, (31_usize << 30) / 16);
        assert_eq!(merge_31g, (31_usize << 30) / 4);

        let pool_63g = bounded_memory_pool(63_usize << 30);
        let (buf_63g, merge_63g) = scaled_sort_budgets(&pool_63g);
        assert_eq!(buf_63g, (63_usize << 30) / 16);
        assert_eq!(merge_63g, (63_usize << 30) / 4);
        assert!(
            buf_63g > (1_usize << 30),
            "must not cap sort buffer at 1 GiB"
        );
        assert!(
            merge_63g > (4_usize << 30),
            "must not cap merge residency at 4 GiB"
        );

        let tight_pool = bounded_memory_pool(16 << 20);
        let (buf_tight, merge_tight) = scaled_sort_budgets(&tight_pool);
        assert_eq!(buf_tight, 16 << 20);
        assert_eq!(merge_tight, 16 << 20);
        assert!(buf_tight <= (16 << 20) && merge_tight <= (16 << 20));

        let unbounded: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        assert_eq!(
            scaled_sort_budgets(&unbounded),
            (DEFAULT_SORT_BUFFER_BYTES, DEFAULT_MERGE_RESIDENCY_BYTES)
        );

        let schema = test_schema();
        let spec = SortKeySpec::try_new("test.scale", &schema, &test_sort_keys()).expect("spec");
        let scaled_buf = PartitionSortBuffer::for_memory_pool(
            spec,
            Arc::clone(&schema),
            Arc::clone(&pool_31g),
            Arc::new(AtomicBool::new(false)),
            16,
        );
        assert_eq!(scaled_buf.max_buffer_bytes, buf_31g);
        assert_eq!(scaled_buf.merge_residency_bytes, merge_31g);

        let spec_explicit =
            SortKeySpec::try_new("test.explicit", &schema, &test_sort_keys()).expect("spec");
        let explicit_buf =
            PartitionSortBuffer::new(spec_explicit, schema, Arc::clone(&pool_31g), 2 << 20)
                .with_merge_residency_bytes(4 << 20);
        assert_eq!(explicit_buf.max_buffer_bytes, 2 << 20);
        assert_eq!(explicit_buf.merge_residency_bytes, 4 << 20);
    }

    /// Verifies that [`PartitionSortBuffer::reduce_spilled_runs`] skips
    /// completely disjoint depth-1 runs without rewriting them, merges only
    /// overlapping components whose depth exceeds `target_max_fan_in`, and
    /// immediately drops consumed input runs (unlinking their temp files).
    #[test]
    fn reduce_spilled_runs_skips_disjoint_runs_and_drops_consumed_chunks() {
        let pool = bounded_memory_pool(32 << 20);
        let schema = test_schema();
        let spec = SortKeySpec::try_new("test.reduce", &schema, &test_sort_keys()).expect("spec");
        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 1 << 20);

        let mut expected = Vec::new();
        let mut disjoint_paths = Vec::new();
        for group in 0..3_i32 {
            let base = group * 1_000;
            let cids: Vec<i32> = (0..100_i32).map(|i| base + i).collect();
            let times: Vec<i64> = (0..100_i64).collect();
            for (&c, &t) in cids.iter().zip(&times) {
                expected.push((c, t));
            }
            let batch = make_batch(&cids, &times);
            buf.spill_sorted_batch(&batch).expect("spill disjoint run");
            disjoint_paths.push(buf.spilled_runs.last().expect("run pushed").path.clone());
        }

        let mut overlapping_paths = Vec::new();
        for run_idx in 0..4_i32 {
            let cids: Vec<i32> = (0..100_i32).map(|i| 5_000 + i * 4 + run_idx).collect();
            let times: Vec<i64> = (0..100_i64).map(|i| i + i64::from(run_idx)).collect();
            for (&c, &t) in cids.iter().zip(&times) {
                expected.push((c, t));
            }
            let batch = make_batch(&cids, &times);
            buf.spill_sorted_batch(&batch)
                .expect("spill overlapping run");
            overlapping_paths.push(buf.spilled_runs.last().expect("run pushed").path.clone());
        }
        expected.sort_unstable();

        assert_eq!(buf.spilled_runs.len(), 7);
        assert_eq!(interval_overlap_depth(&buf.spilled_runs), 4);

        let cancel = AtomicBool::new(false);
        buf.reduce_spilled_runs(2, 4, &cancel)
            .expect("reduce overlapping component");

        assert_eq!(
            buf.spilled_runs.len(),
            4,
            "3 untouched disjoint runs + 1 merged overlapping run"
        );
        assert_eq!(interval_overlap_depth(&buf.spilled_runs), 1);

        let retained_paths: Vec<PathBuf> =
            buf.spilled_runs.iter().map(|r| r.path.clone()).collect();
        for path in &disjoint_paths {
            assert!(
                retained_paths.contains(path),
                "disjoint run {} must not be rewritten",
                path.display()
            );
            assert!(path.exists(), "disjoint run file must still exist on disk");
        }
        for path in &overlapping_paths {
            assert!(
                !path.exists(),
                "consumed overlapping run {} must be unlinked immediately",
                path.display()
            );
        }

        let mut actual = Vec::new();
        let full_shard = KeyRangeShard { lo: None, hi: None };
        merge_key_range(
            &buf.spilled_runs,
            &full_shard,
            &buf.spec,
            &schema,
            &pool,
            &cancel,
            |reserved| {
                let b = &reserved.batch;
                let c = b
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .expect("i32");
                let t = b
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("i64");
                for i in 0..b.num_rows() {
                    actual.push((c.value(i), t.value(i)));
                }
                Ok(())
            },
        )
        .expect("merge reduced runs");
        assert_eq!(actual, expected);

        drop(buf);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that background spill workers spawned during
    /// [`PartitionSortBuffer::push`] settle cleanly on cancellation, drop, and
    /// pool capacity errors with zero leaked memory reservations.
    #[test]
    fn background_spill_workers_settle_on_cancel_and_error() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("counter_id", DataType::Int32, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let sort_keys = vec![LayoutSortKey {
            column: "counter_id".to_owned(),
            direction: SortDirection::Asc,
            null_order: NullOrder::Last,
        }];
        let make_payload_batch = |start: i32, rows: usize, pad_len: usize| -> RecordBatch {
            let ids: Vec<i32> = (0..rows)
                .map(|i| start + i32::try_from(i).expect("row index fits i32"))
                .collect();
            let pad = "x".repeat(pad_len);
            let payloads: Vec<String> = vec![pad; rows];
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(ids)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build payload batch")
        };

        // 1. Cancellation during active background spill settles all workers
        //    and releases every reservation back to 0.
        let cancel_pool = bounded_memory_pool(32 << 20);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let spec = SortKeySpec::try_new("test.cancel", &schema, &sort_keys).expect("spec");
        let mut cancel_buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&cancel_pool), 1 << 20);
        cancel_buf.spill_cancel = Arc::clone(&cancel_flag);
        for run in 0..3_i32 {
            let rb = ReservedBatch::try_new(
                make_payload_batch(run * 1000, 600, 2048),
                &cancel_pool,
                "bg-cancel-src",
            )
            .expect("reserve cancel batch");
            cancel_buf.push(rb).expect("push triggers background spill");
        }
        cancel_flag.store(true, AtomicOrdering::Release);
        let cancel_err = cancel_buf
            .into_finish_plan(2, &cancel_flag)
            .err()
            .expect("cancelled finish plan must fail");
        assert!(
            matches!(cancel_err, BulkIngestError::ShuttingDown),
            "expected ShuttingDown, got {cancel_err:?}"
        );
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "all background spill reservations must return to 0 on cancel"
        );

        // 2. Drop while background spill workers are active joins every worker
        //    before returning and releases all reservations to 0.
        let drop_pool = bounded_memory_pool(32 << 20);
        let drop_spec = SortKeySpec::try_new("test.drop", &schema, &sort_keys).expect("spec");
        let mut drop_buf = PartitionSortBuffer::new(
            drop_spec,
            Arc::clone(&schema),
            Arc::clone(&drop_pool),
            1 << 20,
        );
        for run in 0..2_i32 {
            let rb = ReservedBatch::try_new(
                make_payload_batch(run * 1000, 600, 2048),
                &drop_pool,
                "bg-drop-src",
            )
            .expect("reserve drop batch");
            drop_buf.push(rb).expect("push triggers background spill");
        }
        drop(drop_buf);
        assert_eq!(
            drop_pool.reserved(),
            0,
            "PartitionSortBuffer::drop must join background spills and release all reservations"
        );

        // 3. Background spill hitting CapacityExceeded propagates the error on
        //    finish and leaves 0 bytes reserved.
        let err_batch = make_payload_batch(0, 600, 2048);
        let batch_bytes = super::super::ipc::batch_backing_bytes(&err_batch);
        // Fits the input batch + key inspection, but NOT the spill writer's
        // 512 KiB LZ4 encoder + block write workspace.
        let err_pool = bounded_memory_pool(batch_bytes + 128 * 1024);
        let err_spec = SortKeySpec::try_new("test.err", &schema, &sort_keys).expect("spec");
        let mut err_buf = PartitionSortBuffer::new(
            err_spec,
            Arc::clone(&schema),
            Arc::clone(&err_pool),
            1 << 20,
        );
        let rb =
            ReservedBatch::try_new(err_batch, &err_pool, "bg-err-src").expect("input batch fits");
        err_buf.push(rb).expect("spawns background spill");
        let finish_err = err_buf
            .into_finish_plan(2, &AtomicBool::new(false))
            .err()
            .expect("background spill OOM must fail finish");
        assert!(
            matches!(finish_err, BulkIngestError::CapacityExceeded { .. }),
            "expected CapacityExceeded from background spill, got {finish_err:?}"
        );
        assert_eq!(
            err_pool.reserved(),
            0,
            "background spill error must release all reservations"
        );
    }

    /// A sorted stream containing a single mid-batch wraparound inversion
    /// splits into two clean monotonic runs (`had_inv = false`) without
    /// triggering a full-buffer concat+lexsort, and merges into exact global
    /// sorted order while releasing all pool reservations on drop.
    #[test]
    fn monotonic_wraparound_splits_into_clean_runs_without_inversion_sort() {
        let pool = bounded_memory_pool(32 << 20);
        let schema = test_schema();
        let spec = SortKeySpec::try_new("test.wraparound", &schema, &test_sort_keys())
            .expect("valid sort spec");
        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 16 << 20);

        // Batch 1: strictly monotonic [100..200).
        let b1_ids: Vec<i32> = (100..200).collect();
        let b1_ts: Vec<i64> = (100..200).map(i64::from).collect();
        buf.push(make_reserved(&b1_ids, &b1_ts, &pool))
            .expect("push monotonic batch 1");
        assert!(!buf.window_had_inversion);
        assert!(buf.spilled_runs.is_empty() && buf.inflight_spills.is_empty());

        // Batch 2: two monotonic halves [200..250) followed by wraparound [10..60).
        let mut b2_ids: Vec<i32> = (200..250).collect();
        b2_ids.extend(10..60);
        let mut b2_ts: Vec<i64> = (200..250).map(i64::from).collect();
        b2_ts.extend((10..60).map(i64::from));
        buf.push(make_reserved(&b2_ids, &b2_ts, &pool))
            .expect("push single-wraparound batch 2");

        // The head run [100..250) must have been flushed cleanly with no
        // inversion flag set, leaving the fresh monotonic tail [10..60) in memory.
        assert!(
            !buf.window_had_inversion,
            "single wraparound must split cleanly without marking window_had_inversion"
        );
        assert_eq!(
            buf.spilled_runs.len() + buf.inflight_spills.len(),
            1,
            "wraparound head must flush as 1 clean sorted run"
        );
        assert_eq!(buf.buffered.len(), 1);
        assert_eq!(buf.buffered[0].batch.num_rows(), 50);

        // Batch 3: continues monotonic tail [60..100).
        let b3_ids: Vec<i32> = (60..100).collect();
        let b3_ts: Vec<i64> = (60..100).map(i64::from).collect();
        buf.push(make_reserved(&b3_ids, &b3_ts, &pool))
            .expect("push monotonic batch 3");
        assert!(!buf.window_had_inversion);

        let plan = buf
            .into_finish_plan(2, &AtomicBool::new(false))
            .expect("finish plan succeeds");
        let PartitionFinishPlan::ParallelDisjoint {
            spec,
            schema,
            runs,
            shards,
            ..
        } = plan
        else {
            panic!("expected ParallelDisjoint plan with 2 clean sorted runs");
        };
        assert_eq!(
            runs.len(),
            2,
            "expected exactly 2 clean sorted runs ([100..250) and [10..100))"
        );

        let mut merged_ids: Vec<i32> = Vec::new();
        let cancel = AtomicBool::new(false);
        for shard in &shards {
            merge_key_range(&runs, shard, &spec, &schema, &pool, &cancel, |reserved| {
                let col = reserved
                    .batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .expect("counter_id Int32Array");
                merged_ids.extend((0..col.len()).map(|i| col.value(i)));
                Ok(())
            })
            .expect("merge shard succeeds");
        }
        drop(runs);
        drop(shards);

        let expected: Vec<i32> = (10..250).collect();
        assert_eq!(merged_ids, expected);
        assert_eq!(
            pool.reserved(),
            0,
            "all reservations must release to 0 after wraparound merge"
        );
    }

    /// Verifies that unsorted pushes defer in-memory sorting until spill and
    /// that the interleaved k-way merge emits all rows in exact global sort
    /// order while releasing every pool reservation.
    #[test]
    fn unsorted_push_defers_sort_and_interleave_merge_preserves_order() {
        let schema = test_schema();
        let pool = bounded_memory_pool(64 << 20);
        let spec = SortKeySpec::try_new("test.unsorted", &schema, &test_sort_keys())
            .expect("valid sort spec");
        // Tiny max_buffer_bytes forces multiple overlapping unsorted spills.
        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 4 * 1024);
        buf.max_buffer_bytes = 16 * 1024;

        let mut expected: Vec<(i32, i64)> = Vec::new();
        for batch_idx in 0_i32..8 {
            let mut ids = Vec::with_capacity(1_000);
            let mut ts = Vec::with_capacity(1_000);
            for row in (0_i32..1_000).rev() {
                let id = (row * 13 + batch_idx * 7) % 100;
                let t = i64::from(batch_idx * 10_000 + row);
                ids.push(id);
                ts.push(t);
                expected.push((id, t));
            }
            buf.push(make_reserved(&ids, &ts, &pool))
                .expect("push unsorted batch");
        }
        expected.sort_unstable();

        let plan = buf
            .into_finish_plan(4, &AtomicBool::new(false))
            .expect("finish plan succeeds");
        let PartitionFinishPlan::ParallelDisjoint {
            spec,
            schema,
            runs,
            shards,
            ..
        } = plan
        else {
            panic!("expected ParallelDisjoint plan");
        };
        assert!(
            runs.len() >= 2,
            "expected multiple overlapping spilled runs"
        );

        let mut actual: Vec<(i32, i64)> = Vec::new();
        let cancel = AtomicBool::new(false);
        for shard in &shards {
            merge_key_range(&runs, shard, &spec, &schema, &pool, &cancel, |reserved| {
                let c = reserved
                    .batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .expect("counter_id");
                let t = reserved
                    .batch
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("event_time");
                for i in 0..reserved.batch.num_rows() {
                    actual.push((c.value(i), t.value(i)));
                }
                Ok(())
            })
            .expect("merge shard succeeds");
        }
        drop(runs);
        drop(shards);

        assert_eq!(actual, expected);
        assert_eq!(
            pool.reserved(),
            0,
            "all reservations must release to 0 after interleaved merge"
        );
    }

    /// Verifies that the zero-allocation primitive-column monotonicity scan in
    /// [`SortKeySpec::inspect_batch_order_reserved`] classifies monotonic,
    /// single-wraparound, and unsorted batches identically to `RowConverter`
    /// across integers, dates, timestamps, floats (`-0.0`, `+0.0`, `NaN`),
    /// nulls (`NullsFirst`/`NullsLast` × `Asc`/`Desc`), and multi-column keys.
    #[test]
    fn primitive_monotonicity_scan_matches_row_converter_across_types_nulls_and_wraparounds() {
        let pool = bounded_memory_pool(16 << 20);
        let assert_matches_row_converter = |spec: &SortKeySpec, batch: &RecordBatch| {
            let actual = spec
                .inspect_batch_order_reserved(batch, &pool)
                .expect("inspect succeeds")
                .expect("non-empty batch");
            let (rows, res) = spec
                .convert_keys_reserved(batch, &pool, "test-reference-rows")
                .expect("reference convert_keys");
            let mut first_inv: Option<usize> = None;
            let mut second_inv = false;
            for i in 1..batch.num_rows() {
                if rows.row(i - 1) > rows.row(i) {
                    if first_inv.is_none() {
                        first_inv = Some(i);
                    } else {
                        second_inv = true;
                        break;
                    }
                }
            }
            match (&actual, first_inv, second_inv) {
                (
                    BatchOrder::Monotonic {
                        first_key,
                        last_key,
                    },
                    None,
                    false,
                ) => {
                    assert_eq!(first_key.row(), rows.row(0));
                    assert_eq!(last_key.row(), rows.row(batch.num_rows() - 1));
                }
                (
                    BatchOrder::SingleWraparound {
                        split_at,
                        head_first_key,
                        head_last_key,
                        tail_first_key,
                        tail_last_key,
                    },
                    Some(exp_split),
                    false,
                ) => {
                    assert_eq!(*split_at, exp_split);
                    assert_eq!(head_first_key.row(), rows.row(0));
                    assert_eq!(head_last_key.row(), rows.row(exp_split - 1));
                    assert_eq!(tail_first_key.row(), rows.row(exp_split));
                    assert_eq!(tail_last_key.row(), rows.row(batch.num_rows() - 1));
                }
                (BatchOrder::Unsorted, Some(_), true) => {}
                _ => panic!(
                    "primitive scan disagreed with RowConverter: first_inv={first_inv:?} second_inv={second_inv}"
                ),
            }
            drop(actual);
            drop(rows);
            drop(res);
        };

        // 1. Multi-column primitive keys with nulls across all 4 (direction, null_order) combos.
        let schema = Arc::new(Schema::new(vec![
            Field::new("k1", DataType::Int32, true),
            Field::new("k2", DataType::Float64, true),
            Field::new("k3", DataType::Date32, true),
        ]));
        let batches = vec![
            // Monotonic ascending with nulls first.
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(vec![
                        None,
                        None,
                        Some(1),
                        Some(1),
                        Some(2),
                    ])),
                    Arc::new(Float64Array::from(vec![
                        None,
                        Some(-0.0),
                        Some(-0.0),
                        Some(0.0),
                        Some(f64::NAN),
                    ])),
                    Arc::new(Date32Array::from(vec![
                        Some(10),
                        Some(10),
                        Some(11),
                        Some(11),
                        Some(12),
                    ])),
                ],
            )
            .expect("monotonic batch"),
            // Single wraparound at index 3.
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(vec![
                        Some(10),
                        Some(20),
                        Some(30),
                        Some(1),
                        Some(5),
                    ])),
                    Arc::new(Float64Array::from(vec![
                        Some(1.0),
                        Some(2.0),
                        Some(3.0),
                        Some(-1.0),
                        Some(0.0),
                    ])),
                    Arc::new(Date32Array::from(vec![
                        Some(1),
                        Some(2),
                        Some(3),
                        Some(0),
                        Some(1),
                    ])),
                ],
            )
            .expect("wraparound batch"),
            // Unsorted (>1 inversion).
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int32Array::from(vec![
                        Some(5),
                        Some(1),
                        Some(6),
                        Some(2),
                        Some(7),
                    ])),
                    Arc::new(Float64Array::from(vec![
                        Some(1.0),
                        Some(1.0),
                        Some(1.0),
                        Some(1.0),
                        Some(1.0),
                    ])),
                    Arc::new(Date32Array::from(vec![
                        Some(1),
                        Some(1),
                        Some(1),
                        Some(1),
                        Some(1),
                    ])),
                ],
            )
            .expect("unsorted batch"),
        ];

        for direction in [SortDirection::Asc, SortDirection::Desc] {
            for null_order in [NullOrder::First, NullOrder::Last] {
                let keys = vec![
                    LayoutSortKey {
                        column: "k1".to_owned(),
                        direction,
                        null_order,
                    },
                    LayoutSortKey {
                        column: "k2".to_owned(),
                        direction,
                        null_order,
                    },
                    LayoutSortKey {
                        column: "k3".to_owned(),
                        direction,
                        null_order,
                    },
                ];
                let spec = SortKeySpec::try_new("test.prim", &schema, &keys).expect("spec");
                for batch in &batches {
                    assert_matches_row_converter(&spec, batch);
                }
            }
        }
        assert_eq!(pool.reserved(), 0, "all reservations release to 0");
    }

    /// Verifies that depth-1 non-overlapping spilled runs take the zero-copy
    /// direct emit path in [`merge_key_range_with_stats`] (bypassing
    /// `interleave_record_batch` and `concat_batches`), skip
    /// `convert_keys_reserved` on interior blocks, and release all pool
    /// reservations to zero.
    #[test]
    fn depth_one_merge_emits_interior_blocks_zero_copy_without_interleave_or_key_conversion() {
        let schema = test_schema();
        let pool = bounded_memory_pool(64 << 20);
        let spec = SortKeySpec::try_new("test.depth1_direct", &schema, &test_sort_keys())
            .expect("valid sort spec");

        let mut buf =
            PartitionSortBuffer::new(spec, Arc::clone(&schema), Arc::clone(&pool), 4 * 1024);
        buf.max_buffer_bytes = 256 * 1024;

        // Push 3 strictly disjoint monotonic runs, each spanning multiple
        // `SPILL_BLOCK_ROWS` blocks so interior blocks exist.
        let mut expected: Vec<(i32, i64)> = Vec::new();
        for run_idx in 0_i32..3 {
            let base = run_idx * 30_000;
            let ids: Vec<i32> = (base..base + 20_000).collect();
            let ts: Vec<i64> = ids.iter().map(|&id| i64::from(id) * 10).collect();
            for (&id, &t) in ids.iter().zip(ts.iter()) {
                expected.push((id, t));
            }
            buf.push(make_reserved(&ids, &ts, &pool))
                .expect("push monotonic batch");
            buf.spill_buffered_run().expect("spill monotonic run");
        }
        buf.drain_all_spills(&AtomicBool::new(false))
            .expect("drain spill workers");
        assert_eq!(buf.spilled_runs.len(), 3);

        let full_shard = KeyRangeShard { lo: None, hi: None };
        let cancel = AtomicBool::new(false);
        let peak_open = AtomicUsize::new(0);
        let stats = MergeTestStats::default();
        let mut actual: Vec<(i32, i64)> = Vec::new();
        let ctx = MergeRangeContext {
            runs: &buf.spilled_runs,
            shard: &full_shard,
            spec: &buf.spec,
            memory_pool: &pool,
            cancel: &cancel,
            peak_open_cursors: Some(&peak_open),
            test_stats: Some(&stats),
        };
        merge_key_range_with_stats(&ctx, |reserved| {
            let c = reserved
                .batch
                .column(0)
                .as_any()
                .downcast_ref::<Int32Array>()
                .expect("counter_id");
            let t = reserved
                .batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("event_time");
            for i in 0..reserved.batch.num_rows() {
                actual.push((c.value(i), t.value(i)));
            }
            Ok(())
        })
        .expect("depth-1 merge succeeds");
        drop(buf);

        assert_eq!(actual, expected);
        assert_eq!(peak_open.load(AtomicOrdering::Acquire), 1);
        assert!(
            stats.direct_emits.load(AtomicOrdering::Acquire) >= 6,
            "expected direct zero-copy emits for all blocks, got {}",
            stats.direct_emits.load(AtomicOrdering::Acquire)
        );
        assert_eq!(
            stats.interleave_emits.load(AtomicOrdering::Acquire),
            0,
            "depth-1 non-overlapping merge must never hit interleave_record_batch"
        );
        assert_eq!(
            stats.concat_emits.load(AtomicOrdering::Acquire),
            0,
            "depth-1 non-overlapping merge must never hit concat_batches"
        );
        assert!(
            stats.skipped_key_conversions.load(AtomicOrdering::Acquire) >= 6,
            "interior blocks must skip convert_keys_reserved"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "all reservations must release to 0 after depth-1 direct merge"
        );
    }
}
