//! Retained merge hash table, unified prefetch-ring probe/insert, and reusable
//! per-worker merge scratch buffers.

use std::sync::Arc;

use arrow::array::ArrayRef;
use arrow::datatypes::DataType;
use arrow::record_batch::RecordBatch;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::Result as DataFusionResult;
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};
use num_traits::ToPrimitive as _;

use crate::oracle::memory::{
    estimate_flat_tag_table_bytes, flat_tag_table_next_growth_peak, oracle_region_depot,
    vec_growth_bytes_for,
};

use super::super::agg_state::{
    AccSlot, AccWordLayout, AggKind, InlineFastPlan, InlinePayloadSpec, ScatterSpec,
    TypedScatterCol,
};
use super::super::german_str::{StrStore, table_hash};
use super::super::having::matches_all_having;
use super::super::key_layout::GroupKey;
use super::super::memory::TrackedReservation;
use super::super::output::build_output_batches;
use super::super::partitions::{FlushedPart, PartitionScatter};
use super::super::top_k::{BorrowedSortVal, StreamingTopK};
use super::MergeContext;
use super::radix::{ScatteredSlice, estimate_sb_bytes};

/// Software prefetch lookahead distance for merge hash probes.
const PREFETCH_DIST: usize = 8;

/// Reusable scratch vectors owned by one output-partition worker and shared
/// across all radix partitions it processes to avoid repeated allocator churn.
pub(crate) struct MergeScratch<K: GroupKey> {
    /// Sub-bucket index buffer for columnar scatter (`0..num_buckets`).
    pub(crate) sb_indices: Vec<u8>,
    /// Single-row unpacked [`AccSlot`] scratch for `HAVING` / [`StreamingTopK`].
    pub(crate) row_scratch: Vec<AccSlot>,
    /// Reusable 1-pass radix sub-bucket flushed buffers (`clear()`ed per partition).
    pub(crate) sb_flushed: Vec<FlushedPart<K>>,
    /// Reusable 1-pass radix sub-bucket flushed key hashes aligned with [`Self::sb_flushed`].
    pub(crate) sb_flushed_hashes: Vec<Vec<u64>>,
    /// Reusable 1-pass radix sub-bucket scatter buffers (`clear()`ed per partition).
    pub(crate) sb_scattered: Vec<PartitionScatter<K>>,
    /// Reusable 1-pass radix sub-bucket scatter key hashes aligned with [`Self::sb_scattered`].
    pub(crate) sb_scattered_hashes: Vec<Vec<u64>>,
}

impl<K: GroupKey> MergeScratch<K> {
    /// Creates empty reusable merge scratch buffers.
    pub(crate) fn new(num_aggs: usize) -> Self {
        Self {
            sb_indices: Vec::new(),
            row_scratch: Vec::with_capacity(num_aggs),
            sb_flushed: Vec::new(),
            sb_flushed_hashes: Vec::new(),
            sb_scattered: Vec::new(),
            sb_scattered_hashes: Vec::new(),
        }
    }

    /// Clears and sizes `sb_flushed` and `sb_scattered` (plus `sb_flushed_hashes`
    /// and `sb_scattered_hashes` when `!K::CHEAP_REHASH`) to `num_buckets` while
    /// preserving all inner vector capacities across partitions.
    pub(crate) fn prepare_sb_buffers(&mut self, num_buckets: usize, scatter_spec: &ScatterSpec) {
        for fl in &mut self.sb_flushed {
            fl.clear();
        }
        for sp in &mut self.sb_scattered {
            sp.clear();
        }
        self.sb_flushed.truncate(num_buckets);
        self.sb_scattered.truncate(num_buckets);
        while self.sb_flushed.len() < num_buckets {
            self.sb_flushed.push(FlushedPart {
                keys: Vec::new(),
                accs: Vec::new(),
            });
        }
        while self.sb_scattered.len() < num_buckets {
            self.sb_scattered.push(PartitionScatter::new(scatter_spec));
        }
        if !K::CHEAP_REHASH {
            for fh in &mut self.sb_flushed_hashes {
                fh.clear();
            }
            for sh in &mut self.sb_scattered_hashes {
                sh.clear();
            }
            self.sb_flushed_hashes.truncate(num_buckets);
            self.sb_scattered_hashes.truncate(num_buckets);
            while self.sb_flushed_hashes.len() < num_buckets {
                self.sb_flushed_hashes.push(Vec::new());
            }
            while self.sb_scattered_hashes.len() < num_buckets {
                self.sb_scattered_hashes.push(Vec::new());
            }
        }
    }

    /// Returns heap bytes retained by all reusable scratch vectors (including
    /// retained 1-pass sub-bucket capacities and carried hash vectors).
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let hash_bytes: usize = self
            .sb_flushed_hashes
            .iter()
            .chain(self.sb_scattered_hashes.iter())
            .map(|v| v.capacity().saturating_mul(size_of::<u64>()))
            .sum();
        self.sb_indices
            .capacity()
            .saturating_add(
                self.row_scratch
                    .capacity()
                    .saturating_mul(size_of::<AccSlot>()),
            )
            .saturating_add(estimate_sb_bytes(&self.sb_flushed, &self.sb_scattered))
            .saturating_add(hash_bytes)
    }
}

impl<K: GroupKey> Drop for MergeScratch<K> {
    /// Returns reusable radix index and hash staging vectors to
    /// [`oracle_region_depot`] for cross-query reuse.
    fn drop(&mut self) {
        let depot = oracle_region_depot();
        depot.put(std::mem::take(&mut self.sb_indices));
        for fh in std::mem::take(&mut self.sb_flushed_hashes) {
            depot.put_vec(fh);
        }
        for sh in std::mem::take(&mut self.sb_scattered_hashes) {
            depot.put_vec(sh);
        }
    }
}

