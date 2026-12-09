//! Sort-key order verification and memory-governed in-memory sorting for
//! [`BulkIngest`](super::BulkIngest) independently sorted immutable Vortex parts.
//!
//! When a table declares non-trivial `sort_keys` (anything other than empty or
//! solely `wyrd_ingested_at`), every output Vortex part must be internally
//! sorted in exact Iceberg `SortOrder` order before being stamped with
//! `sort_order_id`. Sibling parts may have overlapping key ranges; cross-part
//! consolidation is independent Forge maintenance.
//!
//! This module provides two core primitives without any local `/tmp` spill:
//! 1. **Zero-allocation order inspection ([`SortKeySpec::inspect_batch_order_reserved`]):**
//!    Scans primitive sort-key columns directly in `O(N)` (falling back to
//!    memory-reserved `arrow::row::RowConverter` for variable-width or complex
//!    types) and classifies each incoming batch as [`BatchOrder::Monotonic`],
//!    [`BatchOrder::SingleWraparound`], or [`BatchOrder::Unsorted`].
//! 2. **Memory-governed in-memory chunk sort ([`SortKeySpec::sort_batch_reserved`]
//!    and [`SortKeySpec::concat_and_sort_batches_reserved`]):**
//!    Pre-reserves concat, sort-key/index workspace, and output batch buffers
//!    in the shared [`MemoryPool`] prior to allocation so unsorted chunks sort
//!    in memory and write directly to independently sorted Vortex parts.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::array::{
    Array as _, Date32Array, Date64Array, DurationMicrosecondArray, DurationMillisecondArray,
    DurationNanosecondArray, DurationSecondArray, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, PrimitiveArray, RecordBatch, Time32MillisecondArray,
    Time32SecondArray, Time64MicrosecondArray, Time64NanosecondArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow::compute::{
    SortColumn, SortOptions, concat_batches, lexsort_to_indices, take_record_batch,
};
use arrow::datatypes::{ArrowPrimitiveType, DataType, SchemaRef, TimeUnit};
use arrow::row::{OwnedRow, RowConverter, SortField};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool, MemoryReservation};

use crate::catalog::{LayoutSortKey, NullOrder, SortDirection};

use super::BulkIngestError;
use super::ipc::{ReservedBatch, batch_slice_buffer_bytes, reserve_pool_bytes};

/// Default in-memory unsorted-chunk budget (`256 MiB`) used when the shared
/// [`MemoryPool`] has no finite limit.
pub(crate) const DEFAULT_SORT_BUFFER_BYTES: usize = 256 << 20;

/// Computes the per-partition in-memory unsorted chunk budget derived
/// proportionally from `memory_pool.memory_limit()`.
///
/// For finite pools, scales to `(limit / 16).max(DEFAULT_SORT_BUFFER_BYTES.min(limit / 4))`
/// (with a minimum of `1` byte when `limit > 0`) so large pods scale
/// proportionally with no arbitrary upper cap while tight pools retain
/// headroom for in-memory sort workspace and Vortex encoding without exceeding
/// `limit`. For infinite or unknown pools, returns [`DEFAULT_SORT_BUFFER_BYTES`].
#[must_use]
pub(crate) fn scaled_sort_chunk_bytes(memory_pool: &Arc<dyn MemoryPool>) -> usize {
    match memory_pool.memory_limit() {
        MemoryLimit::Finite(0) => 0,
        MemoryLimit::Finite(limit) => (limit / 16)
            .max(DEFAULT_SORT_BUFFER_BYTES.min(limit / 4))
            .max(1),
        MemoryLimit::Infinite | MemoryLimit::Unknown => DEFAULT_SORT_BUFFER_BYTES,
    }
}

