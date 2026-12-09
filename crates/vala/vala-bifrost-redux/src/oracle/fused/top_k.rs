//! Streaming Top-K candidate ordering and bounded selection for `oracle/fused/`.
//!
//! Provides bounded heap selection ([`StreamingTopK`]), primary-column fast
//! numeric rejection ([`FastNumericGate`] / [`PrimaryWordThreshold`]), and
//! zero-allocation borrowed candidate comparison ([`BorrowedSortVal`]) charged
//! against DataFusion's `MemoryPool` through [`super::memory::FusedReservation`].

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::error::Result as DataFusionResult;

use super::memory::FusedReservation;
use crate::oracle::vortex_engine::agg_state::{AccSlot, AccWordLayout, AggKind};
use crate::oracle::vortex_engine::german_str::{GermanStr, StrStore};
use crate::oracle::vortex_engine::key_layout::{FixedPlusStrOutputSlot, KeyLayout};

/// Maximum `LIMIT K` that uses the bounded streaming heap; larger limits use
/// `select_nth_unstable_by`.
pub(crate) const TOP_K_HEAP_LIMIT: usize = 1024;

/// Sort specification for one column inside a pushed-down `SortExec(fetch = K)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopKSortCol {
    /// Column index in the fused aggregate output schema.
    pub(crate) output_col: usize,
    /// `true` for `DESC`, `false` for `ASC`.
    pub(crate) descending: bool,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
    pub(crate) nulls_first: bool,
}

/// Pushed-down local Top-K specification (`SortExec(fetch = Some(K))` directly
/// above the aggregate, never crossing `FilterExec`/`HAVING`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopKSpec {
    /// Maximum number of rows each output partition must emit.
    pub(crate) limit: usize,
    /// Ordered sort keys referencing output schema columns.
    pub(crate) sort_cols: Vec<TopKSortCol>,
}

impl TopKSpec {
    /// Returns `true` when any sort column references a variable-length string
    /// or binary group key column in `layout`.
    #[must_use]
    pub(crate) fn sorts_on_str_key(&self, layout: &KeyLayout) -> bool {
        match layout {
            KeyLayout::GermanStr(_) => self.sort_cols.iter().any(|c| c.output_col == 0),
            KeyLayout::FixedPlusStr(schema) => self.sort_cols.iter().any(|c| {
                matches!(
                    schema.output_order.get(c.output_col),
                    Some(FixedPlusStrOutputSlot::Str)
                )
            }),
            KeyLayout::RowBytes(_) => true,
            KeyLayout::Empty
            | KeyLayout::FixedU32(_)
            | KeyLayout::FixedU64(_)
            | KeyLayout::FixedU128(_) => false,
        }
    }
}

/// One comparable sort value extracted from a group's key or final aggregate slot.
#[derive(Clone, Debug)]
pub(crate) enum SortKeyVal {
    /// Signed 64-bit integer (or `COUNT`).
    I64(Option<i64>),
    /// Unsigned 64-bit integer (`UInt64`).
    U64(Option<u64>),
    /// 64-bit floating-point (or `AVG`).
    F64(Option<f64>),
    /// Owned UTF-8/binary bytes (only materialized when admitted into the Top-K heap).
    Bytes(Option<Vec<u8>>),
}

impl SortKeyVal {
    /// Compares two [`SortKeyVal`]s according to `descending` and `nulls_first`.
    #[inline]
    #[must_use]
    pub(crate) fn cmp_with(&self, other: &Self, descending: bool, nulls_first: bool) -> Ordering {
        match (self, other) {
            (Self::I64(a), Self::I64(b)) => {
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, Ord::cmp)
            }
            (Self::U64(a), Self::U64(b)) => {
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, Ord::cmp)
            }
            (Self::F64(a), Self::F64(b)) => {
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, |x, y| {
                    f64::total_cmp(x, y)
                })
            }
            (Self::Bytes(a), Self::Bytes(b)) => cmp_opt(
                a.as_deref(),
                b.as_deref(),
                descending,
                nulls_first,
                Ord::cmp,
            ),
            _ => Ordering::Equal,
        }
    }
}

/// Borrowed view of a candidate sort column compared against an owned [`SortKeyVal`]
/// without allocating owned byte buffers for rejected Top-K candidates.
#[derive(Clone, Copy)]
pub(crate) enum BorrowedSortVal<'a> {
    /// Signed 64-bit integer.
    I64(Option<i64>),
    /// Unsigned 64-bit integer.
    U64(Option<u64>),
    /// 64-bit floating-point.
    F64(Option<f64>),
    /// Borrowed UTF-8/binary bytes or [`GermanStr`] handle resolved via [`StrStore`].
    German(GermanStr),
    /// Direct borrowed byte slice (used by `RowBytes` or pre-resolved strings).
    Slice(Option<&'a [u8]>),
}

