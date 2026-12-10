//! Streaming Top-K candidate ordering and bounded selection for `oracle/fused/`.
//!
//! Provides bounded heap selection ([`StreamingTopK`]), primary-column fast
//! numeric rejection ([`FastNumericGate`]), and zero-allocation borrowed
//! candidate comparison ([`BorrowedSortVal`]) charged against DataFusion's
//! `MemoryPool` through [`super::memory::FusedReservation`].

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;

use super::memory::FusedReservation;
use crate::oracle::vortex_engine::agg_state::{AccSlot, AggKind};
use crate::oracle::vortex_engine::german_str::{GermanStr, StrStore};

/// Maximum upfront heap capacity pre-allocated when constructing
/// [`StreamingTopK`]; larger limits still remain strictly bounded to `limit`
/// entries and grow lazily on demand.
const INITIAL_HEAP_PREALLOC_CAP: usize = 1024;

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
    /// Borrowed UTF-8/binary byte slice (zero allocation on rejection).
    Slice(Option<&'a [u8]>),
    /// Borrowed [`GermanStr`] handle resolved via [`StrStore`].
    German(GermanStr),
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
            (Self::Slice(a), SortKeyVal::Bytes(b)) => {
                cmp_opt(a, b.as_deref(), descending, nulls_first, Ord::cmp)
            }
            (Self::German(gs), SortKeyVal::Bytes(b)) => store.with_bytes(gs, |a| {
                cmp_opt(a, b.as_deref(), descending, nulls_first, Ord::cmp)
            }),
            _ => Ordering::Equal,
        }
    }

    /// Returns the owned byte payload length when materialized into a
    /// [`SortKeyVal`].
    #[inline]
    fn owned_payload_bytes(self, store: &StrStore<'_>) -> usize {
        match self {
            Self::I64(_) | Self::U64(_) | Self::F64(_) => 0,
            Self::Slice(opt) => opt.map_or(0, <[u8]>::len),
            Self::German(gs) => store.with_bytes(gs, |opt| opt.map_or(0, <[u8]>::len)),
        }
    }

    /// Materializes an owned [`SortKeyVal`] (called only when a candidate is admitted).
    #[inline]
    fn into_owned(self, store: &StrStore<'_>) -> SortKeyVal {
        match self {
            Self::I64(v) => SortKeyVal::I64(v),
            Self::U64(v) => SortKeyVal::U64(v),
            Self::F64(v) => SortKeyVal::F64(v),
            Self::Slice(opt) => SortKeyVal::Bytes(opt.map(<[u8]>::to_vec)),
            Self::German(gs) => {
                store.with_bytes(gs, |opt| SortKeyVal::Bytes(opt.map(<[u8]>::to_vec)))
            }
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
        if spec.limit == 0 || spec.sort_cols.is_empty() {
            return Self::None;
        }
        let sc = spec.sort_cols[0];
        if sc.output_col < num_key_cols {
            return Self::None;
        }
        let agg_idx = sc.output_col - num_key_cols;
        let has_tiebreaker = spec.sort_cols.len() > 1;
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
/// Always retains at most `limit` entries in a bounded max-heap for every
/// admitted `limit`, pre-admitting entry and heap capacity growth against
/// [`FusedReservation`] before allocating. Rejected candidates perform zero
/// heap allocations.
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
    /// Bounded max-heap (worst kept entry on top) retaining at most `limit` entries.
    heap: BinaryHeap<HeapEntry<K>>,
    /// Heap bytes owned by entries currently held in `heap`.
    retained_bytes: usize,
}

impl<'a, K> StreamingTopK<'a, K> {
    /// Creates a new [`StreamingTopK`] selector for `spec`, pre-admitting the
    /// initial bounded heap and sort-column metadata against `tracked` before
    /// allocating.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` cannot admit the initial heap capacity.
    pub(crate) fn try_new(
        spec: &TopKSpec,
        num_key_cols: usize,
        aggs: &'a [AggKind],
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        let cap = if spec.limit == 0 {
            0
        } else {
            spec.limit.min(INITIAL_HEAP_PREALLOC_CAP).saturating_add(1)
        };
        let init_bytes = cap
            .saturating_mul(size_of::<HeapEntry<K>>())
            .saturating_add(
                spec.sort_cols
                    .len()
                    .saturating_mul(size_of::<TopKSortCol>()),
            );
        tracked.sync(base_bytes.saturating_add(init_bytes))?;
        Ok(Self {
            limit: spec.limit,
            num_key_cols,
            aggs,
            sort_cols: Arc::from(spec.sort_cols.as_slice()),
            fast_gate: FastNumericGate::new(spec, num_key_cols, aggs),
            heap: BinaryHeap::with_capacity(cap),
            retained_bytes: 0,
        })
    }

    /// Estimates total heap bytes retained by this selector's bounded heap.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.retained_bytes.saturating_add(
            self.heap
                .capacity()
                .saturating_mul(size_of::<HeapEntry<K>>()),
        )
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
        if self.heap.len() >= self.limit
            && let Some(worst) = self.heap.peek()
        {
            let mut ord = Ordering::Equal;
            for (sc, worst_val) in self.sort_cols.iter().zip(&worst.sort_vals) {
                let cand =
                    eval_borrowed_sort_col(*sc, self.num_key_cols, self.aggs, &key_sort_val, slots);
                ord = cand.cmp_against(worst_val, store, sc.descending, sc.nulls_first);
                if ord != Ordering::Equal {
                    break;
                }
            }
            if ord != Ordering::Less {
                return Ok(());
            }
        }

        // Pre-admit projected entry and heap backing growth BEFORE allocating
        // `sort_vals`, `slots`, or pushing into `self.heap`.
        let payload_bytes: usize = self
            .sort_cols
            .iter()
            .map(|sc| {
                eval_borrowed_sort_col(*sc, self.num_key_cols, self.aggs, &key_sort_val, slots)
                    .owned_payload_bytes(store)
            })
            .sum();
        let entry_est = self
            .sort_cols
            .len()
            .saturating_mul(size_of::<SortKeyVal>())
            .saturating_add(slots.len().saturating_mul(size_of::<AccSlot>()))
            .saturating_add(payload_bytes);
        let heap_growing = self.heap.len() < self.limit && self.heap.len() == self.heap.capacity();
        let projected_heap_cap = if heap_growing {
            self.heap.capacity().saturating_mul(2).max(4)
        } else {
            self.heap.capacity()
        };
        let heap_bytes = if heap_growing {
            self.heap
                .capacity()
                .saturating_add(projected_heap_cap)
                .saturating_mul(size_of::<HeapEntry<K>>())
        } else {
            projected_heap_cap.saturating_mul(size_of::<HeapEntry<K>>())
        };
        let projected_total = base_bytes
            .saturating_add(self.retained_bytes)
            .saturating_add(entry_est)
            .saturating_add(heap_bytes);
        tracked.sync(projected_total)?;

        if self.heap.len() >= self.limit
            && let Some(evicted) = self.heap.pop()
        {
            self.retained_bytes = self.retained_bytes.saturating_sub(evicted.owned_bytes());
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
        self.heap.push(entry);
        if self.heap.len() >= self.limit
            && let Some(worst) = self.heap.peek()
        {
            self.fast_gate.update_from_worst(&worst.sort_vals[0]);
        }
        tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))
    }

    /// Finalizes and returns the selected `(Vec<K>, Vec<AccSlot>)` in sorted
    /// order, pre-admitting the output vectors against `tracked` before
    /// allocating while the sorted heap entries are still live.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `tracked` cannot
    /// admit the output key and slot vectors.
    #[cfg(test)]
    pub(crate) fn finish(
        self,
        tracked: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<(Vec<K>, Vec<AccSlot>)> {
        self.finish_cancellable(tracked, base_bytes, None)
    }

    /// Finalizes and returns the selected `(Vec<K>, Vec<AccSlot>)` in sorted
    /// order, pre-admitting the output vectors against `tracked` before
    /// allocating and polling `cancel` every 4,096 entries during heap drain
    /// and reversal.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `tracked` cannot
    /// admit the output key and slot vectors, or [`DataFusionError::Execution`]
    /// if `cancel` is triggered.
    pub(crate) fn finish_cancellable(
        mut self,
        tracked: &mut FusedReservation,
        base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(Vec<K>, Vec<AccSlot>)> {
        const POLL_MASK: usize = 4095;
        let n = self.heap.len();
        let num_aggs = self.aggs.len();
        let out_bytes = n.saturating_mul(size_of::<K>()).saturating_add(
            n.saturating_mul(num_aggs)
                .saturating_mul(size_of::<AccSlot>()),
        );
        tracked.sync(
            base_bytes
                .saturating_add(self.allocated_bytes())
                .saturating_add(out_bytes),
        )?;
        let mut keys = Vec::with_capacity(n);
        let mut flat_slots = Vec::with_capacity(n.saturating_mul(num_aggs));
        let mut popped = 0usize;
        while let Some(e) = self.heap.pop() {
            if (popped & POLL_MASK) == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            popped += 1;
            keys.push(e.key);
            flat_slots.extend_from_slice(&e.slots);
        }
        // `BinaryHeap::pop` yields worst-to-best; reverse into best-to-worst
        // order while maintaining the 4,096-entry cancellation poll bound.
        let half = n / 2;
        for i in 0..half {
            if (i & POLL_MASK) == 0 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let j = n - 1 - i;
            keys.swap(i, j);
            if num_aggs == 1 {
                flat_slots.swap(i, j);
            } else if num_aggs > 1 {
                let a = i * num_aggs;
                let b = j * num_aggs;
                for off in 0..num_aggs {
                    flat_slots.swap(a + off, b + off);
                }
            }
        }
        Ok((keys, flat_slots))
    }
}

/// Evaluates one [`TopKSortCol`] to a zero-allocation [`BorrowedSortVal`].
#[inline]
fn eval_borrowed_sort_col<'b>(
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
                topk.heap.len() <= 1_500,
                "heap must remain bounded to limit=1500, got {}",
                topk.heap.len()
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
