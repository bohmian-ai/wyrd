//! Streaming Top-K candidate ordering and bounded selection for `oracle/fused/`.
//!
//! Provides bounded heap selection ([`StreamingTopK`]), primary-column fast
//! numeric rejection ([`FastNumericGate`]), and zero-allocation borrowed
//! candidate comparison ([`BorrowedSortVal`]) charged against DataFusion's
//! `MemoryPool` through [`super::memory::FusedReservation`].

use std::cmp::Ordering;

use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;

use super::memory::FusedReservation;
use crate::vortex_engine::agg_state::{AccSlot, AggKind};
use crate::vortex_engine::german_str::{GermanStr, StrStore};

/// Maximum upfront heap capacity pre-allocated when constructing
/// [`StreamingTopK`]; larger limits still remain strictly bounded to `limit`
/// entries and grow lazily on demand.
const INITIAL_HEAP_PREALLOC_CAP: usize = 1_024;

/// Maximum number of sort columns stored inline inside [`StreamingTopK`]
/// without a separate heap allocation.
const INLINE_SORT_COLS: usize = 4;

/// Sort specification for one column inside a pushed-down `SortExec(fetch = K)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopKSortCol {
    /// Column index in the fused aggregate output schema.
    pub output_col: usize,
    /// `true` for `DESC`, `false` for `ASC`.
    pub descending: bool,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
    pub nulls_first: bool,
}

/// Pushed-down local Top-K specification (`SortExec(fetch = Some(K))` directly
/// above the aggregate, never crossing `FilterExec`/`HAVING`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopKSpec {
    /// Maximum number of rows each output partition must emit.
    pub limit: usize,
    /// Ordered sort keys referencing output schema columns.
    pub sort_cols: Vec<TopKSortCol>,
}

/// Borrowed view of a candidate sort column compared against an encoded heap
/// slot without allocating owned byte buffers for rejected Top-K candidates.
#[derive(Clone, Copy)]
pub enum BorrowedSortVal<'a> {
    /// Signed 64-bit integer.
    I64(Option<i64>),
    /// Unsigned 64-bit integer.
    U64(Option<u64>),
    /// 64-bit floating-point.
    F64(Option<f64>),
    /// Borrowed UTF-8/binary byte slice (zero allocation on rejection).
    Slice(Option<&'a [u8]>),
    /// Borrowed [`GermanStr`] handle resolved via [`StrStore`].
    German(GermanStr),
}

/// Compact discriminant for one sort column's encoded `u64` payload in
/// [`StreamingTopK`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortColKind {
    /// Column type has not been observed yet (empty heap).
    Unknown,
    /// Signed 64-bit integer stored as `v.cast_unsigned()`.
    I64,
    /// Unsigned 64-bit integer stored directly.
    U64,
    /// 64-bit float stored as `v.to_bits()`.
    F64,
    /// Byte slice stored as `(offset << 32) | len` into `byte_arena`.
    Bytes,
}

impl BorrowedSortVal<'_> {
    /// Returns the [`SortColKind`] tag corresponding to this borrowed value.
    #[inline]
    const fn col_kind(self) -> SortColKind {
        match self {
            Self::I64(_) => SortColKind::I64,
            Self::U64(_) => SortColKind::U64,
            Self::F64(_) => SortColKind::F64,
            Self::Slice(_) | Self::German(_) => SortColKind::Bytes,
        }
    }

    /// Compares two numeric [`BorrowedSortVal`] values (`I64`, `U64`, or `F64`)
    /// according to `descending` and `nulls_first`; returns `Ordering::Equal`
    /// for non-numeric or mismatched variants.
    #[inline]
    #[must_use]
    pub(crate) fn cmp_numeric(self, other: Self, descending: bool, nulls_first: bool) -> Ordering {
        match (self, other) {
            (Self::I64(a), Self::I64(b)) => cmp_opt(a, b, descending, nulls_first, Ord::cmp),
            (Self::U64(a), Self::U64(b)) => cmp_opt(a, b, descending, nulls_first, Ord::cmp),
            (Self::F64(a), Self::F64(b)) => cmp_opt(a, b, descending, nulls_first, f64::total_cmp),
            _ => Ordering::Equal,
        }
    }

    /// Returns `true` when this borrowed value is SQL `NULL`.
    #[inline]
    const fn is_null(self) -> bool {
        match self {
            Self::I64(v) => v.is_none(),
            Self::U64(v) => v.is_none(),
            Self::F64(v) => v.is_none(),
            Self::Slice(opt) => opt.is_none(),
            Self::German(gs) => gs.is_null(),
        }
    }

    /// Compares this borrowed value against a compact encoded heap slot,
    /// reusing `scratch` when lazily decoding front-coded dictionary entries.
    ///
    /// # Errors
    ///
    /// Propagates lazy front-coded dictionary resolution errors.
    #[inline]
    fn cmp_against_compact(
        self,
        other: (u64, bool),
        arena: &[u8],
        store: &StrStore<'_>,
        scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
        order: (bool, bool),
    ) -> DataFusionResult<Ordering> {
        let (other_word, other_is_null) = other;
        let (descending, nulls_first) = order;
        Ok(match self {
            Self::I64(a) => {
                let b = (!other_is_null).then_some(other_word.cast_signed());
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, Ord::cmp)
            }
            Self::U64(a) => {
                let b = (!other_is_null).then_some(other_word);
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, Ord::cmp)
            }
            Self::F64(a) => {
                let b = (!other_is_null).then_some(f64::from_bits(other_word));
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, |x, y| {
                    f64::total_cmp(x, y)
                })
            }
            Self::Slice(a) => {
                let b = (!other_is_null).then(|| decode_arena_slice(arena, other_word));
                cmp_opt(a, b, descending, nulls_first, Ord::cmp)
            }
            Self::German(gs) => {
                let b = (!other_is_null).then(|| decode_arena_slice(arena, other_word));
                store.try_with_opt_bytes(gs, scratch, |a| {
                    cmp_opt(a, b, descending, nulls_first, Ord::cmp)
                })?
            }
        })
    }

    /// Returns the owned byte payload length when materialized into
    /// `byte_arena`, reusing `scratch` for front-coded entries.
    ///
    /// # Errors
    ///
    /// Propagates lazy front-coded dictionary resolution errors.
    #[inline]
    fn owned_payload_bytes(
        self,
        store: &StrStore<'_>,
        scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<usize> {
        Ok(match self {
            Self::I64(_) | Self::U64(_) | Self::F64(_) => 0,
            Self::Slice(opt) => opt.map_or(0, <[u8]>::len),
            Self::German(gs) => {
                store.try_with_opt_bytes(gs, scratch, |opt| opt.map_or(0, <[u8]>::len))?
            }
        })
    }

    /// Encodes this value into a `u64` word, appending non-null byte payloads
    /// to `arena`, and returns `(encoded_word, is_null, appended_bytes)`.
    ///
    /// # Errors
    ///
    /// Propagates front-coded resolution errors or arena offset/length overflow.
    #[inline]
    fn encode_into_arena(
        self,
        store: &StrStore<'_>,
        scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
        arena: &mut Vec<u8>,
    ) -> DataFusionResult<(u64, bool, usize)> {
        match self {
            Self::I64(Some(v)) => Ok((v.cast_unsigned(), false, 0)),
            Self::I64(None) | Self::U64(None) | Self::F64(None) | Self::Slice(None) => {
                Ok((0, true, 0))
            }
            Self::U64(Some(v)) => Ok((v, false, 0)),
            Self::F64(Some(v)) => Ok((v.to_bits(), false, 0)),
            Self::Slice(Some(bytes)) => {
                let word = push_arena_slice(arena, bytes)?;
                Ok((word, false, bytes.len()))
            }
            Self::German(gs) => store.try_with_opt_bytes(gs, scratch, |opt| match opt {
                None => Ok((0, true, 0)),
                Some(bytes) => {
                    let word = push_arena_slice(arena, bytes)?;
                    Ok((word, false, bytes.len()))
                }
            })?,
        }
    }
}

