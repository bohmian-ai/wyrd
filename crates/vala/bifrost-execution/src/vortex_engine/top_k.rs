//! Streaming Top-K candidate ordering and bounded selection.

use std::cmp::Ordering;
use std::sync::Arc;

use datafusion::error::Result as DataFusionResult;

use super::agg_state::{AccSlot, AccWordLayout, AggKind};
use super::german_str::StrStore;
use super::key_layout::KeyLayout;
use super::memory::TrackedReservation;
pub(crate) use crate::fused::top_k::{BorrowedSortVal, TopKSortCol};
use crate::fused::top_k::{FastNumericGate, cmp_opt, eval_borrowed_sort_col, try_cmp_opt};

/// Largest eagerly allocated heap and numeric fast-gate limit.
pub(crate) const TOP_K_HEAP_LIMIT: usize = 1024;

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

/// Compares two [`BorrowedSortVal`] values using `store` and reusable scratch.
///
/// # Errors
///
/// Propagates lazy dictionary resolution failures.
#[inline]
fn cmp_borrowed_sort_val(
    left: BorrowedSortVal<'_>,
    other: &BorrowedSortVal<'_>,
    store: &StrStore<'_>,
    descending: bool,
    nulls_first: bool,
    left_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
    right_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
) -> DataFusionResult<Ordering> {
    match (left, *other) {
        (BorrowedSortVal::I64(_), BorrowedSortVal::I64(_))
        | (BorrowedSortVal::U64(_), BorrowedSortVal::U64(_))
        | (BorrowedSortVal::F64(_), BorrowedSortVal::F64(_)) => {
            Ok(left.cmp_numeric(*other, descending, nulls_first))
        }
        (BorrowedSortVal::German(a), BorrowedSortVal::German(b)) => try_cmp_opt(
            (!a.is_null()).then_some(a),
            (!b.is_null()).then_some(b),
            descending,
            nulls_first,
            |&av, &bv| store.try_cmp_non_null_with_scratch(av, bv, left_scratch, right_scratch),
        ),
        (BorrowedSortVal::Slice(a), BorrowedSortVal::Slice(b)) => {
            Ok(cmp_opt(a, b, descending, nulls_first, Ord::cmp))
        }
        (BorrowedSortVal::German(a), BorrowedSortVal::Slice(b)) => {
            store.try_with_opt_bytes(a, left_scratch, |a| {
                cmp_opt(a, b, descending, nulls_first, Ord::cmp)
            })
        }
        (BorrowedSortVal::Slice(a), BorrowedSortVal::German(b)) => {
            store.try_with_opt_bytes(b, right_scratch, |b| {
                cmp_opt(a, b, descending, nulls_first, Ord::cmp)
            })
        }
        _ => Ok(Ordering::Equal),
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
        left_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
    ) -> DataFusionResult<Ordering> {
        for ((a, b), spec) in self
            .sort_vals
            .iter()
            .zip(&other.sort_vals)
            .zip(self.sort_cols.iter())
        {
            let ord = cmp_borrowed_sort_val(
                *a,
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
        left_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
        right_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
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
#[derive(Clone, Copy)]
pub(crate) struct PrimaryWordThreshold(FastNumericGate);

impl PrimaryWordThreshold {
    /// Returns `true` when a group's compact word-packed accumulator slice `gw`
    /// is strictly worse than (or equal without a tiebreaker to) the heap's
    /// current worst entry and can be skipped without unpacking [`AccSlot`]s.
    #[inline]
    pub(crate) fn rejects_words(self, gw: &[u64], word_layout: &AccWordLayout) -> bool {
        let slot = match self.0 {
            FastNumericGate::Count { agg_idx, .. } => AccSlot {
                lo: gw[word_layout.offsets[agg_idx]],
                hi: 0,
            },
            FastNumericGate::SumI64 { agg_idx, .. } => {
                let off = word_layout.offsets[agg_idx];
                AccSlot {
                    lo: gw[off],
                    hi: gw[off + 1],
                }
            }
            _ => return false,
        };
        self.0.fast_reject_slot(slot)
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
    left_scratch: Option<crate::vortex_scan::FrontCodedResolveScratch>,
    /// Reusable right-hand front-coded resolution scratch for heap comparisons.
    right_scratch: Option<crate::vortex_scan::FrontCodedResolveScratch>,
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
            fast_gate: if spec.limit > TOP_K_HEAP_LIMIT {
                FastNumericGate::None
            } else {
                FastNumericGate::new_from_cols(spec.limit, &spec.sort_cols, num_key_cols, aggs)
            },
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
            FastNumericGate::Count { active: true, .. }
            | FastNumericGate::SumI64 { active: true, .. } => {
                Some(PrimaryWordThreshold(self.fast_gate))
            }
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
            ord = cmp_borrowed_sort_val(
                cand,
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
            match worst.sort_vals[0] {
                BorrowedSortVal::I64(opt) => self
                    .fast_gate
                    .update_from_worst_compact(opt.map_or(0, i64::cast_unsigned), opt.is_none()),
                BorrowedSortVal::F64(opt) => self
                    .fast_gate
                    .update_from_worst_compact(opt.map_or(0, f64::to_bits), opt.is_none()),
                _ => {}
            }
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::super::german_str::GermanStr;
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