/// A heap-allocated Arrow [`OwnedRow`] sort key paired with its live
/// [`MemoryReservation`].
///
/// Serves every retained boundary sort key across [`SortKeySpec`] and
/// per-partition streaming monotonic tracking so copied key bytes remain
/// charged in the shared [`MemoryPool`] from before allocation until the key
/// drops.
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
    #[cfg(test)]
    #[must_use]
    pub(crate) fn row(&self) -> arrow::row::Row<'_> {
        self.key.row()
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
    /// Sort fields retained so concurrent unsorted-chunk workers can build
    /// thread-local `RowConverter` instances without lock contention.
    sort_fields: Vec<SortField>,
    /// Pre-built `RowConverter` for boundary-key conversion and non-primitive
    /// order verification.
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

    /// Creates a thread-local clone of this [`SortKeySpec`] for concurrent
    /// unsorted-chunk sort workers.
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

    /// Scans `batch` in sort-key order and classifies it as
    /// [`BatchOrder::Monotonic`], [`BatchOrder::SingleWraparound`] (two
    /// monotonic halves split at the first inversion index), or
    /// [`BatchOrder::Unsorted`], returning `None` when `batch` is empty.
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
        let output_estimate = batch_slice_buffer_bytes(batch);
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

    /// Concatenates one or more memory-reserved unsorted batches and sorts the
    /// combined batch in memory, releasing input reservations before allocating
    /// the sorted output.
    ///
    /// Pre-reserves concat output workspace in `memory_pool` prior to calling
    /// `concat_batches`, transfers ownership to a governed [`ReservedBatch`],
    /// drops `batches`, and then invokes [`Self::sort_batch_reserved`].
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
    /// concat, sort workspace, or output reservations, or
    /// [`BulkIngestError::Internal`] if concatenation or sorting fails.
    pub(crate) fn concat_and_sort_batches_reserved(
        &self,
        schema: &SchemaRef,
        batches: Vec<ReservedBatch>,
        memory_pool: &Arc<dyn MemoryPool>,
    ) -> Result<Option<ReservedBatch>, BulkIngestError> {
        if batches.is_empty() {
            return Ok(None);
        }
        if batches.len() == 1 {
            let single = batches
                .into_iter()
                .next()
                .expect("single-element vector has one item");
            if single.batch.num_rows() == 0 {
                return Ok(None);
            }
            if single.batch.num_rows() == 1 {
                return Ok(Some(single));
            }
            let sorted = self.sort_batch_reserved(&single.batch, memory_pool)?;
            drop(single);
            return Ok(Some(sorted));
        }

        let per_batch_overhead = schema.fields().len().saturating_mul(64).saturating_add(64);
        let concat_bound = batches
            .iter()
            .map(|b| batch_slice_buffer_bytes(&b.batch))
            .fold(0_usize, usize::saturating_add)
            .saturating_add(batches.len().saturating_mul(per_batch_overhead));
        let concat_ws = reserve_pool_bytes(memory_pool, "bifrost-bulk-sort-concat", concat_bound)?;

        let raw_refs: Vec<&RecordBatch> = batches.iter().map(|b| &b.batch).collect();
        let combined =
            concat_batches(schema, raw_refs).map_err(|error| BulkIngestError::Internal {
                detail: format!("concat unsorted bulk chunk failed: {error}"),
            })?;
        let combined_reserved = ReservedBatch::try_new_from_workspace(
            combined,
            memory_pool,
            "bifrost-bulk-sort-concat",
            concat_ws,
        )?;
        // Release original chunk reservations before reserving sort scratch and
        // output buffers.
        drop(batches);

        if combined_reserved.batch.num_rows() == 0 {
            return Ok(None);
        }
        let sorted = self.sort_batch_reserved(&combined_reserved.batch, memory_pool)?;
        drop(combined_reserved);
        Ok(Some(sorted))
    }
}

#[cfg(test)]
mod tests {
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::memory_pool::UnboundedMemoryPool;

    use crate::resources::bounded_memory_pool;

    use super::*;

    /// Verifies that [`scaled_sort_chunk_bytes`] scales proportionally from
    /// finite memory pools with zero arbitrary upper cap and preserves headroom
    /// below `limit`.
    #[test]
    fn scaled_sort_chunk_bytes_scales_proportionally_from_memory_pool() {
        let pool_32g = bounded_memory_pool(32_usize << 30);
        let pool_64g = bounded_memory_pool(64_usize << 30);
        let chunk_32g = scaled_sort_chunk_bytes(&pool_32g);
        let chunk_64g = scaled_sort_chunk_bytes(&pool_64g);
        assert_eq!(chunk_32g, 2_usize << 30);
        assert_eq!(chunk_64g, 4_usize << 30);
        assert!(chunk_64g > chunk_32g, "chunk budget must scale without cap");

        let tight_pool = bounded_memory_pool(8_usize << 20);
        let tight_chunk = scaled_sort_chunk_bytes(&tight_pool);
        assert_eq!(tight_chunk, 2_usize << 20);
        assert!(tight_chunk < (8_usize << 20));

        let unbounded: Arc<dyn MemoryPool> = Arc::new(UnboundedMemoryPool::default());
        assert_eq!(
            scaled_sort_chunk_bytes(&unbounded),
            DEFAULT_SORT_BUFFER_BYTES
        );
    }