/// Appends `bytes` to `arena` and returns the packed `(offset << 32) | len`
/// handle.
#[inline]
fn push_arena_slice(arena: &mut Vec<u8>, bytes: &[u8]) -> DataFusionResult<u64> {
    let off = u32::try_from(arena.len()).map_err(|_| {
        DataFusionError::ResourcesExhausted("Top-K byte arena offset exceeds u32::MAX".to_owned())
    })?;
    let len = u32::try_from(bytes.len()).map_err(|_| {
        DataFusionError::ResourcesExhausted("Top-K sort string length exceeds u32::MAX".to_owned())
    })?;
    arena.extend_from_slice(bytes);
    Ok((u64::from(off) << 32) | u64::from(len))
}

/// Decodes a packed `(offset << 32) | len` handle back into a byte slice in
/// `arena`.
#[inline]
fn decode_arena_slice(arena: &[u8], word: u64) -> &[u8] {
    let off = (word >> 32) as usize;
    let len = (word & 0xFFFF_FFFF) as usize;
    &arena[off..off + len]
}

/// Inline-or-heap storage for small per-column metadata arrays inside
/// [`StreamingTopK`] (zero heap allocation when `len <= INLINE_SORT_COLS`).
enum InlineCols<T: Copy> {
    /// Inline fixed array for at most [`INLINE_SORT_COLS`] sort columns.
    Inline {
        /// Fixed-size inline storage; indices `0..len` are active.
        buf: [T; INLINE_SORT_COLS],
        /// Number of active columns (`<= INLINE_SORT_COLS`).
        len: usize,
    },
    /// Heap fallback for more than [`INLINE_SORT_COLS`] sort columns.
    Heap(Vec<T>),
}

impl<T: Copy> InlineCols<T> {
    /// Constructs [`InlineCols`] from `slice`, storing inline when
    /// `slice.len() <= INLINE_SORT_COLS`.
    fn from_slice(slice: &[T], default_val: T) -> Self {
        if slice.len() <= INLINE_SORT_COLS {
            let mut buf = [default_val; INLINE_SORT_COLS];
            buf[..slice.len()].copy_from_slice(slice);
            Self::Inline {
                buf,
                len: slice.len(),
            }
        } else {
            Self::Heap(slice.to_vec())
        }
    }

    /// Constructs [`InlineCols`] filled with `len` copies of `val`.
    fn filled(len: usize, val: T) -> Self {
        if len <= INLINE_SORT_COLS {
            Self::Inline {
                buf: [val; INLINE_SORT_COLS],
                len,
            }
        } else {
            Self::Heap(vec![val; len])
        }
    }

    /// Returns the active slice.
    #[inline]
    fn as_slice(&self) -> &[T] {
        match self {
            Self::Inline { buf, len } => &buf[..*len],
            Self::Heap(v) => v.as_slice(),
        }
    }

    /// Returns the active mutable slice.
    #[inline]
    fn as_mut_slice(&mut self) -> &mut [T] {
        match self {
            Self::Inline { buf, len } => &mut buf[..*len],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }

    /// Returns heap bytes owned by this container (zero when inline).
    #[inline]
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Heap(v) => v.capacity().saturating_mul(size_of::<T>()),
        }
    }
}

/// Compares two compact encoded `(word, is_null)` sort values according to
/// `kind` and `spec`.
#[inline]
fn cmp_compact_val(
    kind: SortColKind,
    a: (u64, bool),
    b: (u64, bool),
    arena: &[u8],
    spec: TopKSortCol,
) -> Ordering {
    let (a_word, a_null) = a;
    let (b_word, b_null) = b;
    match (a_null, b_null) {
        (true, true) => return Ordering::Equal,
        (true, false) => {
            return if spec.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        (false, true) => {
            return if spec.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        (false, false) => {}
    }
    let ord = match kind {
        SortColKind::Unknown => Ordering::Equal,
        SortColKind::I64 => a_word.cast_signed().cmp(&b_word.cast_signed()),
        SortColKind::U64 => a_word.cmp(&b_word),
        SortColKind::F64 => f64::from_bits(a_word).total_cmp(&f64::from_bits(b_word)),
        SortColKind::Bytes => {
            decode_arena_slice(arena, a_word).cmp(decode_arena_slice(arena, b_word))
        }
    };
    if spec.descending { ord.reverse() } else { ord }
}

/// Compares two optional values according to `descending` and `nulls_first`,
/// propagating any fallible inner comparison error.
///
/// # Errors
///
/// Propagates any error returned by `cmp_inner` when both values are `Some`.
#[inline]
pub(crate) fn try_cmp_opt<T, E>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_inner: impl FnOnce(&T, &T) -> Result<Ordering, E>,
) -> Result<Ordering, E> {
    match (a, b) {
        (None, None) => Ok(Ordering::Equal),
        (None, Some(_)) => Ok(if nulls_first {
            Ordering::Less
        } else {
            Ordering::Greater
        }),
        (Some(_), None) => Ok(if nulls_first {
            Ordering::Greater
        } else {
            Ordering::Less
        }),
        (Some(av), Some(bv)) => {
            let ord = cmp_inner(&av, &bv)?;
            Ok(if descending { ord.reverse() } else { ord })
        }
    }
}

/// Compares two optional values according to `descending` and `nulls_first`.
#[inline]
pub(crate) fn cmp_opt<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_inner: impl FnOnce(&T, &T) -> Ordering,
) -> Ordering {
    let Ok(ord) =
        try_cmp_opt::<T, std::convert::Infallible>(a, b, descending, nulls_first, |av, bv| {
            Ok(cmp_inner(av, bv))
        });
    ord
}

