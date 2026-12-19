//! Streaming Top-K candidate ordering and bounded selection.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::error::Result as DataFusionResult;

use super::agg_state::{AccSlot, AccWordLayout, AggKind};
use super::german_str::{GermanStr, StrStore};
use super::key_layout::KeyLayout;
use super::memory::TrackedReservation;

/// Largest eagerly allocated heap and numeric fast-gate limit.
pub(crate) const TOP_K_HEAP_LIMIT: usize = 1024;

/// Sort specification for one column inside a pushed-down `SortExec(fetch = K)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TopKSortCol {
    /// Column index in [`VortexAggregateExec`]'s output schema.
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
    pub(crate) sort_cols: Arc<[TopKSortCol]>,
}

impl TopKSpec {
    /// A selector spans every recursive leaf, including any null group.
    pub(super) fn bounded(&self, rows: usize) -> std::borrow::Cow<'_, Self> {
        if self.limit <= rows {
            std::borrow::Cow::Borrowed(self)
        } else {
            std::borrow::Cow::Owned(Self {
                limit: rows,
                sort_cols: self.sort_cols.clone(),
            })
        }
    }

    /// Returns `true` when any sort column references a variable-length string
    /// or binary group key column in `layout`.
    pub(crate) fn sorts_on_str_key(&self, layout: &KeyLayout) -> bool {
        match layout {
            KeyLayout::GermanStr(_) => self.sort_cols.iter().any(|c| c.output_col == 0),
            KeyLayout::FixedPlusStr(schema) => self.sort_cols.iter().any(|c| {
                matches!(
                    schema.output_order.get(c.output_col),
                    Some(super::key_layout::FixedPlusStrOutputSlot::Str)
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

/// Fixed-width sort value retained for the merge lifetime. String data stays
/// in the frozen store or in the caller's borrowed slice.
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
    /// Compares this borrowed value against a retained value using the same store.
    ///
    /// # Errors
    /// Propagates lazy dictionary resolution failures.
    #[inline]
    fn cmp_against(
        self,
        other: &Self,
        store: &StrStore<'_>,
        descending: bool,
        nulls_first: bool,
        left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Ordering> {
        Ok(match (self, other) {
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
            (Self::German(a), Self::German(b)) if !a.is_null() && !b.is_null() => {
                let order =
                    store.try_cmp_non_null_with_scratch(a, *b, left_scratch, right_scratch)?;
                if descending { order.reverse() } else { order }
            }
            (Self::German(a), Self::German(b)) => cmp_opt(
                (!a.is_null()).then_some(a),
                (!b.is_null()).then_some(*b),
                descending,
                nulls_first,
                |_, _| Ordering::Equal,
            ),
            (Self::Slice(a), Self::Slice(b)) => cmp_opt(a, *b, descending, nulls_first, Ord::cmp),
            (Self::German(a), Self::Slice(b)) => {
                store.try_with_opt_bytes(a, left_scratch, |a| {
                    cmp_opt(a, *b, descending, nulls_first, Ord::cmp)
                })?
            }
            (Self::Slice(a), Self::German(b)) => {
                store.try_with_opt_bytes(*b, right_scratch, |b| {
                    cmp_opt(a, b, descending, nulls_first, Ord::cmp)
                })?
            }
            _ => Ordering::Equal,
        })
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
struct HeapEntry<'a, K> {
    /// Resolves string handles while heap ordering compares retained keys.
    store: &'a StrStore<'a>,
    /// Materialized sort-column values in `sort_cols` order.
    sort_vals: Vec<BorrowedSortVal<'a>>,
    /// Shared sort-column ordering specification used during comparisons.
    sort_cols: Arc<[TopKSortCol]>,
    /// Retained group key.
    key: K,
    /// Retained finalized accumulator slots for this group.
    slots: Vec<AccSlot>,
}

impl<K> HeapEntry<'_, K> {
    /// Compares two heap entries across all configured sort columns.
    ///
    /// # Errors
    /// Propagates lazy dictionary resolution failures.
    fn cmp_order(
        &self,
        other: &Self,
        left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Ordering> {
        for ((a, b), spec) in self
            .sort_vals
            .iter()
            .zip(&other.sort_vals)
            .zip(self.sort_cols.iter())
        {
            let ord = a.cmp_against(
                b,
                self.store,
                spec.descending,
                spec.nulls_first,
                left_scratch,
                right_scratch,
            )?;
            if ord != Ordering::Equal {
                return Ok(ord);
            }
        }
        Ok(Ordering::Equal)
    }

    /// Counts the two backing allocations. String payloads remain borrowed.
    fn owned_bytes(&self) -> usize {
        self.sort_vals.capacity() * size_of::<BorrowedSortVal<'_>>()
            + self.slots.capacity() * size_of::<AccSlot>()
    }
    /// Restores the worst-first heap after root replacement or extraction.
    ///
    /// # Errors
    /// Propagates lazy dictionary resolution failures.
    fn sift_down(
        heap: &mut [Self],
        left_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<()> {
        let mut i = 0;
        while i < heap.len() / 2 {
            let mut child = 2 * i + 1;
            if child + 1 < heap.len()
                && heap[child + 1]
                    .cmp_order(&heap[child], left_scratch, right_scratch)?
                    .is_gt()
            {
                child += 1;
            }
            if !heap[child]
                .cmp_order(&heap[i], left_scratch, right_scratch)?
                .is_gt()
            {
                break;
            }
            heap.swap(i, child);
            i = child;
        }
        Ok(())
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
        /// Aggregate index in `VortexAggregateExec::aggs`.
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
        /// Aggregate index in `VortexAggregateExec::aggs`.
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
/// column once [`StreamingTopK`]'s heap is full, rejecting >99.99% of groups
/// before constructing [`BorrowedSortVal`] or calling `cmp_against`.
#[derive(Clone, Copy)]
enum FastNumericGate {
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
    fn new(spec: &TopKSpec, num_key_cols: usize, aggs: &[AggKind]) -> Self {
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
    fn fast_reject(self, slots: &[AccSlot]) -> bool {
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
    fn update_from_worst(&mut self, worst_primary: &BorrowedSortVal<'_>) {
        match (self, worst_primary) {
            (
                Self::Count {
                    threshold, active, ..
                },
                BorrowedSortVal::I64(Some(v)),
            ) => {
                *threshold = v.cast_unsigned();
                *active = true;
            }
            (
                Self::SumI64 {
                    threshold, active, ..
                },
                BorrowedSortVal::I64(opt),
            ) => {
                *threshold = *opt;
                *active = true;
            }
            (
                Self::AvgF64 {
                    threshold, active, ..
                },
                BorrowedSortVal::F64(opt),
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
/// aggregate, or compared via borrowed [`BorrowedSortVal`] against `heap.first()`
/// before cloning `slots` or retaining borrowed sort values.
pub(crate) struct StreamingTopK<'a, K> {
    /// Frozen string storage shared by candidates and retained entries.
    store: &'a StrStore<'a>,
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
    /// Bounded max-heap (worst kept entry on top).
    heap: Vec<HeapEntry<'a, K>>,
    /// Heap bytes owned by entries currently held in the heap.
    retained_bytes: usize,
    /// Reusable left-hand front-coded resolution scratch for heap comparisons.
    left_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    /// Reusable right-hand front-coded resolution scratch for heap comparisons.
    right_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
}

impl<'a, K> StreamingTopK<'a, K> {
    /// Computes the shared construction estimate and backing slot count.
    fn initial_storage(spec: &TopKSpec) -> (usize, usize) {
        let cap = if spec.limit == 0 {
            0
        } else if spec.limit <= TOP_K_HEAP_LIMIT {
            spec.limit.saturating_add(1)
        } else {
            0
        };
        let bytes = cap
            .saturating_mul(size_of::<HeapEntry<'_, K>>())
            .saturating_add(
                spec.sort_cols
                    .len()
                    .saturating_mul(size_of::<TopKSortCol>()),
            );
        (cap, bytes)
    }

    /// The same heap survives every leaf, including the final unpacking.
    pub(super) fn working_bytes(spec: &TopKSpec, aggs: usize) -> usize {
        let (cap, initial) = Self::initial_storage(spec);
        let row = aggs.saturating_mul(size_of::<AccSlot>());
        let entry = row.saturating_add(
            spec.sort_cols
                .len()
                .saturating_mul(size_of::<BorrowedSortVal<'_>>()),
        );
        initial
            .saturating_add(
                spec.limit
                    .saturating_sub(cap)
                    .saturating_mul(size_of::<HeapEntry<'_, K>>()),
            )
            .saturating_add(entry.saturating_mul(spec.limit))
            .saturating_add(
                spec.limit
                    .saturating_mul(size_of::<K>().saturating_add(row)),
            )
    }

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
        store: &'a StrStore<'a>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        let (cap, init_bytes) = Self::initial_storage(spec);
        tracked.try_grow_to(base_bytes.saturating_add(init_bytes))?;
        Ok(Self {
            store,
            limit: spec.limit,
            num_key_cols,
            aggs,
            sort_cols: Arc::clone(&spec.sort_cols),
            fast_gate: FastNumericGate::new(spec, num_key_cols, aggs),
            heap: Vec::with_capacity(cap),
            retained_bytes: 0,
            left_scratch: None,
            right_scratch: None,
        })
    }

    /// Estimates total heap bytes retained by this selector's heap storage.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.retained_bytes
            .saturating_add(
                self.heap
                    .capacity()
                    .saturating_mul(size_of::<HeapEntry<'_, K>>()),
            )
            .saturating_add(
                self.sort_cols
                    .len()
                    .saturating_mul(size_of::<TopKSortCol>()),
            )
    }

    /// Returns an active [`PrimaryWordThreshold`] when this Top-K heap is at
    /// capacity (`len == limit`) and its primary sort key is an exact integer
    /// aggregate word (`Count*` or signed `Sum(Int*)`).
    #[inline]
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

    /// Returns `true` when the heap is not yet full or the candidate beats the
    /// current worst entry at `heap[0]`.
    ///
    /// # Errors
    ///
    /// Propagates lazy dictionary resolution failures.
    #[inline]
    fn beats_worst(
        &mut self,
        slots: &[AccSlot],
        key_sort_val: &impl Fn(usize) -> BorrowedSortVal<'a>,
    ) -> DataFusionResult<bool> {
        if self.heap.len() < self.limit {
            return Ok(true);
        }
        let Some(worst) = self.heap.first() else {
            return Ok(true);
        };
        let mut ord = Ordering::Equal;
        for (sc, worst_val) in self.sort_cols.iter().zip(&worst.sort_vals) {
            let cand =
                eval_borrowed_sort_col(*sc, self.num_key_cols, self.aggs, key_sort_val, slots);
            ord = cand.cmp_against(
                worst_val,
                self.store,
                sc.descending,
                sc.nulls_first,
                &mut self.left_scratch,
                &mut self.right_scratch,
            )?;
            if ord != Ordering::Equal {
                break;
            }
        }
        Ok(ord == Ordering::Less)
    }

    /// Restores the max-heap invariant by sifting the entry at `i` upward.
    ///
    /// # Errors
    ///
    /// Propagates lazy dictionary resolution failures during comparisons.
    #[inline]
    fn sift_up(&mut self, mut i: usize) -> DataFusionResult<()> {
        while i > 0 {
            let parent = (i - 1) / 2;
            if !self.heap[i]
                .cmp_order(
                    &self.heap[parent],
                    &mut self.left_scratch,
                    &mut self.right_scratch,
                )?
                .is_gt()
            {
                break;
            }
            self.heap.swap(i, parent);
            i = parent;
        }
        Ok(())
    }

    /// Considers one finalized group `(key, slots)` with zero heap allocations
    /// on rejection, charging newly admitted entries against `tracked`.
    ///
    /// When the heap is already full, compares
    /// borrowed sort values against `heap.first()` first and returns immediately
    /// if the candidate does not beat the worst kept entry.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `tracked` hits the pool limit.
    /// Propagates lazy dictionary resolution failures.
    #[inline]
    pub(crate) fn push_candidate(
        &mut self,
        key: K,
        slots: &[AccSlot],
        key_sort_val: impl Fn(usize) -> BorrowedSortVal<'a>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if self.limit == 0 || self.fast_gate.fast_reject(slots) {
            return Ok(());
        }
        if !self.beats_worst(slots, &key_sort_val)? {
            return Ok(());
        }

        // Pre-admit projected entry and heap backing growth BEFORE
        // evicting, allocating `sort_vals`/`slots`, or pushing into storage.
        let entry_est = self
            .sort_cols
            .len()
            .saturating_mul(size_of::<BorrowedSortVal<'_>>())
            .saturating_add(slots.len().saturating_mul(size_of::<AccSlot>()));
        let backing = self.heap.capacity() == 0;
        let backing_bytes = if backing {
            self.limit.saturating_mul(size_of::<HeapEntry<'_, K>>())
        } else {
            0
        };
        // Replacement releases an equally sized entry before materializing its successor.
        let additional = if self.heap.len() == self.limit {
            0
        } else {
            entry_est
        };
        tracked.try_grow_to(
            base_bytes
                .saturating_add(self.allocated_bytes())
                .saturating_add(additional)
                .saturating_add(backing_bytes),
        )?;
        if backing {
            self.heap.reserve_exact(self.limit);
        }
        let replacing = self.heap.len() == self.limit;
        if replacing {
            let evicted = self.heap.swap_remove(0);
            self.retained_bytes = self.retained_bytes.saturating_sub(evicted.owned_bytes());
        }

        let sort_vals: Vec<BorrowedSortVal<'a>> = self
            .sort_cols
            .iter()
            .map(|sc| {
                eval_borrowed_sort_col(*sc, self.num_key_cols, self.aggs, &key_sort_val, slots)
            })
            .collect();
        let entry = HeapEntry {
            store: self.store,
            sort_vals,
            sort_cols: Arc::clone(&self.sort_cols),
            key,
            slots: slots.to_vec(),
        };
        self.retained_bytes = self.retained_bytes.saturating_add(entry.owned_bytes());
        let i = self.heap.len();
        self.heap.push(entry);
        if replacing {
            self.heap.swap(0, i);
            HeapEntry::sift_down(
                &mut self.heap,
                &mut self.left_scratch,
                &mut self.right_scratch,
            )?;
        } else {
            self.sift_up(i)?;
        }
        if self.heap.len() == self.limit
            && let Some(worst) = self.heap.first()
        {
            self.fast_gate.update_from_worst(&worst.sort_vals[0]);
        }
        tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))
    }

    /// Finalizes and returns the selected `(Vec<K>, Vec<AccSlot>)` in sorted
    /// order, pre-admitting the output vectors against `tracked` before
    /// allocating while the sorted entries remain live.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `tracked` cannot admit the output key and slot vectors.
    /// Propagates lazy dictionary resolution failures.
    pub(crate) fn finish(
        self,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<(Vec<K>, Vec<AccSlot>)> {
        let entries_bytes = self.allocated_bytes();
        let mut entries = self.heap;
        let mut left_scratch = self.left_scratch;
        let mut right_scratch = self.right_scratch;
        for end in (1..entries.len()).rev() {
            entries.swap(0, end);
            HeapEntry::sift_down(&mut entries[..end], &mut left_scratch, &mut right_scratch)?;
        }
        drop((left_scratch, right_scratch));
        let n = entries.len();
        let num_aggs = self.aggs.len();
        let out_bytes = n.saturating_mul(size_of::<K>()).saturating_add(
            n.saturating_mul(num_aggs)
                .saturating_mul(size_of::<AccSlot>()),
        );
        tracked.try_grow_to(
            base_bytes
                .saturating_add(entries_bytes)
                .saturating_add(out_bytes),
        )?;
        let mut keys = Vec::with_capacity(n);
        let mut flat_slots = Vec::with_capacity(n.saturating_mul(num_aggs));
        for e in entries.drain(..) {
            keys.push(e.key);
            flat_slots.extend_from_slice(&e.slots);
        }
        Ok((keys, flat_slots))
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
    use std::sync::Arc;

    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::*;

    /// Wraps `raw` as a two-code front-coded fingerprint dictionary whose
    /// comparison scratch charges `scratch`.
    fn front_coded_pair_dict(
        raw: vortex::array::ArrayRef,
        scratch: &Arc<dyn MemoryPool>,
    ) -> super::super::german_str::BorrowedDict {
        use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
        use crate::storage::file_cache::DictFingerprintTable;

        let table = DictFingerprintTable {
            fingerprints: Box::new([[1, 1], [2, 2]]),
            validity: None,
        };
        let entry = CachedFrontCodedFingerprintsEntry::new_for_test(table, raw)
            .with_pool_for_test(Arc::clone(scratch));
        super::super::german_str::BorrowedDict::FrontCodedFingerprints(Arc::new(entry))
    }

    /// Resolves `s` alone with fresh scratch and returns its byte length.
    ///
    /// # Panics
    ///
    /// Panics if the single resolution fails.
    fn decoded_len(store: &StrStore<'_>, s: GermanStr) -> Option<usize> {
        let mut scratch = store.resolution_scratch();
        store
            .try_with_bytes(s, &mut scratch, |v| v.map(<[u8]>::len))
            .expect("one decode")
    }

    /// Both fixed-plus-string keys resolve alone, but ordering needs two live decodes.
    #[test]
    fn lazy_fixed_plus_str_comparison_respects_scratch_limit() {
        use super::super::key_layout::CompactFixed64StrKey;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::VarBinArray;
        use vortex::array::dtype::{DType, Nullability};

        let first = b"dictionary-value-z";
        let raw = VarBinArray::from_iter(
            [Some(first.as_slice()), Some(b"\x11a".as_slice())],
            DType::Utf8(Nullability::NonNullable),
        )
        .into_array();
        let spec = TopKSpec {
            limit: 2,
            sort_cols: Arc::from([TopKSortCol {
                output_col: 1,
                descending: false,
                nulls_first: false,
            }]),
        };
        let aggs = [AggKind::CountStar];
        for buffers in [1, 2] {
            let scratch: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(buffers * first.len()));
            let dicts = [front_coded_pair_dict(raw.clone(), &scratch)];
            let store = StrStore::new(&dicts, &[]);
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4096));
            let mut tracked = TrackedReservation::new("selector", &pool);
            let mut selector =
                StreamingTopK::try_new(&spec, 2, &aggs, &store, &mut tracked, 0).expect("selector");
            for code in [0, 1] {
                let id = u64::from(code) + 1;
                let key = CompactFixed64StrKey::new(
                    id,
                    GermanStr::from_fp128_dict_entry(0, code, id),
                    id,
                );
                assert_eq!(decoded_len(&store, key.str), Some(first.len()));
                let result = selector.push_candidate(
                    key,
                    &[AccSlot { lo: 1, hi: 0 }],
                    |_| BorrowedSortVal::German(key.str),
                    &mut tracked,
                    0,
                );
                if code == 1 && buffers == 1 {
                    assert!(matches!(
                        result,
                        Err(DataFusionError::ResourcesExhausted(_))
                    ));
                } else {
                    result.expect("candidate");
                }
                assert!(
                    scratch.reserved() <= buffers * first.len(),
                    "live reusable comparison scratch must stay within scratch pool budget"
                );
            }
            if buffers == 2 {
                let (keys, _) = selector.finish(&mut tracked, 0).expect("sorted");
                assert_eq!([keys[0].fixed, keys[1].fixed], [2, 1]);
            } else {
                drop(selector);
            }
            drop(tracked);
            assert_eq!(pool.reserved(), 0);
            assert_eq!(scratch.reserved(), 0);
        }
    }

    /// The clamped selector shares plan metadata and retains its full charge during extraction.
    #[test]
    fn single_row_oversized_limit_requires_simultaneous_output() {
        let spec = TopKSpec {
            limit: 100,
            sort_cols: Arc::from([TopKSortCol {
                output_col: 1,
                descending: true,
                nulls_first: false,
            }]),
        };
        let bounded = spec.bounded(1);
        assert!(Arc::ptr_eq(&spec.sort_cols, &bounded.sort_cols));
        let store = StrStore::new(&[], &[]);
        let aggs = [AggKind::CountStar];
        let required = StreamingTopK::<usize>::working_bytes(&bounded, 1);
        for limit in [required, required - 1] {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
            let mut tracked = TrackedReservation::new("one row", &pool);
            let mut selector = StreamingTopK::try_new(&bounded, 1, &aggs, &store, &mut tracked, 0)
                .expect("selector");
            selector
                .push_candidate(
                    7usize,
                    &[AccSlot { lo: 5, hi: 0 }],
                    |_| unreachable!(),
                    &mut tracked,
                    0,
                )
                .expect("candidate");
            assert_eq!(
                selector.allocated_bytes() + size_of::<usize>() + size_of::<AccSlot>(),
                required
            );
            let result = selector.finish(&mut tracked, 0);
            if limit == required {
                let (keys, slots) = result.expect("exact fit");
                assert_eq!(keys, [7]);
                assert_eq!(slots[0].lo, 5);
                assert_eq!(pool.reserved(), required);
            } else {
                assert!(matches!(
                    result,
                    Err(DataFusionError::ResourcesExhausted(_))
                ));
            }
            drop(tracked);
            assert_eq!(pool.reserved(), 0);
        }
    }

    /// Verifies [`StreamingTopK::try_new`] rejects oversized heap construction
    /// under a tight [`GreedyMemoryPool`] BEFORE allocating, and
    /// [`StreamingTopK::push_candidate`] rejects candidate insertion (both in
    /// bounded-heap mode and lazy mode) BEFORE mutating, settling
    /// `pool.reserved()` to `0` on drop.
    ///
    /// # Panics
    ///
    /// Panics if an oversized request mutates the selector or leaks a charge.
    /// Verifies lazy-mode (`limit > TOP_K_HEAP_LIMIT`) candidate refusal before
    /// allocating the backing heap.
    ///
    /// # Panics
    ///
    /// Panics if lazy refusal allocates or leaks memory.
    fn assert_lazy_topk_refuses_before_allocating(aggs: &[AggKind], store: &StrStore<'_>) {
        let overflow_spec = TopKSpec {
            limit: TOP_K_HEAP_LIMIT + 16,
            sort_cols: Arc::from([TopKSortCol {
                output_col: 1,
                descending: true,
                nulls_first: false,
            }]),
        };
        let overflow_init = size_of::<TopKSortCol>();
        let overflow_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(overflow_init));
        let mut overflow_res = TrackedReservation::new("vortex_topk_overflow", &overflow_pool);
        let mut overflow_topk =
            StreamingTopK::<usize>::try_new(&overflow_spec, 1, aggs, store, &mut overflow_res, 0)
                .expect("overflow TopK metadata fits");
        let ov_err = overflow_topk
            .push_candidate(
                0,
                &[AccSlot { lo: 5, hi: 0 }],
                |_| BorrowedSortVal::I64(Some(0)),
                &mut overflow_res,
                0,
            )
            .expect_err("lazy heap allocation must fail pre-admission");
        assert!(matches!(ov_err, DataFusionError::ResourcesExhausted(_)));
        assert!(overflow_topk.heap.is_empty());
        drop(overflow_topk);
        drop(overflow_res);
        assert_eq!(overflow_pool.reserved(), 0);
    }

    #[test]
    fn streaming_top_k_rejects_oversized_construction_and_candidate_insertion_before_allocating() {
        let store = StrStore::new(&[], &[]);
        let aggs = [AggKind::CountStar];
        let spec = TopKSpec {
            limit: 64,
            sort_cols: Arc::from([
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
            ]),
        };

        // 1. Oversized heap construction must fail BEFORE allocating.
        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16));
        let mut tiny_res = TrackedReservation::new("vortex_topk_tiny", &tiny_pool);
        let err = StreamingTopK::<usize>::try_new(&spec, 1, &aggs, &store, &mut tiny_res, 0)
            .err()
            .expect("oversized TopK heap construction must fail pre-admission");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(tiny_res.reserved(), 0);
        drop(tiny_res);
        assert_eq!(tiny_pool.reserved(), 0);

        // 2. Bounded heap: candidate exceeding the remaining grant must fail
        //    BEFORE mutating `heap` or evicting existing entries.
        let small_spec = TopKSpec {
            limit: 2,
            sort_cols: spec.sort_cols.clone(),
        };
        let (_, initial) = StreamingTopK::<usize>::initial_storage(&small_spec);
        let one_entry =
            size_of::<AccSlot>() + small_spec.sort_cols.len() * size_of::<BorrowedSortVal<'_>>();
        let bounded_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(initial + one_entry));
        let mut bounded_res = TrackedReservation::new("vortex_topk_bounded", &bounded_pool);
        let mut topk =
            StreamingTopK::<usize>::try_new(&small_spec, 1, &aggs, &store, &mut bounded_res, 0)
                .expect("metadata and one entry fit");

        let huge_payload = vec![b'x'; 4096];
        topk.push_candidate(
            0,
            &[AccSlot { lo: 10, hi: 0 }],
            |_| BorrowedSortVal::Slice(Some(&huge_payload)),
            &mut bounded_res,
            0,
        )
        .expect("borrowed string requires only one fixed-width entry");
        assert_eq!(topk.heap.len(), 1);

        let insert_err = topk
            .push_candidate(
                1,
                &[AccSlot { lo: 20, hi: 0 }],
                |_| BorrowedSortVal::Slice(Some(&huge_payload)),
                &mut bounded_res,
                0,
            )
            .expect_err("oversized candidate working set must fail pre-admission");
        assert!(matches!(insert_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(topk.heap.len(), 1);
        drop(topk);
        drop(bounded_res);
        assert_eq!(bounded_pool.reserved(), 0);

        assert_lazy_topk_refuses_before_allocating(&aggs, &store);
    }
}