impl BorrowedSortVal<'_> {
    /// Compares this borrowed value against an owned [`SortKeyVal`] from the heap.
    #[inline]
    fn cmp_against(
        self,
        other: &SortKeyVal,
        store: &StrStore<'_>,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering {
        match (self, other) {
            (Self::I64(a), SortKeyVal::I64(b)) => {
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, Ord::cmp)
            }
            (Self::U64(a), SortKeyVal::U64(b)) => {
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, Ord::cmp)
            }
            (Self::F64(a), SortKeyVal::F64(b)) => {
                cmp_opt(a.as_ref(), b.as_ref(), descending, nulls_first, |x, y| {
                    f64::total_cmp(x, y)
                })
            }
            (Self::German(gs), SortKeyVal::Bytes(b)) => store.with_bytes(gs, |a| {
                cmp_opt(a, b.as_deref(), descending, nulls_first, Ord::cmp)
            }),
            (Self::Slice(a), SortKeyVal::Bytes(b)) => {
                cmp_opt(a, b.as_deref(), descending, nulls_first, Ord::cmp)
            }
            _ => Ordering::Equal,
        }
    }

    /// Materializes an owned [`SortKeyVal`] (called only when a candidate is admitted).
    #[inline]
    fn into_owned(self, store: &StrStore<'_>) -> SortKeyVal {
        match self {
            Self::I64(v) => SortKeyVal::I64(v),
            Self::U64(v) => SortKeyVal::U64(v),
            Self::F64(v) => SortKeyVal::F64(v),
            Self::German(gs) => {
                store.with_bytes(gs, |opt| SortKeyVal::Bytes(opt.map(<[u8]>::to_vec)))
            }
            Self::Slice(opt) => SortKeyVal::Bytes(opt.map(<[u8]>::to_vec)),
        }
    }
}

/// Compares two optional values according to `descending` and `nulls_first`.
#[inline]
fn cmp_opt<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_inner: impl FnOnce(&T, &T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), None) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(av), Some(bv)) => {
            let ord = cmp_inner(&av, &bv);
            if descending { ord.reverse() } else { ord }
        }
    }
}

/// Entry stored inside [`StreamingTopK`], ordered so the **worst** kept entry
/// sits at the top of the max-heap for O(1) rejection.
struct HeapEntry<K> {
    /// Materialized sort-column values in `sort_cols` order.
    sort_vals: Vec<SortKeyVal>,
    /// Shared sort-column ordering specification used by `Ord`.
    sort_cols: Arc<[TopKSortCol]>,
    /// Retained group key.
    key: K,
    /// Retained finalized accumulator slots for this group.
    slots: Vec<AccSlot>,
}

impl<K> HeapEntry<K> {
    /// Compares two heap entries across all configured sort columns.
    fn cmp_order(&self, other: &Self) -> Ordering {
        for ((a, b), spec) in self
            .sort_vals
            .iter()
            .zip(&other.sort_vals)
            .zip(self.sort_cols.iter())
        {
            let ord = a.cmp_with(b, spec.descending, spec.nulls_first);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    }

    /// Estimates heap bytes retained by this entry's owned `sort_vals` and `slots`.
    fn owned_bytes(&self) -> usize {
        let sort_bytes: usize = self
            .sort_vals
            .iter()
            .map(|v| match v {
                SortKeyVal::Bytes(Some(b)) => b.capacity(),
                _ => 0,
            })
            .sum();
        self.sort_vals.capacity() * size_of::<SortKeyVal>()
            + self.slots.capacity() * size_of::<AccSlot>()
            + sort_bytes
    }
}

impl<K> PartialEq for HeapEntry<K> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_order(other) == Ordering::Equal
    }
}
impl<K> Eq for HeapEntry<K> {}
impl<K> PartialOrd for HeapEntry<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<K> Ord for HeapEntry<K> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_order(other)
    }
}