/// Snapshot of an active integer primary-word rejection threshold exported by
/// [`StreamingTopK::primary_word_threshold`].
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum PrimaryWordThreshold {
    /// 1-word count aggregate (`CountStar`/`Count`/`CountDistinct`).
    Count,
    /// 2-word signed `SUM(Int*)` aggregate (`lo = i64 bits`, `hi = has_val`).
    SumI64,
}

/// Fast single-register rejection gate on the primary numeric aggregate sort
/// column once [`StreamingTopK`]'s heap is full, rejecting strictly worse
/// groups before constructing [`BorrowedSortVal`] or calling `cmp_against`.
#[derive(Clone, Copy)]
pub enum FastNumericGate {
    /// No fast gate (key sort, string sort, or `limit > TOP_K_HEAP_LIMIT`).
    None,
    /// Primary sort column is `CountStar`/`Count`/`CountDistinct` (`slot.lo` as `u64`, never NULL).
    Count {
        /// Aggregate slot index for the primary sort column.
        agg_idx: usize,
        /// `true` for `DESC`, `false` for `ASC`.
        descending: bool,
        /// `true` when secondary sort columns exist (ties must fall through).
        has_tiebreaker: bool,
        /// Current worst kept `u64` count in the full heap.
        threshold: u64,
        /// `true` once the heap has reached `limit` entries.
        active: bool,
    },
    /// Primary sort column is signed `Sum` (`i64`, `slot.hi != 0`).
    SumI64 {
        /// Aggregate slot index for the primary sort column.
        agg_idx: usize,
        /// `true` for `DESC`, `false` for `ASC`.
        descending: bool,
        /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
        nulls_first: bool,
        /// `true` when secondary sort columns exist (ties must fall through).
        has_tiebreaker: bool,
        /// Current worst kept `Option<i64>` sum in the full heap.
        threshold: Option<i64>,
        /// `true` once the heap has reached `limit` entries.
        active: bool,
    },
    /// Primary sort column is `Avg` (`f64`, `slot.hi != 0`).
    AvgF64 {
        /// Aggregate slot index for the primary sort column.
        agg_idx: usize,
        /// `true` for `DESC`, `false` for `ASC`.
        descending: bool,
        /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
        nulls_first: bool,
        /// `true` when secondary sort columns exist (ties must fall through).
        has_tiebreaker: bool,
        /// Current worst kept `Option<f64>` average in the full heap.
        threshold: Option<f64>,
        /// `true` once the heap has reached `limit` entries.
        active: bool,
    },
}

impl FastNumericGate {
    /// Builds a [`FastNumericGate`] from `limit`, `sort_cols`, `num_key_cols`,
    /// and `aggs`.
    #[must_use]
    pub(crate) fn new_from_cols(
        limit: usize,
        sort_cols: &[TopKSortCol],
        num_key_cols: usize,
        aggs: &[AggKind],
    ) -> Self {
        if limit == 0 || sort_cols.is_empty() {
            return Self::None;
        }
        let sc = sort_cols[0];
        if sc.output_col < num_key_cols {
            return Self::None;
        }
        let agg_idx = sc.output_col - num_key_cols;
        let has_tiebreaker = sort_cols.len() > 1;
        match aggs.get(agg_idx) {
            Some(AggKind::CountStar | AggKind::Count { .. }) => Self::Count {
                agg_idx,
                descending: sc.descending,
                has_tiebreaker,
                threshold: 0,
                active: false,
            },
            Some(AggKind::Sum { output_type, .. })
                if !matches!(
                    output_type,
                    DataType::Float32 | DataType::Float64 | DataType::UInt64
                ) =>
            {
                Self::SumI64 {
                    agg_idx,
                    descending: sc.descending,
                    nulls_first: sc.nulls_first,
                    has_tiebreaker,
                    threshold: None,
                    active: false,
                }
            }
            Some(AggKind::Avg { .. }) => Self::AvgF64 {
                agg_idx,
                descending: sc.descending,
                nulls_first: sc.nulls_first,
                has_tiebreaker,
                threshold: None,
                active: false,
            },
            _ => Self::None,
        }
    }

    /// Returns `true` when the primary aggregate `slot` is strictly worse than
    /// (or equal without a tiebreaker to) the active worst heap entry.
    #[inline]
    #[must_use]
    pub(crate) fn fast_reject_slot(self, slot: AccSlot) -> bool {
        match self {
            Self::None => false,
            Self::Count {
                descending,
                has_tiebreaker,
                threshold,
                active,
                ..
            } => {
                if !active {
                    return false;
                }
                let val = slot.lo;
                match (descending, has_tiebreaker) {
                    (true, false) => val <= threshold,
                    (true, true) => val < threshold,
                    (false, false) => val >= threshold,
                    (false, true) => val > threshold,
                }
            }
            Self::SumI64 {
                descending,
                nulls_first,
                has_tiebreaker,
                threshold,
                active,
                ..
            } => {
                if !active {
                    return false;
                }
                let cand = (slot.hi != 0).then(|| slot.lo.cast_signed());
                let ord = cmp_opt(cand, threshold, descending, nulls_first, Ord::cmp);
                if has_tiebreaker {
                    ord == Ordering::Greater
                } else {
                    ord != Ordering::Less
                }
            }
            Self::AvgF64 {
                descending,
                nulls_first,
                has_tiebreaker,
                threshold,
                active,
                ..
            } => {
                if !active {
                    return false;
                }
                let cand = (slot.hi != 0).then(|| f64::from_bits(slot.lo) / (slot.hi as f64));
                let ord = cmp_opt(cand, threshold, descending, nulls_first, f64::total_cmp);
                if has_tiebreaker {
                    ord == Ordering::Greater
                } else {
                    ord != Ordering::Less
                }
            }
        }
    }

    /// Returns `true` when `slots` is strictly worse than (or equal without a
    /// tiebreaker to) the current worst heap entry and can be rejected immediately.
    #[inline]
    #[must_use]
    pub(crate) fn fast_reject(self, slots: &[AccSlot]) -> bool {
        match self {
            Self::None => false,
            Self::Count { agg_idx, .. }
            | Self::SumI64 { agg_idx, .. }
            | Self::AvgF64 { agg_idx, .. } => self.fast_reject_slot(slots[agg_idx]),
        }
    }