/// Compiled fixed-layout aggregate state operation for direct word-packed
/// merging without per-row [`AggKind`] / [`DataType`] branching or generic
/// [`AccSlot`] reconstruction.
#[derive(Clone, Copy, Debug)]
enum FixedMergeOp {
    /// `COUNT(*)` stored in 1 word at `off`.
    CountStar {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `COUNT(col)` stored in 1 word at `off`.
    Count {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `SUM(signed)` stored in 2 words `(off = sum, off + 1 = has_val)`.
    SumI64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `SUM(unsigned)` stored in 2 words `(off = sum, off + 1 = has_val)`.
    SumU64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `SUM(float)` stored in 2 words `(off = sum_bits, off + 1 = has_val)`.
    SumF64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `AVG(col)` sharing a count word elsewhere: 1 word `off = sum_bits`.
    AvgShared {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `AVG(col)` with dedicated 2 words `(off = sum_bits, off + 1 = count)`.
    AvgOwned {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `MIN(signed)` stored in 2 words `(off = val, off + 1 = has_val)`.
    MinI64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `MAX(signed)` stored in 2 words `(off = val, off + 1 = has_val)`.
    MaxI64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `MIN(unsigned)` stored in 2 words `(off = val, off + 1 = has_val)`.
    MinU64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `MAX(unsigned)` stored in 2 words `(off = val, off + 1 = has_val)`.
    MaxU64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `MIN(float)` stored in 2 words `(off = val_bits, off + 1 = has_val)`.
    MinF64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
    /// `MAX(float)` stored in 2 words `(off = val_bits, off + 1 = has_val)`.
    MaxF64 {
        /// Source aggregate index in `0..aggs.len()`.
        agg_idx: usize,
        /// Starting `u64` word offset within a group's packed word slice.
        off: usize,
    },
}

impl FixedMergeOp {
    /// Returns the source aggregate index `0..aggs.len()` for this operation.
    #[inline]
    const fn agg_idx(self) -> usize {
        match self {
            Self::CountStar { agg_idx, .. }
            | Self::Count { agg_idx, .. }
            | Self::SumI64 { agg_idx, .. }
            | Self::SumU64 { agg_idx, .. }
            | Self::SumF64 { agg_idx, .. }
            | Self::AvgShared { agg_idx, .. }
            | Self::AvgOwned { agg_idx, .. }
            | Self::MinI64 { agg_idx, .. }
            | Self::MaxI64 { agg_idx, .. }
            | Self::MinU64 { agg_idx, .. }
            | Self::MaxU64 { agg_idx, .. }
            | Self::MinF64 { agg_idx, .. }
            | Self::MaxF64 { agg_idx, .. } => agg_idx,
        }
    }

    /// Merges one pre-aggregated [`AccSlot`] directly into `gw` at `self`'s
    /// compiled word offset without temporary `AccSlot` reconstruction.
    ///
    /// # Panics
    ///
    /// Panics if `gw` is shorter than the word range (`off..off + 1` or
    /// `off..off + 2`) required by this operation.
    #[inline]
    fn merge_flushed(self, gw: &mut [u64], other: AccSlot) {
        match self {
            Self::CountStar { off, .. } | Self::Count { off, .. } => {
                gw[off] = gw[off].wrapping_add(other.lo);
            }
            Self::SumI64 { off, .. } | Self::SumU64 { off, .. } => {
                if other.hi != 0 {
                    gw[off] = gw[off].wrapping_add(other.lo);
                    gw[off + 1] = 1;
                }
            }
            Self::SumF64 { off, .. } => {
                if other.hi != 0 {
                    let prev = if gw[off + 1] == 0 {
                        0.0
                    } else {
                        f64::from_bits(gw[off])
                    };
                    gw[off] = (prev + f64::from_bits(other.lo)).to_bits();
                    gw[off + 1] = 1;
                }
            }
            Self::AvgShared { off, .. } => {
                if other.hi != 0 {
                    gw[off] = (f64::from_bits(gw[off]) + f64::from_bits(other.lo)).to_bits();
                }
            }
            Self::AvgOwned { off, .. } => {
                if other.hi != 0 {
                    let prev = if gw[off + 1] == 0 {
                        0.0
                    } else {
                        f64::from_bits(gw[off])
                    };
                    gw[off] = (prev + f64::from_bits(other.lo)).to_bits();
                    gw[off + 1] = gw[off + 1].wrapping_add(other.hi);
                }
            }
            Self::MinI64 { off, .. } => {
                if other.hi != 0
                    && (gw[off + 1] == 0 || other.lo.cast_signed() < gw[off].cast_signed())
                {
                    gw[off] = other.lo;
                    gw[off + 1] = 1;
                }
            }
            Self::MaxI64 { off, .. } => {
                if other.hi != 0
                    && (gw[off + 1] == 0 || other.lo.cast_signed() > gw[off].cast_signed())
                {
                    gw[off] = other.lo;
                    gw[off + 1] = 1;
                }
            }
            Self::MinU64 { off, .. } => {
                if other.hi != 0 && (gw[off + 1] == 0 || other.lo < gw[off]) {
                    gw[off] = other.lo;
                    gw[off + 1] = 1;
                }
            }
            Self::MaxU64 { off, .. } => {
                if other.hi != 0 && (gw[off + 1] == 0 || other.lo > gw[off]) {
                    gw[off] = other.lo;
                    gw[off + 1] = 1;
                }
            }
            Self::MinF64 { off, .. } => {
                if other.hi != 0 {
                    let v = f64::from_bits(other.lo);
                    if gw[off + 1] == 0 || v.total_cmp(&f64::from_bits(gw[off])).is_lt() {
                        gw[off] = other.lo;
                        gw[off + 1] = 1;
                    }
                }
            }
            Self::MaxF64 { off, .. } => {
                if other.hi != 0 {
                    let v = f64::from_bits(other.lo);
                    if gw[off + 1] == 0 || v.total_cmp(&f64::from_bits(gw[off])).is_gt() {
                        gw[off] = other.lo;
                        gw[off + 1] = 1;
                    }
                }
            }
        }
    }

    /// Updates `gw` at `self`'s compiled word offset directly from a bound
    /// scattered column `col` at `(row, run_len)`.
    ///
    /// # Panics
    ///
    /// Panics if `gw` is shorter than the word range (`off..off + 1` or
    /// `off..off + 2`) required by this operation or if `row` is out of bounds
    /// for `col`.
    #[inline]
    fn update_scattered(self, gw: &mut [u64], col: Option<&TypedScatterCol>, row: usize, rl: u64) {
        match self {
            Self::CountStar { off, .. } => {
                gw[off] = gw[off].wrapping_add(rl);
            }
            Self::Count { off, .. } => {
                if let Some(c) = col
                    && c.is_valid(row)
                {
                    gw[off] = gw[off].wrapping_add(rl);
                }
            }
            Self::SumI64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_i64(row)
                {
                    let delta = v.wrapping_mul(rl.cast_signed());
                    gw[off] = gw[off].wrapping_add(delta.cast_unsigned());
                    gw[off + 1] = 1;
                }
            }
            Self::SumU64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_u64(row)
                {
                    gw[off] = gw[off].wrapping_add(v.wrapping_mul(rl));
                    gw[off + 1] = 1;
                }
            }
            Self::SumF64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_f64(row)
                {
                    let prev = if gw[off + 1] == 0 {
                        0.0
                    } else {
                        f64::from_bits(gw[off])
                    };
                    gw[off] = (prev + v * rl.to_f64().unwrap_or(0.0)).to_bits();
                    gw[off + 1] = 1;
                }
            }
            Self::AvgShared { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_f64(row)
                {
                    gw[off] = (f64::from_bits(gw[off]) + v * rl.to_f64().unwrap_or(0.0)).to_bits();
                }
            }
            Self::AvgOwned { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_f64(row)
                {
                    let prev = if gw[off + 1] == 0 {
                        0.0
                    } else {
                        f64::from_bits(gw[off])
                    };
                    gw[off] = (prev + v * rl.to_f64().unwrap_or(0.0)).to_bits();
                    gw[off + 1] = gw[off + 1].wrapping_add(rl);
                }
            }
            Self::MinI64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_i64(row)
                    && (gw[off + 1] == 0 || v < gw[off].cast_signed())
                {
                    gw[off] = v.cast_unsigned();
                    gw[off + 1] = 1;
                }
            }
            Self::MaxI64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_i64(row)
                    && (gw[off + 1] == 0 || v > gw[off].cast_signed())
                {
                    gw[off] = v.cast_unsigned();
                    gw[off + 1] = 1;
                }
            }
            Self::MinU64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_u64(row)
                    && (gw[off + 1] == 0 || v < gw[off])
                {
                    gw[off] = v;
                    gw[off + 1] = 1;
                }
            }
            Self::MaxU64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_u64(row)
                    && (gw[off + 1] == 0 || v > gw[off])
                {
                    gw[off] = v;
                    gw[off + 1] = 1;
                }
            }
            Self::MinF64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_f64(row)
                    && (gw[off + 1] == 0 || v.total_cmp(&f64::from_bits(gw[off])).is_lt())
                {
                    gw[off] = v.to_bits();
                    gw[off + 1] = 1;
                }
            }
            Self::MaxF64 { off, .. } => {
                if let Some(c) = col
                    && let Some(v) = c.get_f64(row)
                    && (gw[off + 1] == 0 || v.total_cmp(&f64::from_bits(gw[off])).is_gt())
                {
                    gw[off] = v.to_bits();
                    gw[off + 1] = 1;
                }
            }
        }
    }
}