    /// Verifies that zero-alloc primitive monotonicity and wraparound scanning
    /// agrees identically with full `RowConverter` comparison across signed/
    /// unsigned integers, floats (`-0.0`, `0.0`, `NaN`), dates, nulls
    /// (`NullsFirst`/`NullsLast` × `Asc`/`Desc`), and multi-column keys.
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

        let schema = Arc::new(Schema::new(vec![
            Field::new("k1", DataType::Int32, true),
            Field::new("k2", DataType::Float64, true),
            Field::new("k3", DataType::Date32, true),
        ]));
        let batches = vec![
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

    /// Verifies that [`SortKeySpec::concat_and_sort_batches_reserved`] sorts
    /// multi-batch unsorted inputs in exact declared order, refuses tight pools
    /// with `CapacityExceeded` prior to allocation, and releases every
    /// reservation back to `pool.reserved() == 0`.
    #[test]
    fn concat_and_sort_batches_reserved_sorts_and_refuses_tight_pools_cleanly() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("k1", DataType::Int64, false),
            Field::new("k2", DataType::Int64, false),
        ]));
        let keys = vec![
            LayoutSortKey {
                column: "k1".to_owned(),
                direction: SortDirection::Asc,
                null_order: NullOrder::Last,
            },
            LayoutSortKey {
                column: "k2".to_owned(),
                direction: SortDirection::Desc,
                null_order: NullOrder::Last,
            },
        ];
        let spec = SortKeySpec::try_new("test.unsorted", &schema, &keys).expect("spec");

        let pool = bounded_memory_pool(16 << 20);
        let b1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![30, 10, 20])),
                Arc::new(Int64Array::from(vec![1, 5, 2])),
            ],
        )
        .expect("b1");
        let b2 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![10, 20, 10])),
                Arc::new(Int64Array::from(vec![9, 8, 1])),
            ],
        )
        .expect("b2");
        let r1 = ReservedBatch::try_new(b1, &pool, "test-b1").expect("r1");
        let r2 = ReservedBatch::try_new(b2, &pool, "test-b2").expect("r2");

        let sorted = spec
            .concat_and_sort_batches_reserved(&schema, vec![r1, r2], &pool)
            .expect("sort succeeds")
            .expect("non-empty output");
        let k1 = sorted
            .batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k1");
        let k2 = sorted
            .batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("k2");
        let pairs: Vec<(i64, i64)> = (0..sorted.batch.num_rows())
            .map(|i| (k1.value(i), k2.value(i)))
            .collect();
        assert_eq!(
            pairs,
            vec![(10, 9), (10, 5), (10, 1), (20, 8), (20, 2), (30, 1)]
        );
        drop(sorted);
        assert_eq!(pool.reserved(), 0, "pool must return to 0 after drop");

        // Tight pool: enough to hold the input batch, too small to reserve sort
        // workspace + sorted output -> must return CapacityExceeded and unwind
        // all reservations back to 0.
        let tight = bounded_memory_pool(64 * 1024);
        let big_k1: Vec<i64> = (0..2_048_i64).rev().collect();
        let big_k2: Vec<i64> = (0..2_048_i64).collect();
        let big_batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(big_k1)),
                Arc::new(Int64Array::from(big_k2)),
            ],
        )
        .expect("big batch");
        let reserved_big = ReservedBatch::try_new(big_batch, &tight, "test-tight").expect("fits");
        let Err(err) = spec.concat_and_sort_batches_reserved(&schema, vec![reserved_big], &tight)
        else {
            panic!("tight pool must refuse sort workspace");
        };
        assert!(
            matches!(err, BulkIngestError::CapacityExceeded { .. }),
            "expected CapacityExceeded, got {err:?}"
        );
        assert_eq!(
            tight.reserved(),
            0,
            "tight pool must return to 0 after CapacityExceeded refusal"
        );
    }
}