    /// Refreshes the cached worst-entry threshold from the encoded primary
    /// column word and null flag of the heap root.
    #[inline]
    pub(crate) fn update_from_worst_compact(&mut self, worst_word: u64, worst_is_null: bool) {
        match self {
            Self::Count {
                threshold, active, ..
            } if !worst_is_null => {
                *threshold = worst_word;
                *active = true;
            }
            Self::SumI64 {
                threshold, active, ..
            } => {
                *threshold = (!worst_is_null).then_some(worst_word.cast_signed());
                *active = true;
            }
            Self::AvgF64 {
                threshold, active, ..
            } => {
                *threshold = (!worst_is_null).then_some(f64::from_bits(worst_word));
                *active = true;
            }
            _ => {}
        }
    }
}

/// Bounded streaming Top-K selector fed directly from Phase 2 sub-buckets so
/// high-cardinality partitions never materialize all `N` groups at once.
///
/// Uses a flat struct-of-arrays binary max-heap (`keys`, `flat_slots`,
/// `sort_vals`, lazy `sort_nulls` bitset, and lazy `byte_arena`) so admitted
/// entries never perform per-entry heap allocations and `finish_cancellable`
/// sorts in place and returns `(keys, flat_slots)` without allocating output
/// vectors. Always retains at most `limit` entries and pre-admits growth
/// against [`FusedReservation`] before allocating. Rejected candidates perform
/// zero heap allocations.
pub struct StreamingTopK<'a, K> {
    /// Maximum number of groups retained by this selector.
    limit: usize,
    /// Number of leading key columns in the aggregate output schema.
    num_key_cols: usize,
    /// Borrowed aggregate kinds aligned with candidate `AccSlot` slices.
    aggs: &'a [AggKind],
    /// Ordered sort-column specifications (inline for `<= 4` columns).
    sort_cols: InlineCols<TopKSortCol>,
    /// Observed per-sort-column value kinds aligned with `sort_cols`.
    sort_kinds: InlineCols<SortColKind>,
    /// Zero-allocation primary-column threshold gate when sorting on a numeric aggregate.
    fast_gate: FastNumericGate,
    /// Flat max-heap keys (worst kept entry at index `0`).
    keys: Vec<K>,
    /// Flat row-major finalized accumulator slots (`keys.len() * aggs.len()`).
    flat_slots: Vec<AccSlot>,
    /// Flat row-major encoded sort values (`keys.len() * sort_cols.len()`).
    sort_vals: Vec<u64>,
    /// Inline null bitmask (`1` = NULL) for the first 64 `(entry, col)` slots
    /// so small Top-K heaps with NULLs perform zero null-bitset allocations.
    null_inline: u64,
    /// Overflow null bitset (`1` = NULL) indexed by `(entry * num_sort_cols + col) - 64`;
    /// empty (zero allocation) until a NULL sort value is admitted at bit index `>= 64`.
    sort_nulls: Vec<u64>,
    /// Lazy contiguous byte arena backing `SortColKind::Bytes` sort columns;
    /// empty (zero allocation) for numeric-only sorts.
    byte_arena: Vec<u8>,
    /// Total live byte payload length currently referenced in `byte_arena`.
    live_arena_bytes: usize,
    /// Reusable front-coded dictionary resolution scratch shared across pushes.
    resolve_scratch: Option<crate::vortex_scan::FrontCodedResolveScratch>,
}

impl<'a, K> StreamingTopK<'a, K> {
    /// Creates a new [`StreamingTopK`] selector for `spec`, pre-admitting the
    /// initial bounded flat heap storage against `tracked` before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` cannot admit the initial heap capacity.
    pub fn try_new(
        spec: &TopKSpec,
        num_key_cols: usize,
        aggs: &'a [AggKind],
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        Self::try_new_with_cols(
            spec.limit,
            &spec.sort_cols,
            num_key_cols,
            aggs,
            tracked,
            base_bytes,
        )
    }

    /// Creates a new [`StreamingTopK`] selector from a borrowed `sort_cols`
    /// slice without requiring a heap-allocated [`TopKSpec`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` cannot admit the initial heap capacity.
    pub fn try_new_with_cols(
        limit: usize,
        sort_cols: &[TopKSortCol],
        num_key_cols: usize,
        aggs: &'a [AggKind],
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        let cap = if limit == 0 {
            0
        } else {
            limit.min(INITIAL_HEAP_PREALLOC_CAP)
        };
        let num_sort_cols = sort_cols.len();
        let num_aggs = aggs.len();
        let meta_bytes = if num_sort_cols > INLINE_SORT_COLS {
            num_sort_cols.saturating_mul(size_of::<TopKSortCol>() + size_of::<SortColKind>())
        } else {
            0
        };
        let init_bytes = cap
            .saturating_mul(size_of::<K>())
            .saturating_add(
                cap.saturating_mul(num_aggs)
                    .saturating_mul(size_of::<AccSlot>()),
            )
            .saturating_add(
                cap.saturating_mul(num_sort_cols)
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(meta_bytes);
        tracked.sync(base_bytes.saturating_add(init_bytes))?;
        let default_col = TopKSortCol {
            output_col: 0,
            descending: false,
            nulls_first: false,
        };
        Ok(Self {
            limit,
            num_key_cols,
            aggs,
            sort_cols: InlineCols::from_slice(sort_cols, default_col),
            sort_kinds: InlineCols::filled(num_sort_cols, SortColKind::Unknown),
            fast_gate: FastNumericGate::new_from_cols(limit, sort_cols, num_key_cols, aggs),
            keys: if cap > 0 {
                Vec::with_capacity(cap)
            } else {
                Vec::new()
            },
            flat_slots: if cap > 0 && num_aggs > 0 {
                Vec::with_capacity(cap.saturating_mul(num_aggs))
            } else {
                Vec::new()
            },
            sort_vals: if cap > 0 && num_sort_cols > 0 {
                Vec::with_capacity(cap.saturating_mul(num_sort_cols))
            } else {
                Vec::new()
            },
            sort_nulls: Vec::new(),
            null_inline: 0,
            byte_arena: Vec::new(),
            live_arena_bytes: 0,
            resolve_scratch: None,
        })
    }

    /// Returns the actual current capacity of the backing heap `keys` buffer.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn keys_capacity(&self) -> usize {
        self.keys.capacity()
    }