/// Fixed-layout merge plan selected once per [`MergeTable`] from the query's
/// aggregate list and [`AccWordLayout`], avoiding per-row [`AggKind`] dispatch
/// and generic raw aggregate-column replay on all admitted layouts.
#[derive(Clone, Debug)]
enum FixedMergePlan {
    /// Zero aggregates (`GROUP BY` / `DISTINCT` only).
    Empty,
    /// Single `COUNT(*)` stored in 1 word per group.
    CountStar,
    /// Fixed-width numeric/count/avg aggregate suite merged directly in words.
    FixedOps(Arc<[FixedMergeOp]>),
    /// Exact generic fallback for byte extremes (`MinBytes`/`MaxBytes`) or
    /// other unsupported aggregate layouts.
    Generic,
}

impl FixedMergePlan {
    /// Compiles a [`FixedMergePlan`] once for `(aggs, word_layout)`.
    fn compile(aggs: &[AggKind], word_layout: &AccWordLayout) -> Self {
        if aggs.is_empty() {
            return Self::Empty;
        }
        if aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar) {
            return Self::CountStar;
        }
        let mut ops = Vec::with_capacity(aggs.len());
        for (ai, kind) in aggs.iter().enumerate() {
            let off = word_layout.offsets[ai];
            let op = match kind {
                AggKind::CountStar => FixedMergeOp::CountStar { agg_idx: ai, off },
                AggKind::Count { .. } => FixedMergeOp::Count { agg_idx: ai, off },
                AggKind::Sum { output_type, .. } => match output_type {
                    DataType::Float32 | DataType::Float64 => {
                        FixedMergeOp::SumF64 { agg_idx: ai, off }
                    }
                    DataType::UInt64 => FixedMergeOp::SumU64 { agg_idx: ai, off },
                    _ => FixedMergeOp::SumI64 { agg_idx: ai, off },
                },
                AggKind::Avg { .. } => {
                    if word_layout.shared_count_offsets[ai].is_some() {
                        FixedMergeOp::AvgShared { agg_idx: ai, off }
                    } else {
                        FixedMergeOp::AvgOwned { agg_idx: ai, off }
                    }
                }
                AggKind::Min { data_type, .. } => match data_type {
                    DataType::Float32 | DataType::Float64 => {
                        FixedMergeOp::MinF64 { agg_idx: ai, off }
                    }
                    DataType::UInt64 => FixedMergeOp::MinU64 { agg_idx: ai, off },
                    _ => FixedMergeOp::MinI64 { agg_idx: ai, off },
                },
                AggKind::Max { data_type, .. } => match data_type {
                    DataType::Float32 | DataType::Float64 => {
                        FixedMergeOp::MaxF64 { agg_idx: ai, off }
                    }
                    DataType::UInt64 => FixedMergeOp::MaxU64 { agg_idx: ai, off },
                    _ => FixedMergeOp::MaxI64 { agg_idx: ai, off },
                },
                AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                    return Self::Generic;
                }
            };
            ops.push(op);
        }
        Self::FixedOps(Arc::from(ops))
    }
}

/// Reusable merge hash table + dense key and compact word-packed accumulator storage.
pub(crate) struct MergeTable<K: GroupKey> {
    /// Open-addressed 1-hop tag table mapping key hashes to dense group indices.
    pub(crate) table: FlatTagTable<u32>,
    /// Dense group keys indexed by group slot.
    pub(crate) keys: Vec<K>,
    /// Cached canonical 64-bit hashes indexed by group slot when
    /// `!K::CHEAP_REHASH` so table growth and rehash never recompute key hashes.
    /// Kept empty (`capacity() == 0`) when `K::CHEAP_REHASH` is `true`, where
    /// rehash recomputes hashes in registers instead of paying hash-array DRAM
    /// bandwidth.
    pub(crate) hashes: Vec<u64>,
    /// Compact word-packed accumulators (`keys.len() * word_layout.stride`).
    pub(crate) acc_words: Vec<u64>,
    /// Word layout mapping each aggregate to its 1-word (8 B) or 2-word (16 B) offset.
    pub(crate) word_layout: AccWordLayout,
    /// Fixed-layout merge plan compiled once from `(aggs, word_layout)`.
    fixed_plan: FixedMergePlan,
    /// Cached maximum `keys.len()` before any of `table`, `keys`, `hashes`, or
    /// `acc_words` requires growth, avoiding per-row division and capacity checks.
    fast_insert_limit: usize,
    /// Count of scattered rows merged through the generic fallback replay path
    /// (always `0` for admitted fixed-layout plans).
    generic_replay_rows: usize,
}