/// Snapshot of an active integer primary-word rejection threshold exported by
/// [`StreamingTopK::primary_word_threshold`] so Phase 2 can reject strictly
/// worse groups directly on compact word-packed accumulators before unpacking
/// [`AccSlot`]s or entering [`StreamingTopK::push_candidate`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum PrimaryWordThreshold {
    /// 1-word count aggregate (`CountStar`/`Count`/`CountDistinct`).
    Count {
        /// Aggregate index in the fused aggregate spec.
        agg_idx: usize,
        /// `true` for `DESC`, `false` for `ASC`.
        descending: bool,
        /// `true` when secondary sort columns exist (ties fall through).
        has_tiebreaker: bool,
        /// Worst kept `u64` count in the full heap.
        threshold: u64,
    },
    /// 2-word signed `SUM(Int*)` aggregate (`lo = i64 bits`, `hi = has_val`).
    SumI64 {
        /// Aggregate index in the fused aggregate spec.
        agg_idx: usize,
        /// `true` for `DESC`, `false` for `ASC`.
        descending: bool,
        /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`.
        nulls_first: bool,
        /// `true` when secondary sort columns exist (ties fall through).
        has_tiebreaker: bool,
        /// Worst kept `Option<i64>` sum in the full heap.
        threshold: Option<i64>,
    },
}

impl PrimaryWordThreshold {
    /// Returns `true` when a group's compact word-packed accumulator slice `gw`
    /// is strictly worse than (or equal without a tiebreaker to) the heap's
    /// current worst entry and can be skipped without unpacking [`AccSlot`]s.
    #[inline]
    #[must_use]
    pub(crate) fn rejects_words(self, gw: &[u64], word_layout: &AccWordLayout) -> bool {
        match self {
            Self::Count {
                agg_idx,
                descending,
                has_tiebreaker,
                threshold,
            } => {
                let val = gw[word_layout.offsets[agg_idx]];
                match (descending, has_tiebreaker) {
                    (true, false) => val <= threshold,
                    (true, true) => val < threshold,
                    (false, false) => val >= threshold,
                    (false, true) => val > threshold,
                }
            }
            Self::SumI64 {
                agg_idx,
                descending,
                nulls_first,
                has_tiebreaker,
                threshold,
            } => {
                let off = word_layout.offsets[agg_idx];
                let cand = (gw[off + 1] != 0).then(|| gw[off].cast_signed());
                let ord = cmp_opt(cand, threshold, descending, nulls_first, Ord::cmp);
                if has_tiebreaker {
                    ord == Ordering::Greater
                } else {
                    ord != Ordering::Less
                }
            }
        }
    }
}

/// Fast single-register rejection gate on the primary numeric aggregate sort
/// column once [`StreamingTopK`]'s heap is full, rejecting strictly worse
/// groups before constructing [`BorrowedSortVal`] or calling `cmp_against`.
#[derive(Clone, Copy)]
pub(crate) enum FastNumericGate {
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
    /// Builds a [`FastNumericGate`] from `spec`, `num_key_cols`, and `aggs`.
    #[must_use]
    pub(crate) fn new(spec: &TopKSpec, num_key_cols: usize, aggs: &[AggKind]) -> Self {
        if spec.limit == 0 || spec.limit > TOP_K_HEAP_LIMIT || spec.sort_cols.is_empty() {
            return Self::None;
        }
        let sc = spec.sort_cols[0];
        if sc.output_col < num_key_cols {
            return Self::None;
        }
        let agg_idx = sc.output_col - num_key_cols;
        let has_tiebreaker = spec.sort_cols.len() > 1;
        match aggs.get(agg_idx) {
            Some(AggKind::CountStar | AggKind::Count { .. } | AggKind::CountDistinct { .. }) => {
                Self::Count {
                    agg_idx,
                    descending: sc.descending,
                    has_tiebreaker,
                    threshold: 0,
                    active: false,
                }
            }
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

    /// Returns `true` when `slots` is strictly worse than (or equal without a
    /// tiebreaker to) the current worst heap entry and can be rejected immediately.
    #[inline]
    #[must_use]
    pub(crate) fn fast_reject(self, slots: &[AccSlot]) -> bool {
        match self {
            Self::None => false,
            Self::Count {
                agg_idx,
                descending,
                has_tiebreaker,
                threshold,
                active,
            } => {
                if !active {
                    return false;
                }
                let val = slots[agg_idx].lo;
                match (descending, has_tiebreaker) {
                    (true, false) => val <= threshold,
                    (true, true) => val < threshold,
                    (false, false) => val >= threshold,
                    (false, true) => val > threshold,
                }
            }
            Self::SumI64 {
                agg_idx,
                descending,
                nulls_first,
                has_tiebreaker,
                threshold,
                active,
            } => {
                if !active {
                    return false;
                }
                let slot = slots[agg_idx];
                let cand = (slot.hi != 0).then(|| slot.lo.cast_signed());
                let ord = cmp_opt(cand, threshold, descending, nulls_first, Ord::cmp);
                if has_tiebreaker {
                    ord == Ordering::Greater
                } else {
                    ord != Ordering::Less
                }
            }
            Self::AvgF64 {
                agg_idx,
                descending,
                nulls_first,
                has_tiebreaker,
                threshold,
                active,
            } => {
                if !active {
                    return false;
                }
                let slot = slots[agg_idx];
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

    /// Refreshes the cached worst-entry threshold from `worst_primary`.
    #[inline]
    pub(crate) fn update_from_worst(&mut self, worst_primary: &SortKeyVal) {
        match (self, worst_primary) {
            (
                Self::Count {
                    threshold, active, ..
                },
                SortKeyVal::I64(Some(v)),
            ) => {
                *threshold = v.cast_unsigned();
                *active = true;
            }
            (
                Self::SumI64 {
                    threshold, active, ..
                },
                SortKeyVal::I64(opt),
            ) => {
                *threshold = *opt;
                *active = true;
            }
            (
                Self::AvgF64 {
                    threshold, active, ..
                },
                SortKeyVal::F64(opt),
            ) => {
                *threshold = *opt;
                *active = true;
            }
            _ => {}
        }
    }
}

/// Bounded streaming Top-K selector fed directly from Phase 2 sub-buckets so
/// high-cardinality partitions never materialize all `N` groups at once.
///
/// Rejected candidates perform zero heap allocations: they are rejected in a
/// single register comparison via [`FastNumericGate`] when sorting on a numeric
/// aggregate, or compared via borrowed [`BorrowedSortVal`] against `heap.peek()`
/// before cloning `slots` or materializing owned [`SortKeyVal`]s.
pub(crate) struct StreamingTopK<'a, K> {
    /// Maximum number of groups retained by this selector.
    limit: usize,
    /// Number of leading key columns in the aggregate output schema.
    num_key_cols: usize,
    /// Borrowed aggregate kinds aligned with candidate `AccSlot` slices.
    aggs: &'a [AggKind],
    /// Ordered sort-column specifications.
    sort_cols: Arc<[TopKSortCol]>,
    /// Zero-allocation primary-column threshold gate when sorting on a numeric aggregate.
    fast_gate: FastNumericGate,
    /// Bounded max-heap (worst kept entry on top) used when `limit <= TOP_K_HEAP_LIMIT`.
    heap: BinaryHeap<HeapEntry<K>>,
    /// Unbounded staging buffer used when `limit > TOP_K_HEAP_LIMIT`.
    overflow: Vec<HeapEntry<K>>,
    /// Heap bytes owned by entries currently held in `heap` or `overflow`.
    retained_bytes: usize,
}

impl<'a, K> StreamingTopK<'a, K> {
    /// Creates a new [`StreamingTopK`] selector for `spec`.
    #[must_use]
    pub(crate) fn new(spec: &TopKSpec, num_key_cols: usize, aggs: &'a [AggKind]) -> Self {
        let cap = if spec.limit <= TOP_K_HEAP_LIMIT {
            spec.limit.saturating_add(1)
        } else {
            0
        };
        Self {
            limit: spec.limit,
            num_key_cols,
            aggs,
            sort_cols: Arc::from(spec.sort_cols.as_slice()),
            fast_gate: FastNumericGate::new(spec, num_key_cols, aggs),
            heap: BinaryHeap::with_capacity(cap),
            overflow: Vec::new(),
            retained_bytes: 0,
        }
    }

    /// Estimates total heap bytes retained by this selector's heap/overflow storage.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.retained_bytes
            .saturating_add(self.heap.capacity() * size_of::<HeapEntry<K>>())
            .saturating_add(self.overflow.capacity() * size_of::<HeapEntry<K>>())
    }

    /// Returns an active [`PrimaryWordThreshold`] when this Top-K heap is at
    /// capacity (`len == limit`) and its primary sort key is an exact integer
    /// aggregate word (`Count*` or signed `Sum(Int*)`).
    #[inline]
    #[must_use]
    pub(crate) fn primary_word_threshold(&self) -> Option<PrimaryWordThreshold> {
        match self.fast_gate {
            FastNumericGate::Count {
                agg_idx,
                descending,
                has_tiebreaker,
                threshold,
                active: true,
            } => Some(PrimaryWordThreshold::Count {
                agg_idx,
                descending,
                has_tiebreaker,
                threshold,
            }),
            FastNumericGate::SumI64 {
                agg_idx,
                descending,
                nulls_first,
                has_tiebreaker,
                threshold,
                active: true,
            } => Some(PrimaryWordThreshold::SumI64 {
                agg_idx,
                descending,
                nulls_first,
                has_tiebreaker,
                threshold,
            }),
            _ => None,
        }
    }

    /// Considers one finalized group `(key, slots)` with zero heap allocations
    /// on rejection, charging newly admitted entries against `tracked`.
    ///
    /// When the heap is already full (`limit <= TOP_K_HEAP_LIMIT`), compares
    /// borrowed sort values against `heap.peek()` first and returns immediately
    /// if the candidate does not beat the worst kept entry.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` hits the pool limit.
    #[inline]
    pub(crate) fn push_candidate<'b>(
        &mut self,
        key: K,
        slots: &[AccSlot],
        key_sort_val: impl Fn(usize) -> BorrowedSortVal<'b>,
        store: &StrStore<'_>,
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if self.limit == 0 {
            return Ok(());
        }
        if self.fast_gate.fast_reject(slots) {
            return Ok(());
        }
        if self.limit <= TOP_K_HEAP_LIMIT && self.heap.len() >= self.limit {
            if let Some(worst) = self.heap.peek() {
                let mut ord = Ordering::Equal;
                for (sc, worst_val) in self.sort_cols.iter().zip(&worst.sort_vals) {
                    let cand = eval_borrowed_sort_col(
                        *sc,
                        self.num_key_cols,
                        self.aggs,
                        &key_sort_val,
                        slots,
                    );
                    ord = cand.cmp_against(worst_val, store, sc.descending, sc.nulls_first);
                    if ord != Ordering::Equal {
                        break;
                    }
                }
                if ord != Ordering::Less {
                    return Ok(());
                }
            }
            if let Some(evicted) = self.heap.pop() {
                self.retained_bytes = self.retained_bytes.saturating_sub(evicted.owned_bytes());
            }
        }
        let sort_vals: Vec<SortKeyVal> = self
            .sort_cols
            .iter()
            .map(|sc| {
                eval_borrowed_sort_col(*sc, self.num_key_cols, self.aggs, &key_sort_val, slots)
                    .into_owned(store)
            })
            .collect();
        let entry = HeapEntry {
            sort_vals,
            sort_cols: Arc::clone(&self.sort_cols),
            key,
            slots: slots.to_vec(),
        };
        self.retained_bytes = self.retained_bytes.saturating_add(entry.owned_bytes());
        if self.limit <= TOP_K_HEAP_LIMIT {
            self.heap.push(entry);
            if self.heap.len() >= self.limit
                && let Some(worst) = self.heap.peek()
            {
                self.fast_gate.update_from_worst(&worst.sort_vals[0]);
            }
        } else {
            self.overflow.push(entry);
        }
        tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))
    }

    /// Finalizes and returns the selected `(Vec<K>, Vec<AccSlot>)` in sorted order.
    #[must_use]
    pub(crate) fn finish(mut self) -> (Vec<K>, Vec<AccSlot>) {
        let mut entries: Vec<HeapEntry<K>> = if self.limit <= TOP_K_HEAP_LIMIT {
            self.heap.into_sorted_vec()
        } else {
            if self.overflow.len() > self.limit {
                self.overflow
                    .select_nth_unstable_by(self.limit, HeapEntry::cmp_order);
                self.overflow.truncate(self.limit);
            }
            self.overflow.sort_unstable_by(HeapEntry::cmp_order);
            self.overflow
        };
        let n = entries.len();
        let num_aggs = self.aggs.len();
        let mut keys = Vec::with_capacity(n);
        let mut flat_slots = Vec::with_capacity(n * num_aggs);
        for e in entries.drain(..) {
            keys.push(e.key);
            flat_slots.extend_from_slice(&e.slots);
        }
        (keys, flat_slots)
    }
}

/// Evaluates one [`TopKSortCol`] to a zero-allocation [`BorrowedSortVal`].
#[inline]
fn eval_borrowed_sort_col<'a>(
    sc: TopKSortCol,
    num_key_cols: usize,
    aggs: &[AggKind],
    key_sort_val: &impl Fn(usize) -> BorrowedSortVal<'a>,
    slots: &[AccSlot],
) -> BorrowedSortVal<'a> {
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
        let mut topk = StreamingTopK::<i64>::new(&spec, 1, &aggs);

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
        let (keys, slots) = topk.finish();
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
        let mut topk = StreamingTopK::<i64>::new(&spec, 1, &aggs);
        topk.push_candidate(
            1,
            &[AccSlot { lo: 99, hi: 0 }],
            |_| BorrowedSortVal::I64(Some(1)),
            &store,
            &mut tracked,
            0,
        )
        .expect("limit 0 no-op");
        let (keys, slots) = topk.finish();
        assert!(keys.is_empty());
        assert!(slots.is_empty());
        drop(tracked);
        assert_eq!(pool.reserved(), 0);
    }
}