    /// Estimates total heap bytes retained by this selector's bounded heap.
    #[must_use]
    pub fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<K>())
            .saturating_add(
                self.flat_slots
                    .capacity()
                    .saturating_mul(size_of::<AccSlot>()),
            )
            .saturating_add(self.sort_vals.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.sort_nulls.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.byte_arena.capacity())
            .saturating_add(self.sort_cols.heap_bytes())
            .saturating_add(self.sort_kinds.heap_bytes())
    }

    /// Resets this selector for a new `spec` while reusing its already
    /// allocated `keys`, `flat_slots`, `sort_vals`, and `byte_arena` buffers
    /// whenever capacity suffices.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` cannot admit additional capacity required for `spec.limit`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reset_for_spec(
        &mut self,
        spec: &TopKSpec,
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        self.reset_with_cols(spec.limit, &spec.sort_cols, tracked, base_bytes)
    }

    /// Resets this selector for a new `(limit, sort_cols)` slice while reusing
    /// its already allocated buffers whenever capacity suffices.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` cannot admit additional capacity required for `limit`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reset_with_cols(
        &mut self,
        limit: usize,
        sort_cols: &[TopKSortCol],
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let cap = if limit == 0 {
            0
        } else {
            limit.min(INITIAL_HEAP_PREALLOC_CAP)
        };
        let num_sort_cols = sort_cols.len();
        let num_aggs = self.aggs.len();
        self.keys.clear();
        self.flat_slots.clear();
        self.sort_vals.clear();
        self.sort_nulls.clear();
        self.null_inline = 0;
        self.byte_arena.clear();
        self.live_arena_bytes = 0;
        self.limit = limit;
        let default_col = TopKSortCol {
            output_col: 0,
            descending: false,
            nulls_first: false,
        };
        self.sort_cols = InlineCols::from_slice(sort_cols, default_col);
        self.sort_kinds = InlineCols::filled(num_sort_cols, SortColKind::Unknown);
        self.fast_gate =
            FastNumericGate::new_from_cols(limit, sort_cols, self.num_key_cols, self.aggs);

        let add_keys = cap.saturating_sub(self.keys.capacity());
        let need_slots = cap.saturating_mul(num_aggs);
        let add_slots = need_slots.saturating_sub(self.flat_slots.capacity());
        let need_vals = cap.saturating_mul(num_sort_cols);
        let add_vals = need_vals.saturating_sub(self.sort_vals.capacity());
        if add_keys > 0 || add_slots > 0 || add_vals > 0 {
            let extra = add_keys
                .saturating_mul(size_of::<K>())
                .saturating_add(add_slots.saturating_mul(size_of::<AccSlot>()))
                .saturating_add(add_vals.saturating_mul(size_of::<u64>()));
            tracked.sync(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(extra),
            )?;
            if add_keys > 0 {
                self.keys.reserve_exact(cap);
            }
            if add_slots > 0 {
                self.flat_slots.reserve_exact(need_slots);
            }
            if add_vals > 0 {
                self.sort_vals.reserve_exact(need_vals);
            }
        }
        tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))
    }

    /// Returns whether sort column `col` of heap entry `entry` is SQL `NULL`.
    #[inline]
    fn is_sort_null(&self, entry: usize, col: usize) -> bool {
        let bit = entry * self.sort_cols.as_slice().len() + col;
        if bit < 64 {
            return ((self.null_inline >> bit) & 1) != 0;
        }
        if self.sort_nulls.is_empty() {
            return false;
        }
        let word = (bit - 64) >> 6;
        word < self.sort_nulls.len() && ((self.sort_nulls[word] >> ((bit - 64) & 63)) & 1) != 0
    }

    /// Sets the null bit for `(entry, col)` in `null_inline` or `sort_nulls`.
    #[inline]
    fn set_sort_null(&mut self, entry: usize, col: usize, is_null: bool) {
        let num_sort_cols = self.sort_cols.as_slice().len();
        let bit = entry * num_sort_cols + col;
        if bit < 64 {
            let mask = 1_u64 << bit;
            if is_null {
                self.null_inline |= mask;
            } else {
                self.null_inline &= !mask;
            }
            return;
        }
        if !is_null && self.sort_nulls.is_empty() {
            return;
        }
        let rel = bit - 64;
        let word = rel >> 6;
        if word >= self.sort_nulls.len() {
            let total_bits = self
                .keys
                .capacity()
                .max(entry + 1)
                .saturating_mul(num_sort_cols)
                .saturating_sub(64);
            let words = total_bits.div_ceil(64).max(word + 1);
            self.sort_nulls.resize(words, 0);
        }
        let mask = 1_u64 << (rel & 63);
        if is_null {
            self.sort_nulls[word] |= mask;
        } else {
            self.sort_nulls[word] &= !mask;
        }
    }

    /// Compares heap entries `a` and `b` across all configured sort columns.
    #[inline]
    fn cmp_entries(&self, a: usize, b: usize) -> Ordering {
        let cols = self.sort_cols.as_slice();
        let kinds = self.sort_kinds.as_slice();
        let n = cols.len();
        let a_base = a * n;
        let b_base = b * n;
        for col in 0..n {
            let sc = cols[col];
            let ord = cmp_compact_val(
                kinds[col],
                (self.sort_vals[a_base + col], self.is_sort_null(a, col)),
                (self.sort_vals[b_base + col], self.is_sort_null(b, col)),
                &self.byte_arena,
                sc,
            );
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    }

    /// Swaps heap entries `a` and `b` across all flat SoA buffers.
    #[inline]
    fn swap_entries(&mut self, a: usize, b: usize) {
        if a == b {
            return;
        }
        self.keys.swap(a, b);
        let num_aggs = self.aggs.len();
        if num_aggs == 1 {
            self.flat_slots.swap(a, b);
        } else if num_aggs > 1 {
            let a_base = a * num_aggs;
            let b_base = b * num_aggs;
            for off in 0..num_aggs {
                self.flat_slots.swap(a_base + off, b_base + off);
            }
        }
        let num_sort_cols = self.sort_cols.as_slice().len();
        if num_sort_cols == 1 {
            self.sort_vals.swap(a, b);
        } else if num_sort_cols > 1 {
            let a_base = a * num_sort_cols;
            let b_base = b * num_sort_cols;
            for off in 0..num_sort_cols {
                self.sort_vals.swap(a_base + off, b_base + off);
            }
        }
        if self.null_inline != 0 || !self.sort_nulls.is_empty() {
            for col in 0..num_sort_cols {
                let na = self.is_sort_null(a, col);
                let nb = self.is_sort_null(b, col);
                if na != nb {
                    self.set_sort_null(a, col, nb);
                    self.set_sort_null(b, col, na);
                }
            }
        }
    }

    /// Restores the max-heap property upward from `idx`.
    #[inline]
    fn sift_up(&mut self, mut idx: usize) {
        while idx > 0 {
            let parent = (idx - 1) >> 1;
            if self.cmp_entries(idx, parent) == Ordering::Greater {
                self.swap_entries(idx, parent);
                idx = parent;
            } else {
                break;
            }
        }
    }

    /// Restores the max-heap property downward from `idx` within `0..heap_len`.
    #[inline]
    fn sift_down(&mut self, mut idx: usize, heap_len: usize) {
        loop {
            let left = (idx << 1) + 1;
            if left >= heap_len {
                break;
            }
            let right = left + 1;
            let largest = if right < heap_len && self.cmp_entries(right, left) == Ordering::Greater
            {
                right
            } else {
                left
            };
            if self.cmp_entries(largest, idx) == Ordering::Greater {
                self.swap_entries(idx, largest);
                idx = largest;
            } else {
                break;
            }
        }
    }

    /// Reclaims dead evicted byte-arena slices when dead space exceeds live
    /// bytes so sustained replacement streams stay strictly bounded.
    fn compact_byte_arena(&mut self) {
        let num_sort_cols = self.sort_cols.as_slice().len();
        let kinds = self.sort_kinds.as_slice();
        let mut compacted = Vec::with_capacity(self.live_arena_bytes);
        let n = self.keys.len();
        for entry in 0..n {
            let base = entry * num_sort_cols;
            for (col, &kind) in kinds.iter().enumerate().take(num_sort_cols) {
                if kind == SortColKind::Bytes && !self.is_sort_null(entry, col) {
                    let word = self.sort_vals[base + col];
                    let off = (word >> 32) as usize;
                    let len = (word & 0xFFFF_FFFF) as usize;
                    let new_off = compacted.len() as u64;
                    compacted.extend_from_slice(&self.byte_arena[off..off + len]);
                    self.sort_vals[base + col] = (new_off << 32) | (len as u64);
                }
            }
        }
        self.byte_arena = compacted;
    }

    /// Returns an active [`PrimaryWordThreshold`] when this Top-K heap is at
    /// capacity (`len == limit`) and its primary sort key is an exact integer
    /// aggregate word (`Count*` or signed `Sum(Int*)`).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn primary_word_threshold(&self) -> Option<PrimaryWordThreshold> {
        match self.fast_gate {
            FastNumericGate::Count { active: true, .. } => Some(PrimaryWordThreshold::Count),
            FastNumericGate::SumI64 { active: true, .. } => Some(PrimaryWordThreshold::SumI64),
            _ => None,
        }
    }

    /// Considers one finalized group `(key, slots)` with zero heap allocations
    /// on rejection, charging newly admitted entries against `tracked`.
    ///
    /// When the heap is already full, compares borrowed sort values against
    /// entry `0` (the worst kept entry) first and returns immediately if the
    /// candidate does not beat it.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` hits the pool limit.
    /// Evaluates whether a candidate beats the current worst entry at heap root `0`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if resolving a borrowed string sort column fails.
    #[inline]
    fn beats_worst_candidate<'b>(
        &mut self,
        slots: &[AccSlot],
        key_sort_val: &impl Fn(usize) -> BorrowedSortVal<'b>,
        store: &StrStore<'_>,
    ) -> DataFusionResult<bool> {
        let mut ord = Ordering::Equal;
        for (col, &sc) in self.sort_cols.as_slice().iter().enumerate() {
            let cand =
                eval_borrowed_sort_col(sc, self.num_key_cols, self.aggs, key_sort_val, slots);
            ord = cand.cmp_against_compact(
                (self.sort_vals[col], self.is_sort_null(0, col)),
                &self.byte_arena,
                store,
                &mut self.resolve_scratch,
                (sc.descending, sc.nulls_first),
            )?;
            if ord != Ordering::Equal {
                break;
            }
        }
        Ok(ord == Ordering::Less)
    }

    /// Computes and pre-admits buffer/arena growth required to store one candidate
    /// before mutating heap backing storage.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `tracked` hits the pool limit.
    fn pre_admit_candidate_growth<'b>(
        &mut self,
        full: bool,
        slots: &[AccSlot],
        key_sort_val: &impl Fn(usize) -> BorrowedSortVal<'b>,
        store: &StrStore<'_>,
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<(bool, usize, usize, usize)> {
        let num_sort_cols = self.sort_cols.as_slice().len();
        let mut payload_bytes = 0usize;
        let mut has_null = false;
        for &sc in self.sort_cols.as_slice() {
            let cand =
                eval_borrowed_sort_col(sc, self.num_key_cols, self.aggs, key_sort_val, slots);
            payload_bytes = payload_bytes
                .saturating_add(cand.owned_payload_bytes(store, &mut self.resolve_scratch)?);
            if self.sort_nulls.is_empty() && cand.is_null() {
                has_null = true;
            }
        }

        let growing = !full && self.keys.len() == self.keys.capacity();
        let next_cap = if growing {
            self.keys
                .capacity()
                .saturating_mul(2)
                .max(4)
                .min(self.limit)
        } else {
            self.keys.capacity()
        };
        let extra_vec_bytes = if growing {
            next_cap
                .saturating_mul(size_of::<K>())
                .saturating_add(
                    next_cap
                        .saturating_mul(self.aggs.len())
                        .saturating_mul(size_of::<AccSlot>()),
                )
                .saturating_add(
                    next_cap
                        .saturating_mul(num_sort_cols)
                        .saturating_mul(size_of::<u64>()),
                )
        } else {
            0
        };
        let null_growth_bytes = if (has_null || (!self.sort_nulls.is_empty() && growing))
            && next_cap.saturating_mul(num_sort_cols) > 64
        {
            next_cap
                .saturating_mul(num_sort_cols)
                .saturating_sub(64)
                .div_ceil(64)
                .saturating_mul(size_of::<u64>())
        } else {
            0
        };
        let arena_growth_bytes = if payload_bytes > 0
            && self.byte_arena.len().saturating_add(payload_bytes) > self.byte_arena.capacity()
        {
            self.byte_arena
                .len()
                .saturating_add(payload_bytes)
                .max(self.byte_arena.capacity().saturating_mul(2))
        } else {
            0
        };
        let growth_peak = extra_vec_bytes
            .saturating_add(null_growth_bytes)
            .saturating_add(arena_growth_bytes);
        if growth_peak > 0 {
            tracked.sync(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(growth_peak),
            )?;
        }
        Ok((growing, next_cap, payload_bytes, growth_peak))
    }

    /// Replaces the evicted root entry `0` in a full heap and restores heap order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if encoding a string sort value fails.
    fn replace_worst_candidate<'b>(
        &mut self,
        key: K,
        slots: &[AccSlot],
        key_sort_val: &impl Fn(usize) -> BorrowedSortVal<'b>,
        store: &StrStore<'_>,
    ) -> DataFusionResult<()> {
        let num_sort_cols = self.sort_cols.as_slice().len();
        for col in 0..num_sort_cols {
            if self.sort_kinds.as_slice()[col] == SortColKind::Bytes && !self.is_sort_null(0, col) {
                let len = (self.sort_vals[col] & 0xFFFF_FFFF) as usize;
                self.live_arena_bytes = self.live_arena_bytes.saturating_sub(len);
            }
        }
        self.keys[0] = key;
        let num_aggs = self.aggs.len();
        if num_aggs > 0 {
            self.flat_slots[..num_aggs].copy_from_slice(&slots[..num_aggs]);
        }
        for col in 0..num_sort_cols {
            let sc = self.sort_cols.as_slice()[col];
            let cand =
                eval_borrowed_sort_col(sc, self.num_key_cols, self.aggs, key_sort_val, slots);
            let kind = cand.col_kind();
            if self.sort_kinds.as_slice()[col] == SortColKind::Unknown {
                self.sort_kinds.as_mut_slice()[col] = kind;
            }
            let (word, is_null, added) =
                cand.encode_into_arena(store, &mut self.resolve_scratch, &mut self.byte_arena)?;
            self.sort_vals[col] = word;
            self.set_sort_null(0, col, is_null);
            self.live_arena_bytes = self.live_arena_bytes.saturating_add(added);
        }
        let len = self.keys.len();
        self.sift_down(0, len);
        Ok(())
    }

    /// Appends a candidate to a non-full heap (reserving pre-admitted capacity
    /// when `growing` is true) and restores heap order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if encoding a string sort value fails.
    fn append_candidate<'b>(
        &mut self,
        key: K,
        slots: &[AccSlot],
        key_sort_val: &impl Fn(usize) -> BorrowedSortVal<'b>,
        store: &StrStore<'_>,
        growing_cap: Option<usize>,
    ) -> DataFusionResult<()> {
        let num_sort_cols = self.sort_cols.as_slice().len();
        if let Some(next_cap) = growing_cap {
            let add_keys = next_cap.saturating_sub(self.keys.len());
            self.keys.reserve_exact(add_keys);
            let num_aggs = self.aggs.len();
            if num_aggs > 0 {
                let add_slots = next_cap
                    .saturating_mul(num_aggs)
                    .saturating_sub(self.flat_slots.len());
                self.flat_slots.reserve_exact(add_slots);
            }
            if num_sort_cols > 0 {
                let add_vals = next_cap
                    .saturating_mul(num_sort_cols)
                    .saturating_sub(self.sort_vals.len());
                self.sort_vals.reserve_exact(add_vals);
            }
        }
        let entry_idx = self.keys.len();
        self.keys.push(key);
        if !self.aggs.is_empty() {
            self.flat_slots.extend_from_slice(&slots[..self.aggs.len()]);
        }
        for col in 0..num_sort_cols {
            let sc = self.sort_cols.as_slice()[col];
            let cand =
                eval_borrowed_sort_col(sc, self.num_key_cols, self.aggs, key_sort_val, slots);
            let kind = cand.col_kind();
            if self.sort_kinds.as_slice()[col] == SortColKind::Unknown {
                self.sort_kinds.as_mut_slice()[col] = kind;
            }
            let (word, is_null, added) =
                cand.encode_into_arena(store, &mut self.resolve_scratch, &mut self.byte_arena)?;
            self.sort_vals.push(word);
            self.set_sort_null(entry_idx, col, is_null);
            self.live_arena_bytes = self.live_arena_bytes.saturating_add(added);
        }
        self.sift_up(entry_idx);
        Ok(())
    }

    #[inline]
    pub fn push_candidate<'b>(
        &mut self,
        key: K,
        slots: &[AccSlot],
        key_sort_val: impl Fn(usize) -> BorrowedSortVal<'b>,
        store: &StrStore<'_>,
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if self.limit == 0 || self.fast_gate.fast_reject(slots) {
            return Ok(());
        }
        let num_sort_cols = self.sort_cols.as_slice().len();
        let full = self.keys.len() >= self.limit;
        if full && !self.beats_worst_candidate(slots, &key_sort_val, store)? {
            return Ok(());
        }

        let (growing, next_cap, payload_bytes, growth_peak) = self.pre_admit_candidate_growth(
            full,
            slots,
            &key_sort_val,
            store,
            tracked,
            base_bytes,
        )?;

        if payload_bytes > 0
            && self.byte_arena.len().saturating_add(payload_bytes) > self.byte_arena.capacity()
            && self.byte_arena.len() > self.live_arena_bytes.saturating_mul(2).saturating_add(4096)
        {
            self.compact_byte_arena();
        }

        if full {
            self.replace_worst_candidate(key, slots, &key_sort_val, store)?;
        } else {
            self.append_candidate(
                key,
                slots,
                &key_sort_val,
                store,
                growing.then_some(next_cap),
            )?;
        }

        if self.keys.len() >= self.limit && num_sort_cols > 0 {
            let worst_word = self.sort_vals[0];
            let worst_null = self.is_sort_null(0, 0);
            self.fast_gate
                .update_from_worst_compact(worst_word, worst_null);
        }
        if growth_peak > 0 {
            tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(())
    }

    /// Finalizes and returns the selected `(Vec<K>, Vec<AccSlot>)` in sorted
    /// order without allocating additional output vectors.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `tracked` rejects
    /// reservation updates.
    #[cfg(test)]
    pub fn finish(
        self,
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<(Vec<K>, Vec<AccSlot>)> {
        self.finish_cancellable(tracked, base_bytes, None)
    }

    /// Finalizes the heap in place so `self.keys()` and `self.flat_slots()` are
    /// ordered best-to-worst while retaining buffer capacities for reuse via
    /// [`Self::reset_for_spec`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    pub fn sort_in_place(&mut self, cancel: Option<&CancellationToken>) -> DataFusionResult<&[K]> {
        const POLL_MASK: usize = 4095;
        let n = self.keys.len();
        for (steps, end) in (1..n).rev().enumerate() {
            if (steps & POLL_MASK) == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            self.swap_entries(0, end);
            self.sift_down(0, end);
        }
        Ok(&self.keys)
    }

    /// Finalizes and returns the selected `(Vec<K>, Vec<AccSlot>)` in sorted
    /// order via in-place heapsort (zero output allocation), polling `cancel`
    /// every 4,096 entries during the sort.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    pub fn finish_cancellable(
        mut self,
        _tracked: &mut FusedReservation,
        _base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(Vec<K>, Vec<AccSlot>)> {
        let _ = self.sort_in_place(cancel)?;
        Ok((self.keys, self.flat_slots))
    }
}