impl<K: GroupKey> MergeTable<K> {
    /// Creates an empty reusable [`MergeTable`].
    pub(crate) fn new(aggs: &[AggKind]) -> Self {
        let word_layout = AccWordLayout::new(aggs);
        let fixed_plan = FixedMergePlan::compile(aggs, &word_layout);
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            acc_words: Vec::new(),
            word_layout,
            fixed_plan,
            fast_insert_limit: 0,
            generic_replay_rows: 0,
        }
    }

    /// Returns the number of scattered rows merged through the generic fallback
    /// replay path (`0` whenever the aggregate suite is admitted by [`FixedMergePlan`]).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn generic_replay_rows(&self) -> usize {
        self.generic_replay_rows
    }

    /// Recomputes [`Self::fast_insert_limit`] from current table and vector capacities.
    #[inline]
    fn compute_fast_insert_limit(&self) -> usize {
        const GROUP_WIDTH: usize = 16;
        const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
        let cur_bytes = self.table.allocation_size();
        let cap = cur_bytes.saturating_sub(GROUP_WIDTH) / BYTES_PER_SLOT;
        let table_limit = if cap == 0 {
            0
        } else {
            cap.saturating_sub(cap >> 2)
        };
        let acc_limit = self
            .acc_words
            .capacity()
            .checked_div(self.word_layout.stride)
            .unwrap_or(usize::MAX);
        let base_limit = table_limit.min(self.keys.capacity()).min(acc_limit);
        if K::CHEAP_REHASH {
            base_limit
        } else {
            base_limit.min(self.hashes.capacity())
        }
    }

    /// Estimates heap bytes required by [`Self::try_with_capacity`] so callers
    /// can reserve memory against the query pool before allocating.
    #[must_use]
    pub(crate) fn estimate_capacity_bytes(cap: usize, aggs: &[AggKind]) -> usize {
        let word_layout = AccWordLayout::new(aggs);
        let table_est = estimate_flat_tag_table_bytes(cap);
        let key_bytes = cap.saturating_mul(size_of::<K>());
        let hash_bytes = if K::CHEAP_REHASH {
            0
        } else {
            cap.saturating_mul(size_of::<u64>())
        };
        let acc_bytes = cap
            .saturating_mul(word_layout.stride)
            .saturating_mul(size_of::<u64>());
        table_est
            .saturating_add(key_bytes)
            .saturating_add(hash_bytes)
            .saturating_add(acc_bytes)
    }

    /// Creates a [`MergeTable`] pre-allocated for `cap` groups and `aggs`,
    /// strictly pre-admitting the full initial allocation against `tracked`
    /// BEFORE allocating.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit the initial table capacity.
    pub(crate) fn try_with_capacity(
        cap: usize,
        aggs: &[AggKind],
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<Self> {
        let est_bytes = Self::estimate_capacity_bytes(cap, aggs);
        tracked.try_grow_to(base_bytes.saturating_add(est_bytes))?;
        let word_layout = AccWordLayout::new(aggs);
        let fixed_plan = FixedMergePlan::compile(aggs, &word_layout);
        let stride = word_layout.stride;
        let mut table = Self {
            table: FlatTagTable::with_capacity(cap),
            keys: Vec::with_capacity(cap),
            hashes: if K::CHEAP_REHASH {
                Vec::new()
            } else {
                Vec::with_capacity(cap)
            },
            acc_words: Vec::with_capacity(cap.saturating_mul(stride)),
            word_layout,
            fixed_plan,
            fast_insert_limit: 0,
            generic_replay_rows: 0,
        };
        table.fast_insert_limit = table.compute_fast_insert_limit();
        tracked.sync(base_bytes.saturating_add(table.allocated_bytes()))?;
        Ok(table)
    }

    /// Best-effort initial pre-sizing of an empty reusable [`MergeTable`] for
    /// `cap` groups before probing its first leaf bucket, eliminating
    /// incremental doubling rehashes on high-cardinality leaves while falling
    /// back gracefully to incremental growth under tight memory budgets.
    pub(crate) fn try_reserve_initial(
        &mut self,
        cap: usize,
        aggs: &[AggKind],
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> bool {
        if cap == 0 || self.table.allocation_size() > 0 || !self.keys.is_empty() {
            return false;
        }
        let est_bytes = Self::estimate_capacity_bytes(cap, aggs);
        if tracked
            .try_grow_to(base_bytes.saturating_add(est_bytes))
            .is_err()
        {
            return false;
        }
        self.table = FlatTagTable::with_capacity(cap);
        if self.keys.capacity() < cap {
            self.keys.reserve_exact(cap);
        }
        if !K::CHEAP_REHASH && self.hashes.capacity() < cap {
            self.hashes.reserve_exact(cap);
        }
        let acc_needed = cap.saturating_mul(self.word_layout.stride);
        if self.acc_words.capacity() < acc_needed {
            self.acc_words.reserve_exact(acc_needed);
        }
        self.fast_insert_limit = self.compute_fast_insert_limit();
        let _ = tracked.sync(base_bytes.saturating_add(self.allocated_bytes()));
        true
    }

    /// Clears all entries while retaining heap allocations for reuse across sub-buckets.
    pub(crate) fn clear(&mut self) {
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.acc_words.clear();
        self.generic_replay_rows = 0;
    }

    /// Estimates heap bytes retained by this table and its key/hash/accumulator vectors.
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.acc_words.capacity().saturating_mul(size_of::<u64>()))
    }

    /// Estimates peak additional heap bytes required if inserting one new group
    /// triggers either `FlatTagTable::grow` (covering full replacement peak
    /// while the old table stays live) or independent vector growth.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let mut vec_growth = vec_growth_bytes_for(&self.keys, 1);
        if !K::CHEAP_REHASH {
            vec_growth = vec_growth.saturating_add(vec_growth_bytes_for(&self.hashes, 1));
        }
        vec_growth = vec_growth.saturating_add(vec_growth_bytes_for(
            &self.acc_words,
            self.word_layout.stride,
        ));
        (table_peak, vec_growth)
    }

    /// Probes or inserts `(key, hash)`, strictly pre-admitting any
    /// `FlatTagTable` replacement peak and independent vector growth against
    /// `tracked` BEFORE mutating state (and probing first at capacity
    /// boundaries so duplicate keys never trigger false OOM).
    ///
    /// When `K::CHEAP_REHASH` is `true`, skips storing [`Self::hashes`] and
    /// recomputes hashes in registers on `FlatTagTable` rehash. Otherwise reuses
    /// cached canonical hashes from [`Self::hashes`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// inserting a new group exceeds the query memory pool; `self` remains
    /// unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in a single partition exceeds
    /// `u32::MAX`.
    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal merge-table probe/insert passing key, hash, aggs, store, hasher, reservation, and base bytes"
    )]
    pub(crate) fn try_probe_or_insert(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        store: &StrStore<'_>,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<(usize, bool)> {
        let th = table_hash(hash);
        let at_growth_boundary = self.keys.len() >= self.fast_insert_limit;
        let mut table_peak = 0usize;
        let mut old_table_bytes = 0usize;
        if at_growth_boundary {
            let (tp, vec_growth) = self.next_insert_peak_growth_bytes();
            table_peak = tp;
            let total_peak = tp.saturating_add(vec_growth);
            if total_peak > 0 {
                let keys_ref: &[K] = &self.keys;
                let hashes_ref: &[u64] = &self.hashes;
                let found = if !K::CHEAP_REHASH && K::STORES_HASH {
                    self.table.find(th, |&slot| {
                        let s = slot as usize;
                        hashes_ref[s] == hash && keys_ref[s].eq_key(key, store)
                    })
                } else {
                    self.table
                        .find(th, |&slot| keys_ref[slot as usize].eq_key(key, store))
                };
                if let Some(&existing) = found {
                    return Ok((existing as usize, false));
                }
                old_table_bytes = self.table.allocation_size();
                tracked.try_grow_to(
                    base_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(total_peak),
                )?;
            }
        }

        let next_idx = u32::try_from(self.keys.len()).expect("partition groups fit in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = if K::CHEAP_REHASH {
            self.table.get_or_insert_with(
                th,
                |&slot| keys_ref[slot as usize].eq_key(key, store),
                |&slot| table_hash(keys_ref[slot as usize].hash_key(store, hasher)),
                || next_idx,
            )
        } else if K::STORES_HASH {
            self.table.get_or_insert_with(
                th,
                |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash && keys_ref[s].eq_key(key, store)
                },
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            )
        } else {
            self.table.get_or_insert_with(
                th,
                |&slot| keys_ref[slot as usize].eq_key(key, store),
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            )
        };
        if inserted {
            self.keys.push(key);
            if !K::CHEAP_REHASH {
                self.hashes.push(hash);
            }
            if at_growth_boundary && self.word_layout.stride > 0 {
                self.acc_words.reserve(self.word_layout.stride);
            }
            self.word_layout.init_group(&mut self.acc_words, aggs);
            if at_growth_boundary {
                self.fast_insert_limit = self.compute_fast_insert_limit();
                if table_peak > 0 && old_table_bytes > 0 {
                    tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
                }
            }
        }
        Ok((idx as usize, inserted))
    }

    /// Shared prefetch-ring, probe/insert, and incremental memory-accounting
    /// driver over `keys`, reusing precomputed canonical `hashes` when
    /// non-empty and invoking `on_slot(acc_words, word_layout, slot, row_idx)`
    /// inline after each probe.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task pool limit.
    #[inline]
    fn probe_and_update_stream(
        &mut self,
        keys_and_mask: (&[K], &[u64], u128),
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
        mut on_slot: impl FnMut(&mut [u64], &AccWordLayout, usize, usize),
    ) -> DataFusionResult<()> {
        let (keys, hashes, key_mask) = keys_and_mask;
        let MergeContext {
            aggs,
            store,
            hasher,
            ..
        } = *ctx;
        let len = keys.len();
        let prime = len.min(PREFETCH_DIST);
        if K::CHEAP_REHASH || hashes.is_empty() {
            let mut ring = [0u64; PREFETCH_DIST];
            for (slot_i, &k) in keys[..prime].iter().enumerate() {
                let h = k.mask_key(key_mask).hash_key(store, hasher);
                ring[slot_i] = h;
                self.table.prefetch(table_hash(h));
            }
            for i in 0..len {
                let h = ring[i % PREFETCH_DIST];
                let ahead = i + PREFETCH_DIST;
                if ahead < len {
                    let ah = keys[ahead].mask_key(key_mask).hash_key(store, hasher);
                    ring[ahead % PREFETCH_DIST] = ah;
                    self.table.prefetch(table_hash(ah));
                    prefetch_slice_element(keys, ahead);
                }
                let pure_k = keys[i].mask_key(key_mask);
                let (slot, _inserted) =
                    self.try_probe_or_insert(pure_k, h, aggs, store, hasher, tracked, base_bytes)?;
                on_slot(&mut self.acc_words, &self.word_layout, slot, i);
            }
        } else {
            debug_assert_eq!(hashes.len(), len);
            for &h in &hashes[..prime] {
                self.table.prefetch(table_hash(h));
            }
            for i in 0..len {
                let h = hashes[i];
                let ahead = i + PREFETCH_DIST;
                if ahead < len {
                    self.table.prefetch(table_hash(hashes[ahead]));
                    prefetch_slice_element(keys, ahead);
                }
                let pure_k = keys[i].mask_key(key_mask);
                let (slot, _inserted) =
                    self.try_probe_or_insert(pure_k, h, aggs, store, hasher, tracked, base_bytes)?;
                on_slot(&mut self.acc_words, &self.word_layout, slot, i);
            }
        }
        let cur_alloc = self.allocated_bytes();
        if cur_alloc != *prev_alloc {
            *prev_alloc = cur_alloc;
            tracked.sync(base_bytes.saturating_add(cur_alloc))?;
        }
        Ok(())
    }

    /// Merges one pre-aggregated [`FlushedPart`] into `self`, computing hashes
    /// on the fly via the prefetch ring buffer.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_flushed_chunk(
        &mut self,
        chunk: &FlushedPart<K>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        self.merge_flushed_chunk_with_hashes(chunk, &[], ctx, tracked, base_bytes, prev_alloc)
    }

    /// Merges one pre-aggregated [`FlushedPart`] into `self`, reusing
    /// precomputed canonical `hashes` when non-empty.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_flushed_chunk_with_hashes(
        &mut self,
        chunk: &FlushedPart<K>,
        hashes: &[u64],
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let aggs = ctx.aggs;
        let store = ctx.store;
        let num_aggs = aggs.len();
        let plan = self.fixed_plan.clone();
        match plan {
            FixedMergePlan::Empty => self.probe_and_update_stream(
                (&chunk.keys, hashes, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |_, _, _, _| {},
            ),
            FixedMergePlan::CountStar => self.probe_and_update_stream(
                (&chunk.keys, hashes, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    acc_words[slot] = acc_words[slot].wrapping_add(chunk.accs[i].lo);
                },
            ),
            FixedMergePlan::FixedOps(ops) => self.probe_and_update_stream(
                (&chunk.keys, hashes, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, word_layout, slot, i| {
                    let stride = word_layout.stride;
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let src_base = i * num_aggs;
                    for &op in ops.iter() {
                        op.merge_flushed(gw, chunk.accs[src_base + op.agg_idx()]);
                    }
                },
            ),
            FixedMergePlan::Generic => self.probe_and_update_stream(
                (&chunk.keys, hashes, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, word_layout, slot, i| {
                    if num_aggs > 0 {
                        let stride = word_layout.stride;
                        let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                        let src_base = i * num_aggs;
                        for (ai, kind) in aggs.iter().enumerate() {
                            word_layout.merge_slot(gw, ai, kind, chunk.accs[src_base + ai], store);
                        }
                    }
                },
            ),
        }
    }

    /// Merges one raw [`PartitionScatter`] into `self` by borrowing it as a
    /// [`ScatteredSlice`].
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_scattered_chunk(
        &mut self,
        sp: &PartitionScatter<K>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        self.merge_scattered_slice(
            ScatteredSlice::from_scatter(sp),
            ctx,
            tracked,
            base_bytes,
            prev_alloc,
        )
    }

    /// Merges inline-payload keys into `self` with [`InlineFastPlan`] dispatch
    /// hoisted strictly outside the hot row loop so specialized plans execute
    /// straight-line register bit-extracts and adds with zero per-row `AggKind`
    /// or `DataType` branches.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    fn merge_scattered_inline(
        &mut self,
        keys_and_hashes: (&[K], &[u64]),
        inline: &InlinePayloadSpec,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let (keys, hashes) = keys_and_hashes;
        let stride = self.word_layout.stride;
        match inline.fast_plan {
            InlineFastPlan::CountStarSumI64Avg {
                count_off,
                sum_off,
                sum_shift,
                sum_kind,
                avg_sum_off,
                avg_shift,
                avg_kind,
            } => self.probe_and_update_stream(
                (keys, hashes, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    gw[count_off] = gw[count_off].wrapping_add(1);
                    let sv = sum_kind.extract_i64(raw, sum_shift);
                    gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                    gw[sum_off + 1] = 1;
                    let av = avg_kind.extract_f64(raw, avg_shift);
                    gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
                },
            ),
            InlineFastPlan::CountStarSumI64 {
                count_off,
                sum_off,
                sum_shift,
                sum_kind,
            } => self.probe_and_update_stream(
                (keys, hashes, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    gw[count_off] = gw[count_off].wrapping_add(1);
                    let sv = sum_kind.extract_i64(raw, sum_shift);
                    gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                    gw[sum_off + 1] = 1;
                },
            ),
            InlineFastPlan::CountStarAvg {
                count_off,
                avg_sum_off,
                avg_shift,
                avg_kind,
            } => self.probe_and_update_stream(
                (keys, hashes, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    gw[count_off] = gw[count_off].wrapping_add(1);
                    let av = avg_kind.extract_f64(raw, avg_shift);
                    gw[avg_sum_off] = (f64::from_bits(gw[avg_sum_off]) + av).to_bits();
                },
            ),
            InlineFastPlan::SumI64Only {
                sum_off,
                sum_shift,
                sum_kind,
            } => self.probe_and_update_stream(
                (keys, hashes, inline.key_mask),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    let raw = keys[i].as_u128_raw();
                    let sv = sum_kind.extract_i64(raw, sum_shift);
                    gw[sum_off] = gw[sum_off].cast_signed().wrapping_add(sv).cast_unsigned();
                    gw[sum_off + 1] = 1;
                },
            ),
            InlineFastPlan::Generic => {
                let aggs = ctx.aggs;
                let agg_to_col = &ctx.scatter_spec.agg_to_col;
                let num_aggs = aggs.len();
                self.probe_and_update_stream(
                    (keys, hashes, inline.key_mask),
                    ctx,
                    tracked,
                    base_bytes,
                    prev_alloc,
                    |acc_words, word_layout, slot, i| {
                        if num_aggs > 0 {
                            let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                            let raw = keys[i].as_u128_raw();
                            inline.update_group_words_generic(
                                gw,
                                raw,
                                aggs,
                                agg_to_col,
                                word_layout,
                            );
                        }
                    },
                )
            }
        }
    }

    /// Merges one borrowed [`ScatteredSlice`] into `self` using inline-payload
    /// register extraction (when `scatter_spec.inline_payload` is active),
    /// inline 1-word updates for single-`CountStar`, or inline row-wise
    /// [`AccWordLayout::update_from_scatter`] right after `probe_or_insert`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_scattered_slice(
        &mut self,
        sp: ScatteredSlice<'_, K>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        prev_alloc: &mut usize,
    ) -> DataFusionResult<()> {
        let aggs = ctx.aggs;
        let scatter_spec = ctx.scatter_spec;
        let store = ctx.store;
        let num_aggs = aggs.len();
        if let Some(inline) = &scatter_spec.inline_payload {
            return self.merge_scattered_inline(
                (sp.keys, sp.hashes),
                inline,
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
            );
        }
        let has_rle = !sp.run_lens.is_empty();
        let plan = self.fixed_plan.clone();
        match plan {
            FixedMergePlan::Empty => self.probe_and_update_stream(
                (sp.keys, sp.hashes, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |_, _, _, _| {},
            ),
            FixedMergePlan::CountStar => self.probe_and_update_stream(
                (sp.keys, sp.hashes, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, _, slot, i| {
                    let rl = if has_rle {
                        u64::from(sp.run_lens[i])
                    } else {
                        1
                    };
                    acc_words[slot] = acc_words[slot].wrapping_add(rl);
                },
            ),
            FixedMergePlan::FixedOps(ops) => self.probe_and_update_stream(
                (sp.keys, sp.hashes, u128::MAX),
                ctx,
                tracked,
                base_bytes,
                prev_alloc,
                |acc_words, word_layout, slot, i| {
                    let rl = if has_rle {
                        u64::from(sp.run_lens[i])
                    } else {
                        1
                    };
                    let stride = word_layout.stride;
                    let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                    for &op in ops.iter() {
                        let col = scatter_spec.agg_to_col[op.agg_idx()].map(|ci| &sp.cols[ci]);
                        op.update_scattered(gw, col, i, rl);
                    }
                },
            ),
            FixedMergePlan::Generic => {
                self.generic_replay_rows = self.generic_replay_rows.saturating_add(sp.keys.len());
                self.probe_and_update_stream(
                    (sp.keys, sp.hashes, u128::MAX),
                    ctx,
                    tracked,
                    base_bytes,
                    prev_alloc,
                    |acc_words, word_layout, slot, i| {
                        if num_aggs > 0 {
                            let rl = if has_rle {
                                u64::from(sp.run_lens[i])
                            } else {
                                1
                            };
                            let stride = word_layout.stride;
                            let gw = &mut acc_words[slot * stride..(slot + 1) * stride];
                            for (ai, kind) in aggs.iter().enumerate() {
                                let col = scatter_spec.agg_to_col[ai].map(|ci| &sp.cols[ci]);
                                word_layout.update_from_scatter(gw, ai, kind, col, (i, rl), store);
                            }
                        }
                    },
                )
            }
        }
    }

    /// Merges flushed and raw scattered chunks into `self`, stream-freeing
    /// drained chunks and releasing ingest reservations when `release_ingest` is `true`.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if incremental memory
    /// reservation hits the task memory pool limit.
    pub(crate) fn merge_chunks(
        &mut self,
        mut flushed: Vec<FlushedPart<K>>,
        mut scattered: Vec<PartitionScatter<K>>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        release_ingest: bool,
    ) -> DataFusionResult<()> {
        let mut prev_alloc = self.allocated_bytes();
        for chunk in flushed.drain(..) {
            let freed = chunk.allocated_bytes();
            self.merge_flushed_chunk(&chunk, ctx, tracked, base_bytes, &mut prev_alloc)?;
            drop(chunk);
            if release_ingest {
                ctx.ingest_res.release(freed);
            }
        }
        for sp in scattered.drain(..) {
            let freed = sp.allocated_bytes();
            self.merge_scattered_chunk(&sp, ctx, tracked, base_bytes, &mut prev_alloc)?;
            drop(sp);
            if release_ingest {
                ctx.ingest_res.release(freed);
            }
        }
        Ok(())
    }

    /// Emits finalized groups for a direct-path partition (with optional `HAVING`
    /// filtering, `NULL` side group, and zero-alloc Top-K).
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if memory reservation,
    /// key decoding, or `RecordBatch` construction fails.
    pub(crate) fn emit_results(
        self,
        null_group: Option<Vec<AccSlot>>,
        ctx: &MergeContext<'_>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        key_sort_val: &impl Fn(Option<K>, usize) -> BorrowedSortVal<'static>,
        decode_keys: &impl Fn(&[Option<K>]) -> DataFusionResult<Vec<ArrayRef>>,
    ) -> DataFusionResult<Vec<RecordBatch>> {
        let MergeContext {
            aggs,
            mode,
            having,
            top_k,
            num_key_cols,
            store,
            output_schema,
            ..
        } = *ctx;
        let num_aggs = aggs.len();
        let stride = self.word_layout.stride;
        let mut row_scratch = Vec::with_capacity(num_aggs);
        if let Some(spec) = top_k {
            let mut heap: StreamingTopK<Option<K>> =
                StreamingTopK::try_new(spec, num_key_cols, aggs, tracked, base_bytes)?;
            if let Some(null_accs) = null_group {
                heap.push_candidate(
                    None,
                    &null_accs,
                    |ci| key_sort_val(None, ci),
                    store,
                    tracked,
                    base_bytes,
                )?;
            }
            let mut primary_gate = heap.primary_word_threshold();
            for (gi, &k) in self.keys.iter().enumerate() {
                let gw = if stride > 0 {
                    &self.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                if let Some(gate) = primary_gate
                    && gate.rejects_words(gw, &self.word_layout)
                {
                    continue;
                }
                self.word_layout.unpack_group(gw, aggs, &mut row_scratch);
                if !having.is_empty() && !matches_all_having(having, &row_scratch, aggs) {
                    continue;
                }
                heap.push_candidate(
                    Some(k),
                    &row_scratch,
                    |ci| key_sort_val(Some(k), ci),
                    store,
                    tracked,
                    base_bytes,
                )?;
                primary_gate = heap.primary_word_threshold();
            }
            let (top_keys, top_accs) = heap.finish(tracked, base_bytes)?;
            if top_keys.is_empty() {
                return Ok(Vec::new());
            }
            let num_groups = top_keys.len();
            let key_arrays = decode_keys(&top_keys)?;
            return build_output_batches(
                output_schema,
                key_arrays,
                aggs,
                mode,
                &top_accs,
                num_groups,
                store,
            );
        }
        let out_len = self.keys.len() + usize::from(null_group.is_some());
        let out_buf_bytes = out_len
            .saturating_mul(size_of::<Option<K>>())
            .saturating_add(
                out_len
                    .saturating_mul(num_aggs)
                    .saturating_mul(size_of::<AccSlot>()),
            );
        tracked.try_grow_to(base_bytes.saturating_add(out_buf_bytes))?;
        let mut out_keys: Vec<Option<K>> = Vec::with_capacity(out_len);
        let mut out_accs: Vec<AccSlot> = Vec::with_capacity(out_len.saturating_mul(num_aggs));
        if let Some(null_accs) = null_group {
            out_keys.push(None);
            out_accs.extend_from_slice(&null_accs);
        }
        if having.is_empty() {
            for (gi, &k) in self.keys.iter().enumerate() {
                out_keys.push(Some(k));
                let gw = if stride > 0 {
                    &self.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                for (ai, kind) in aggs.iter().enumerate() {
                    out_accs.push(self.word_layout.read_slot(gw, ai, kind));
                }
            }
        } else {
            for (gi, &k) in self.keys.iter().enumerate() {
                let gw = if stride > 0 {
                    &self.acc_words[gi * stride..(gi + 1) * stride]
                } else {
                    &[]
                };
                self.word_layout.unpack_group(gw, aggs, &mut row_scratch);
                if matches_all_having(having, &row_scratch, aggs) {
                    out_keys.push(Some(k));
                    out_accs.extend_from_slice(&row_scratch);
                }
            }
        }
        if out_keys.is_empty() {
            return Ok(Vec::new());
        }
        let num_groups = out_keys.len();
        let key_arrays = decode_keys(&out_keys)?;
        build_output_batches(
            output_schema,
            key_arrays,
            aggs,
            mode,
            &out_accs,
            num_groups,
            store,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::*;
    use crate::oracle::vortex_engine::german_str::BYTE_HASHER_SEED;

    /// Verifies [`MergeTable::try_with_capacity`] rejects oversized initial
    /// capacity under a tight [`GreedyMemoryPool`] BEFORE allocating, and
    /// [`MergeTable::try_probe_or_insert`] rejects rehash growth BEFORE
    /// mutating while allowing duplicate-key probes at the capacity boundary,
    /// settling `pool.reserved()` to `0` on drop.
    #[test]
    fn merge_table_rejects_oversized_initial_capacity_and_rehash_before_allocating() {
        let aggs = [AggKind::CountStar];
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

        // 1. Oversized initial capacity must fail pre-admission BEFORE allocating.
        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let mut tiny_res = TrackedReservation::new("merge_table_tiny", &tiny_pool);
        let err = MergeTable::<u64>::try_with_capacity(16_384, &aggs, &mut tiny_res, 0)
            .err()
            .expect("oversized initial capacity must fail pre-admission");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(tiny_res.reserved(), 0);
        drop(tiny_res);
        assert_eq!(tiny_pool.reserved(), 0);

        // 2. Exact budget for 12 entries (75% load factor of 16-bucket FlatTagTable):
        //    duplicate probe at boundary succeeds; 13th distinct key triggers rehash
        //    coexistence peak and must fail BEFORE allocating or mutating `table`.
        let init_budget = MergeTable::<u64>::estimate_capacity_bytes(12, &aggs);
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(init_budget));
        let mut tight_res = TrackedReservation::new("merge_table_rehash", &tight_pool);
        let mut table = MergeTable::<u64>::try_with_capacity(12, &aggs, &mut tight_res, 0)
            .expect("initial 12-group capacity fits exact budget");

        for k in 0_u64..12 {
            let h = k.hash_key(&store, &hasher);
            let (slot, inserted) = table
                .try_probe_or_insert(k, h, &aggs, &store, &hasher, &mut tight_res, 0)
                .expect("12 initial groups fit without rehash");
            assert!(inserted);
            assert_eq!(slot, usize::try_from(k).expect("k fits usize"));
        }

        // Duplicate key at the 75% capacity boundary must NOT trigger false OOM.
        let dup_h = 5_u64.hash_key(&store, &hasher);
        let (dup_slot, dup_inserted) = table
            .try_probe_or_insert(5_u64, dup_h, &aggs, &store, &hasher, &mut tight_res, 0)
            .expect("duplicate probe at boundary must succeed");
        assert!(!dup_inserted);
        assert_eq!(dup_slot, 5);

        let table_alloc_before = table.table.allocation_size();
        let keys_len_before = table.keys.len();

        // 13th distinct key requires FlatTagTable growth + Vec growth and must fail
        // BEFORE mutating table state.
        let overflow_h = 12_u64.hash_key(&store, &hasher);
        let rehash_err = table
            .try_probe_or_insert(
                12_u64,
                overflow_h,
                &aggs,
                &store,
                &hasher,
                &mut tight_res,
                0,
            )
            .expect_err("rehash beyond tight pool must fail pre-admission");
        assert!(matches!(rehash_err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(table.keys.len(), keys_len_before);
        assert_eq!(table.table.allocation_size(), table_alloc_before);

        drop(table);
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies that an empty reusable [`MergeTable`] with `stride = 5` reserves
    /// `acc_words` in one `reserve(stride)` call (capacity `5`, never `0 -> 4 -> 8`)
    /// so actual allocation never exceeds the exact pre-admitted budget.
    #[test]
    fn merge_table_stride_five_first_insert_fits_exact_pre_admitted_budget() {
        let aggs = [
            AggKind::CountStar,
            AggKind::CountStar,
            AggKind::CountStar,
            AggKind::CountStar,
            AggKind::CountStar,
        ];
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

        let mut table = MergeTable::<u64>::new(&aggs);
        assert_eq!(table.word_layout.stride, 5);
        let (table_peak, vec_growth) = table.next_insert_peak_growth_bytes();
        let exact_budget = table_peak + vec_growth;

        let exact_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(exact_budget));
        let mut tracked = TrackedReservation::new("merge_table_stride5", &exact_pool);

        let h = 42_u64.hash_key(&store, &hasher);
        let (slot, inserted) = table
            .try_probe_or_insert(42_u64, h, &aggs, &store, &hasher, &mut tracked, 0)
            .expect("stride-5 first insert must fit exact pre-admitted budget");
        assert!(inserted);
        assert_eq!(slot, 0);
        assert_eq!(table.acc_words.capacity(), 5);
        assert_eq!(table.allocated_bytes(), exact_budget);
        assert_eq!(exact_pool.reserved(), exact_budget);

        drop(table);
        drop(tracked);
        assert_eq!(exact_pool.reserved(), 0);
    }

    /// Synthetic non-cheap [`GroupKey`] (`CHEAP_REHASH = false`) used to verify
    /// that carried-hash paths still allocate and reuse `MergeTable::hashes`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct NonCheapTestKey(u64);

    impl GroupKey for NonCheapTestKey {
        const STORES_HASH: bool = true;
        const CHEAP_REHASH: bool = false;
        const ZERO: Self = Self(0);

        fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
            crate::oracle::vortex_engine::german_str::mix_u64(self.0)
        }

        fn eq_key(self, other: Self, _store: &StrStore<'_>) -> bool {
            self.0 == other.0
        }

        fn tag_arena_id(self, _worker_idx: u16) -> Self {
            self
        }
    }

    /// Verifies that [`MergeTable<u128>`] (`CHEAP_REHASH == true`) keeps
    /// `hashes.capacity() == 0` across growth/rehash and `try_reserve_initial`,
    /// while non-cheap keys (`CHEAP_REHASH == false`) still populate and reuse
    /// `MergeTable::hashes`, and all memory reservations release cleanly on drop.
    #[test]
    fn merge_table_skips_hashes_for_cheap_keys_and_caches_for_non_cheap_keys() {
        let aggs = [AggKind::CountStar];
        let store = StrStore::new(&[], &[]);
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        let mut tracked = TrackedReservation::new("merge_table_u128_rehash", &pool);

        // 1. Incremental growth from empty triggers multiple FlatTagTable rehashes
        //    for `u128` (`CHEAP_REHASH == true`) while keeping `hashes` at 0 capacity.
        let mut table = MergeTable::<u128>::new(&aggs);
        for k in 0_u128..512 {
            let h = k.hash_key(&store, &hasher);
            let (slot, inserted) = table
                .try_probe_or_insert(k, h, &aggs, &store, &hasher, &mut tracked, 0)
                .expect("insert u128");
            assert!(inserted);
            assert_eq!(slot, usize::try_from(k).expect("fits usize"));
        }
        assert_eq!(table.keys.len(), 512);
        assert_eq!(table.hashes.capacity(), 0);
        assert!(table.hashes.is_empty());
        for i in 0..512usize {
            let k = table.keys[i];
            let expected_h = k.hash_key(&store, &hasher);
            let (slot, inserted) = table
                .try_probe_or_insert(k, expected_h, &aggs, &store, &hasher, &mut tracked, 0)
                .expect("duplicate probe u128");
            assert!(!inserted);
            assert_eq!(slot, i);
        }
        drop(table);
        drop(tracked);
        assert_eq!(pool.reserved(), 0);

        // 2. Non-cheap key (`CHEAP_REHASH == false`) still populates and reuses
        //    `table.hashes` across FlatTagTable growth/rehash.
        let mut nc_tracked = TrackedReservation::new("merge_table_non_cheap", &pool);
        let mut nc_table = MergeTable::<NonCheapTestKey>::new(&aggs);
        for k in 0_u64..512 {
            let key = NonCheapTestKey(k);
            let h = key.hash_key(&store, &hasher);
            let (slot, inserted) = nc_table
                .try_probe_or_insert(key, h, &aggs, &store, &hasher, &mut nc_tracked, 0)
                .expect("insert non-cheap");
            assert!(inserted);
            assert_eq!(slot, usize::try_from(k).expect("fits usize"));
        }
        assert_eq!(nc_table.keys.len(), 512);
        assert_eq!(nc_table.hashes.len(), 512);
        for i in 0..512usize {
            let k = nc_table.keys[i];
            assert_eq!(nc_table.hashes[i], k.hash_key(&store, &hasher));
            let (slot, inserted) = nc_table
                .try_probe_or_insert(
                    k,
                    nc_table.hashes[i],
                    &aggs,
                    &store,
                    &hasher,
                    &mut nc_tracked,
                    0,
                )
                .expect("duplicate probe non-cheap");
            assert!(!inserted);
            assert_eq!(slot, i);
        }
        drop(nc_table);
        drop(nc_tracked);
        assert_eq!(pool.reserved(), 0);

        // 3. `try_reserve_initial` pre-sizes cleanly when budget allows (keeping
        //    `hashes.capacity() == 0` for `u128`) and falls back gracefully
        //    without mutating state under a tight pool.
        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let mut tiny_res = TrackedReservation::new("merge_table_init_tight", &tiny_pool);
        let mut tight_table = MergeTable::<u128>::new(&aggs);
        assert!(!tight_table.try_reserve_initial(4096, &aggs, &mut tiny_res, 0));
        assert_eq!(tight_table.table.allocation_size(), 0);
        assert_eq!(tight_table.hashes.capacity(), 0);
        drop(tight_table);
        drop(tiny_res);
        assert_eq!(tiny_pool.reserved(), 0);

        let mut ok_res = TrackedReservation::new("merge_table_init_ok", &pool);
        let mut pre_table = MergeTable::<u128>::new(&aggs);
        assert!(pre_table.try_reserve_initial(256, &aggs, &mut ok_res, 0));
        assert_eq!(pre_table.hashes.capacity(), 0);
        assert!(pre_table.fast_insert_limit >= 256);
        let alloc_before = pre_table.table.allocation_size();
        for k in 0_u128..256 {
            let h = k.hash_key(&store, &hasher);
            let (_, inserted) = pre_table
                .try_probe_or_insert(k, h, &aggs, &store, &hasher, &mut ok_res, 0)
                .expect("pre-sized insert");
            assert!(inserted);
        }
        assert_eq!(pre_table.hashes.capacity(), 0);
        assert_eq!(
            pre_table.table.allocation_size(),
            alloc_before,
            "pre-sized table must not rehash within initial capacity"
        );
        drop(pre_table);
        drop(ok_res);
        assert_eq!(pool.reserved(), 0);
    }
}