/// Evaluates one [`TopKSortCol`] to a zero-allocation [`BorrowedSortVal`].
#[inline]
pub(crate) fn eval_borrowed_sort_col<'b>(
    sc: TopKSortCol,
    num_key_cols: usize,
    aggs: &[AggKind],
    key_sort_val: &impl Fn(usize) -> BorrowedSortVal<'b>,
    slots: &[AccSlot],
) -> BorrowedSortVal<'b> {
    if sc.output_col < num_key_cols {
        key_sort_val(sc.output_col)
    } else {
        let agg_idx = sc.output_col - num_key_cols;
        let kind = &aggs[agg_idx];
        let slot = slots[agg_idx];
        match kind {
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                BorrowedSortVal::German(GermanStr::from_u64_pair(slot.lo, slot.hi))
            }
            _ if kind.is_float() => BorrowedSortVal::F64(slot.final_f64_opt(kind)),
            _ if kind.is_unsigned_u64() => BorrowedSortVal::U64(slot.final_u64_opt(kind)),
            _ => BorrowedSortVal::I64(slot.final_i64_opt(kind)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    #[test]
    fn streaming_top_k_selects_top_counts_with_secondary_tie_order() {
        let aggs = [AggKind::CountStar];
        let spec = TopKSpec {
            limit: 2,
            sort_cols: vec![
                TopKSortCol {
                    output_col: 1,
                    descending: true,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 0,
                    descending: false,
                    nulls_first: false,
                },
            ],
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let mut tracked = FusedReservation::new("top_k_test", &pool);
        let store = StrStore::new(&[], &[]);
        let mut topk =
            StreamingTopK::<i64>::try_new(&spec, 1, &aggs, &mut tracked, 0).expect("create topk");

        for (k, cnt) in [(30_i64, 5_u64), (10, 5), (20, 5), (40, 2), (5, 10)] {
            let slots = [AccSlot { lo: cnt, hi: 0 }];
            topk.push_candidate(
                k,
                &slots,
                |_| BorrowedSortVal::I64(Some(k)),
                &store,
                &mut tracked,
                0,
            )
            .expect("admit candidate");
        }
        assert!(topk.primary_word_threshold().is_some());
        let (keys, slots) = topk.finish(&mut tracked, 0).expect("finish topk");
        assert_eq!(keys, vec![5, 10]);
        assert_eq!(slots[0].lo, 10);
        assert_eq!(slots[1].lo, 5);
        drop(tracked);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn streaming_top_k_limit_zero_retains_nothing() {
        let aggs = [AggKind::CountStar];
        let spec = TopKSpec {
            limit: 0,
            sort_cols: vec![TopKSortCol {
                output_col: 1,
                descending: true,
                nulls_first: false,
            }],
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
        let mut tracked = FusedReservation::new("top_k_zero_test", &pool);
        let store = StrStore::new(&[], &[]);
        let mut topk = StreamingTopK::<i64>::try_new(&spec, 1, &aggs, &mut tracked, 0)
            .expect("create zero topk");
        topk.push_candidate(
            1,
            &[AccSlot { lo: 99, hi: 0 }],
            |_| BorrowedSortVal::I64(Some(1)),
            &store,
            &mut tracked,
            0,
        )
        .expect("limit 0 no-op");
        let (keys, slots) = topk.finish(&mut tracked, 0).expect("finish zero topk");
        assert!(keys.is_empty());
        assert!(slots.is_empty());
        drop(tracked);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn streaming_top_k_borrowed_slice_tie_order_and_nulls_first() {
        let aggs = [AggKind::CountStar];
        let spec = TopKSpec {
            limit: 2,
            sort_cols: vec![
                TopKSortCol {
                    output_col: 1,
                    descending: true,
                    nulls_first: false,
                },
                TopKSortCol {
                    output_col: 0,
                    descending: false,
                    nulls_first: true,
                },
            ],
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let mut tracked = FusedReservation::new("top_k_slice_test", &pool);
        let store = StrStore::new(&[], &[]);
        let mut topk = StreamingTopK::<usize>::try_new(&spec, 1, &aggs, &mut tracked, 0)
            .expect("create slice topk");

        let candidates: [(usize, Option<&[u8]>, u64); 5] = [
            (0, Some(b"zeta"), 5),
            (1, Some(b"alpha"), 5),
            (2, None, 5),
            (3, Some(b"beta"), 1),
            (4, Some(b"gamma"), 9),
        ];
        for (slot, bytes, cnt) in candidates {
            let acc = [AccSlot { lo: cnt, hi: 0 }];
            topk.push_candidate(
                slot,
                &acc,
                |_| BorrowedSortVal::Slice(bytes),
                &store,
                &mut tracked,
                0,
            )
            .expect("admit slice candidate");
        }
        let (keys, slots) = topk.finish(&mut tracked, 0).expect("finish slice topk");
        // Top 2: slot 4 ("gamma", 9) then slot 2 (NULL, 5) due to NULLS FIRST.
        assert_eq!(keys, vec![4, 2]);
        assert_eq!(slots[0].lo, 9);
        assert_eq!(slots[1].lo, 5);
        drop(tracked);
        assert_eq!(pool.reserved(), 0);
    }

    #[test]
    fn streaming_top_k_remains_bounded_above_1024_and_pre_admits_before_alloc() {
        let aggs = [AggKind::CountStar];
        let spec = TopKSpec {
            limit: 1_500,
            sort_cols: vec![TopKSortCol {
                output_col: 1,
                descending: true,
                nulls_first: false,
            }],
        };
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut tracked = FusedReservation::new("top_k_large_limit", &pool);
        let store = StrStore::new(&[], &[]);
        let mut topk = StreamingTopK::<usize>::try_new(&spec, 1, &aggs, &mut tracked, 0)
            .expect("create large topk");

        for i in 0..5_000_usize {
            let acc = [AccSlot {
                lo: i as u64,
                hi: 0,
            }];
            topk.push_candidate(
                i,
                &acc,
                |_| BorrowedSortVal::I64(Some(i64::try_from(i).expect("index fits i64"))),
                &store,
                &mut tracked,
                0,
            )
            .expect("admit candidate");
            assert!(
                topk.keys.len() <= 1_500,
                "heap must remain bounded to limit=1500, got {}",
                topk.keys.len()
            );
        }
        assert!(topk.primary_word_threshold().is_some());
        let (keys, slots) = topk.finish(&mut tracked, 0).expect("finish large topk");
        assert_eq!(keys.len(), 1_500);
        assert_eq!(keys[0], 4_999);
        assert_eq!(slots[0].lo, 4_999);
        assert_eq!(keys[1_499], 3_500);
        drop(tracked);
        assert_eq!(pool.reserved(), 0);

        // Tight pool must fail pre-admission BEFORE allocating the initial heap.
        let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
        let mut tight_res = FusedReservation::new("top_k_tight", &tight);
        let err = StreamingTopK::<usize>::try_new(
            &TopKSpec {
                limit: 2,
                sort_cols: vec![TopKSortCol {
                    output_col: 1,
                    descending: true,
                    nulls_first: false,
                }],
            },
            1,
            &aggs,
            &mut tight_res,
            0,
        )
        .err()
        .expect("tight pool must refuse before allocation");
        assert!(matches!(
            err,
            datafusion::error::DataFusionError::ResourcesExhausted(_)
        ));
        drop(tight_res);
        assert_eq!(tight.reserved(), 0);
    }
}
