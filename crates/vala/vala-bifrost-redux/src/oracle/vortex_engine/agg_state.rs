//! Orthogonal composable accumulators (`Final` and `Partial` output schemas)
//! and Structure-of-Arrays (SoA) native-width [`TypedScatterCol`] buffers.
//!
//! Every aggregate function is represented by an [`AggKind`] and backed by a
//! compact 16-byte [`AccSlot`]. [`AccSlot`] emits both:
//! - [`AggregateOutputMode::Final`] — final SQL result arrays (`COUNT`, `SUM`,
//!   `AVG`, `MIN`, `MAX`, `COUNT(DISTINCT)`).
//! - [`AggregateOutputMode::Partial`] — DataFusion's exact intermediate
//!   accumulator state arrays so distributed follower pods execute
//!   `VortexAggregateExec(Partial)` seamlessly underneath the leader's
//!   `AggregateExec(Final)`.
//!
//! During Phase 1 radix scatter, [`ScatterSpec`] deduplicates input columns
//! across aggregates and scatters each referenced column at its native width
//! (`u8` validity-only for `COUNT(col)`, `i16`, `i32`, `i64`, `u64`, `f64`, or
//! `GermanStr`) with a lazily allocated [`NullBufferBuilder`]; `COUNT(*)`
//! scatters `0 B/row`.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::array::{
    Array as _, ArrayRef, ArrowPrimitiveType, Float64Builder, Int64Builder, PrimitiveBuilder,
    UInt64Builder,
};
use arrow::datatypes::{
    DataType, Date32Type, Date64Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use num_traits::ToPrimitive as _;
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::topk::{CANCEL_POLL_INTERVAL, check_cancel};

use super::german_str::{GermanStr, StrStore};
use super::key_layout::decode_german_str_array;
use super::vector::{
    DecodedSegment, WorkerScratch, col_is_valid_row, read_f64_col_row, read_i64_col_row,
    read_str_col_row, read_u64_col_row, resolve_f64_segment, resolve_i64_segment,
    resolve_str_segment, resolve_u64_segment, resolve_valid_segment,
};

/// Borrowed view over a segment's resolved scatter columns paired with the
/// `agg_to_col` mapping from [`ScatterSpec`].
///
/// Obtaining a `ResolvedSegment` proves that [`ResolvedScatterCol`] buffers
/// have already been resolved for the current [`DecodedSegment`], eliminating
/// out-of-band `resolved_ready: bool` flags.
#[derive(Clone, Copy)]
pub(crate) struct ResolvedSegment<'a> {
    /// Segment-resolved scatter columns indexed by scatter column index.
    pub(crate) cols: &'a [ResolvedScatterCol],
    /// Mapping from aggregate index `0..aggs.len()` to scatter column index.
    pub(crate) agg_to_col: &'a [Option<usize>],
}

impl<'a> ResolvedSegment<'a> {
    /// Returns an empty [`ResolvedSegment`] for aggregate plans with no scatter
    /// columns (`COUNT(*)` only).
    #[inline]
    pub(crate) fn empty(agg_to_col: &'a [Option<usize>]) -> Self {
        Self {
            cols: &[],
            agg_to_col,
        }
    }

    /// Returns the resolved scatter column for aggregate index `agg_idx`, if any.
    #[inline]
    pub(crate) fn col_for_agg(&self, agg_idx: usize) -> Option<&'a ResolvedScatterCol> {
        self.agg_to_col[agg_idx].map(|ci| &self.cols[ci])
    }

    /// Scatters all resolved columns for a contiguous tail `start_row..` into
    /// `dsts` according to `part_indices`.
    #[inline]
    pub(crate) fn scatter_contiguous<K: super::key_layout::GroupKey>(
        &self,
        start_row: usize,
        part_indices: &[u8],
        dsts: &mut [super::partitions::PartitionScatter<K>],
    ) {
        for (ci, resolved) in self.cols.iter().enumerate() {
            resolved.scatter_by_indices(start_row, part_indices, dsts, ci);
        }
    }

    /// Scatters all resolved columns for selected `row_indices` into `dsts`
    /// according to `part_indices`.
    #[inline]
    pub(crate) fn scatter_selected<K: super::key_layout::GroupKey>(
        &self,
        row_indices: &[u32],
        part_indices: &[u8],
        dsts: &mut [super::partitions::PartitionScatter<K>],
    ) {
        for (ci, resolved) in self.cols.iter().enumerate() {
            resolved.scatter_by_row_indices(row_indices, part_indices, dsts, ci);
        }
    }
}

/// Concrete row-selection adapter unifying dense (`0..len`) and filtered
/// (`&[u32]`) segment ingestion without virtual dispatch or per-row branching
/// on an `Option` inside hot loops.
#[derive(Clone, Copy)]
pub(crate) enum RowSelection<'a> {
    /// Dense segment rows `0..seg.len`.
    Dense,
    /// Explicitly selected segment row indices.
    Selected(&'a [u32]),
}

impl<'a> RowSelection<'a> {
    /// Returns the source segment row index at selection position `pos`.
    #[inline]
    pub(crate) fn row_at(self, pos: usize) -> usize {
        match self {
            Self::Dense => pos,
            Self::Selected(rows) => rows[pos] as usize,
        }
    }

    /// Returns the optional prefix slice of selected row indices for L2 column
    /// updates (`None` for dense `0..count`, `Some(&rows[..count])` for selected).
    #[inline]
    pub(crate) fn prefix_slice(self, count: usize) -> Option<&'a [u32]> {
        match self {
            Self::Dense => None,
            Self::Selected(rows) => Some(&rows[..count]),
        }
    }
}

/// Narrows a `Float32` `MIN`/`MAX` accumulator value stored as `f64` back to
/// `f32`, preserving `NaN`, `±Inf`, and signed zero (`-0.0`).
#[inline]
fn narrow_f64_to_f32(v: f64) -> f32 {
    if v.is_nan() {
        if v.is_sign_negative() {
            -f32::NAN
        } else {
            f32::NAN
        }
    } else if v.is_infinite() {
        if v.is_sign_negative() {
            f32::NEG_INFINITY
        } else {
            f32::INFINITY
        }
    } else {
        v.to_f32().unwrap_or(if v.is_sign_negative() {
            f32::NEG_INFINITY
        } else {
            f32::INFINITY
        })
    }
}

/// Whether [`VortexAggregateExec`] emits final SQL aggregate values or
/// DataFusion's intermediate `Partial` accumulator state arrays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggregateOutputMode {
    /// Emit final aggregate result columns (single-node coordinator).
    Final,
    /// Emit DataFusion intermediate `Partial` state columns (distributed follower).
    Partial,
}

/// Supported orthogonal aggregate operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggKind {
    /// `COUNT(*)` or `COUNT(1)`.
    CountStar,
    /// `COUNT(col)` (counts non-null values of any column type).
    Count {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
    },
    /// `SUM(col)` accumulating into `i64`, `u64`, or `f64`.
    Sum {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
        /// Final/partial sum output data type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `AVG(col)` accumulating `(count: u64, sum: f64)`.
    Avg {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MIN(col)` over numeric, date, or timestamp types.
    Min {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MAX(col)` over numeric, date, or timestamp types.
    Max {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
        /// Whether the input column may contain SQL `NULL`.
        input_nullable: bool,
    },
    /// `MIN(col)` over UTF-8 or binary string types.
    MinBytes {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
    },
    /// `MAX(col)` over UTF-8 or binary string types.
    MaxBytes {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
    },
}

impl AggKind {
    /// Returns `true` when this aggregate uses floating-point accumulation.
    #[inline]
    pub(crate) fn is_float(&self) -> bool {
        match self {
            Self::Sum { output_type, .. } => {
                matches!(output_type, DataType::Float64 | DataType::Float32)
            }
            Self::Avg { .. } => true,
            Self::Min { data_type, .. } | Self::Max { data_type, .. } => {
                matches!(data_type, DataType::Float32 | DataType::Float64)
            }
            _ => false,
        }
    }

    /// Returns `true` when this aggregate requires unsigned `u64` semantics.
    #[inline]
    pub(crate) fn is_unsigned_u64(&self) -> bool {
        match self {
            Self::Sum { output_type, .. } => matches!(output_type, DataType::UInt64),
            Self::Min { data_type, .. } | Self::Max { data_type, .. } => {
                matches!(data_type, DataType::UInt64)
            }
            _ => false,
        }
    }

    /// Returns the projected input column index for this aggregate, or `None`
    /// for `COUNT(*)`.
    #[inline]
    pub(crate) const fn proj_col(&self) -> Option<usize> {
        match self {
            Self::CountStar => None,
            Self::Count { proj_col, .. }
            | Self::Sum { proj_col, .. }
            | Self::Avg { proj_col, .. }
            | Self::Min { proj_col, .. }
            | Self::Max { proj_col, .. }
            | Self::MinBytes { proj_col, .. }
            | Self::MaxBytes { proj_col, .. } => Some(*proj_col),
        }
    }

    /// Returns the number of 64-bit state words required by this aggregate in
    /// compact word-packed Phase 2 storage (`1` = 8 B for `CountStar`/`Count`;
    /// `2` = 16 B for `Sum`/`Avg`/`Min`/`Max`/`MinBytes`/`MaxBytes`).
    #[inline]
    pub(crate) const fn word_count(&self) -> usize {
        match self {
            Self::CountStar | Self::Count { .. } => 1,
            Self::Sum { .. }
            | Self::Avg { .. }
            | Self::Min { .. }
            | Self::Max { .. }
            | Self::MinBytes { .. }
            | Self::MaxBytes { .. } => 2,
        }
    }

    /// Returns the number of Arrow output columns emitted by this aggregate in `mode`.
    #[inline]
    pub(crate) const fn output_col_count(&self, mode: AggregateOutputMode) -> usize {
        match (self, mode) {
            (Self::Avg { .. }, AggregateOutputMode::Partial) => 2,
            _ => 1,
        }
    }

    /// Returns the exact Arrow [`DataType`]s emitted by this aggregate in
    /// [`AggregateOutputMode::Partial`], used by the planner to validate schema compatibility.
    pub(crate) fn partial_state_types(&self) -> Vec<DataType> {
        match self {
            Self::CountStar | Self::Count { .. } => vec![DataType::Int64],
            Self::Sum { output_type, .. } => vec![output_type.clone()],
            Self::Avg { .. } => vec![DataType::UInt64, DataType::Float64],
            Self::Min { data_type, .. }
            | Self::Max { data_type, .. }
            | Self::MinBytes { data_type, .. }
            | Self::MaxBytes { data_type, .. } => vec![data_type.clone()],
        }
    }

    /// Returns the referenced `proj_col` and its [`ScatterColKind`], or `None`
    /// when this aggregate requires no scattered input column (`CountStar`).
    pub(crate) fn scatter_requirement(&self) -> Option<(usize, ScatterColKind)> {
        match self {
            Self::CountStar => None,
            Self::Count { proj_col, .. } => Some((*proj_col, ScatterColKind::Bool)),
            Self::Sum {
                proj_col,
                input_type,
                ..
            }
            | Self::Avg {
                proj_col,
                input_type,
                ..
            } => Some((*proj_col, ScatterColKind::from_data_type(input_type))),
            Self::Min {
                proj_col,
                data_type,
                ..
            }
            | Self::Max {
                proj_col,
                data_type,
                ..
            }
            | Self::MinBytes {
                proj_col,
                data_type,
            }
            | Self::MaxBytes {
                proj_col,
                data_type,
            } => Some((*proj_col, ScatterColKind::from_data_type(data_type))),
        }
    }

    /// Returns `(proj_col, data_type, input_nullable)` for aggregates that
    /// consume a scattered input column, or `None` for `CountStar`/`CountDistinct`.
    pub(crate) fn inline_payload_input(&self) -> Option<(usize, &DataType, bool)> {
        match self {
            Self::CountStar => None,
            Self::Count {
                proj_col,
                input_type,
            } => Some((*proj_col, input_type, true)),
            Self::Sum {
                proj_col,
                input_type,
                input_nullable,
                ..
            }
            | Self::Avg {
                proj_col,
                input_type,
                input_nullable,
            } => Some((*proj_col, input_type, *input_nullable)),
            Self::Min {
                proj_col,
                data_type,
                input_nullable,
            }
            | Self::Max {
                proj_col,
                data_type,
                input_nullable,
            } => Some((*proj_col, data_type, *input_nullable)),
            Self::MinBytes {
                proj_col,
                data_type,
            }
            | Self::MaxBytes {
                proj_col,
                data_type,
            } => Some((*proj_col, data_type, true)),
        }
    }
}

/// Compact word-packed accumulator layout for Phase 2 hash tables.
///
/// `CountStar`, `Count`, and `CountDistinct` occupy **1 `u64` word (8 B)**
/// instead of a 16-byte [`AccSlot`]; `Sum`, `Avg`, `Min`, `Max`, `MinBytes`,
/// and `MaxBytes` occupy **2 `u64` words (16 B)**, except that any non-null
/// `Avg` reuses an existing `CountStar` (or earlier non-null `Avg`) count word
/// and occupies **1 `u64` word (8 B)** for its sum alone.
pub(crate) struct AccWordLayout {
    /// Total `u64` words per group.
    pub(crate) stride: usize,
    /// Word offset of each aggregate within a group's `stride`-word slice.
    pub(crate) offsets: Vec<usize>,
    /// Optional shared `u64` count-word offset for non-null `AVG` aggregates
    /// that reuse an existing `COUNT(*)` or non-null `AVG` count word.
    pub(crate) shared_count_offsets: Vec<Option<usize>>,
}

impl AccWordLayout {
    /// Non-null averages store one sum each and need one count only if
    /// COUNT(*) does not already supply it, regardless of aggregate order.
    pub(crate) fn stride_for(aggs: &[AggKind]) -> usize {
        let mut words = 0;
        let mut has_count = false;
        let mut needs_count = false;
        for kind in aggs {
            if matches!(
                kind,
                AggKind::Avg {
                    input_nullable: false,
                    ..
                }
            ) {
                needs_count = true;
                words += 1;
            } else {
                has_count |= matches!(kind, AggKind::CountStar);
                words += kind.word_count();
            }
        }
        words + usize::from(needs_count && !has_count)
    }

    /// Both offset arrays remain live for the lifetime of a reusable table.
    pub(crate) fn backing_bytes(len: usize) -> usize {
        len.saturating_mul(size_of::<usize>() + size_of::<Option<usize>>())
    }

    /// Builds a compact word-packed layout for `aggs`, deduplicating count
    /// words across `COUNT(*)` and non-null `AVG` aggregates.
    #[must_use]
    pub(crate) fn new(aggs: &[AggKind]) -> Self {
        let mut offsets = Vec::with_capacity(aggs.len());
        let mut shared_count_offsets = vec![None; aggs.len()];
        let has_count_star = aggs.iter().any(|k| matches!(k, AggKind::CountStar));

        let mut stride = 0usize;
        let mut count_word_offset: Option<usize> = None;
        for (ai, kind) in aggs.iter().enumerate() {
            offsets.push(stride);
            match kind {
                AggKind::CountStar => {
                    if count_word_offset.is_none() {
                        count_word_offset = Some(stride);
                    }
                    stride += 1;
                }
                AggKind::Avg {
                    input_nullable: false,
                    ..
                } => {
                    if has_count_star {
                        stride += 1;
                    } else if let Some(c_off) = count_word_offset {
                        shared_count_offsets[ai] = Some(c_off);
                        stride += 1;
                    } else {
                        count_word_offset = Some(stride + 1);
                        stride += 2;
                    }
                }
                _ => {
                    stride += kind.word_count();
                }
            }
        }
        if has_count_star {
            for (ai, kind) in aggs.iter().enumerate() {
                if matches!(
                    kind,
                    AggKind::Avg {
                        input_nullable: false,
                        ..
                    }
                ) {
                    shared_count_offsets[ai] = count_word_offset;
                }
            }
        }
        Self {
            stride,
            offsets,
            shared_count_offsets,
        }
    }

    /// Appends one group's initial identity accumulator words to `dst`.
    #[inline]
    pub(crate) fn init_group(&self, dst: &mut Vec<u64>, aggs: &[AggKind]) {
        for (ai, kind) in aggs.iter().enumerate() {
            if kind.word_count() == 1 || self.shared_count_offsets[ai].is_some() {
                dst.push(0);
            } else {
                let slot = AccSlot::init(kind);
                dst.push(slot.lo);
                dst.push(slot.hi);
            }
        }
    }

    /// Reads aggregate `agg_idx` (`kind`) from `group_words` as an [`AccSlot`].
    #[inline]
    pub(crate) fn read_slot(&self, group_words: &[u64], agg_idx: usize, kind: &AggKind) -> AccSlot {
        let offset = self.offsets[agg_idx];
        if let Some(count_off) = self.shared_count_offsets[agg_idx] {
            AccSlot {
                lo: group_words[offset],
                hi: group_words[count_off],
            }
        } else if kind.word_count() == 1 {
            AccSlot {
                lo: group_words[offset],
                hi: 0,
            }
        } else {
            AccSlot {
                lo: group_words[offset],
                hi: group_words[offset + 1],
            }
        }
    }

    /// Merges a pre-aggregated [`AccSlot`] for `agg_idx` into `group_words`.
    #[inline]
    pub(crate) fn merge_slot(
        &self,
        group_words: &mut [u64],
        agg_idx: usize,
        kind: &AggKind,
        other: AccSlot,
        store: &StrStore<'_>,
    ) {
        let offset = self.offsets[agg_idx];
        if self.shared_count_offsets[agg_idx].is_some() {
            let sum = f64::from_bits(group_words[offset]) + f64::from_bits(other.lo);
            group_words[offset] = sum.to_bits();
        } else if kind.word_count() == 1 {
            group_words[offset] = group_words[offset].wrapping_add(other.lo);
        } else {
            let mut slot = AccSlot {
                lo: group_words[offset],
                hi: group_words[offset + 1],
            };
            slot.merge(kind, other, store);
            group_words[offset] = slot.lo;
            group_words[offset + 1] = slot.hi;
        }
    }

    /// Updates `group_words` for `agg_idx` from a scattered SoA value at `row_and_len`.
    #[inline]
    pub(crate) fn update_from_scatter(
        &self,
        group_words: &mut [u64],
        agg_idx: usize,
        kind: &AggKind,
        scatter_col: Option<&TypedScatterCol>,
        row_and_len: (usize, u64),
        store: &StrStore<'_>,
    ) {
        let (row, run_len) = row_and_len;
        let offset = self.offsets[agg_idx];
        if self.shared_count_offsets[agg_idx].is_some() {
            if let Some(col) = scatter_col
                && let Some(v) = col.get_f64(row)
            {
                let sum = f64::from_bits(group_words[offset]) + v * run_len.to_f64().unwrap_or(0.0);
                group_words[offset] = sum.to_bits();
            }
            return;
        }
        match kind {
            AggKind::CountStar => {
                group_words[offset] = group_words[offset].wrapping_add(run_len);
            }
            AggKind::Count { .. } => {
                if let Some(col) = scatter_col
                    && col.is_valid(row)
                {
                    group_words[offset] = group_words[offset].wrapping_add(run_len);
                }
            }
            _ => {
                let mut slot = AccSlot {
                    lo: group_words[offset],
                    hi: group_words[offset + 1],
                };
                slot.update_from_scatter(kind, scatter_col, row, run_len, store);
                group_words[offset] = slot.lo;
                group_words[offset + 1] = slot.hi;
            }
        }
    }

    /// Unpacks one group's `stride`-word slice into `dst` (reusing `dst`'s capacity).
    #[inline]
    pub(crate) fn unpack_group(
        &self,
        group_words: &[u64],
        aggs: &[AggKind],
        dst: &mut Vec<AccSlot>,
    ) {
        dst.clear();
        for (ai, kind) in aggs.iter().enumerate() {
            dst.push(self.read_slot(group_words, ai, kind));
        }
    }
}

/// Compact 16-byte accumulator state slot for one `(group, aggregate)` pair.
///
/// Encoding by [`AggKind`]:
/// Pre-resolved aggregate input values for the active dictionary codes of one
/// segment in same-dict co-pre-aggregation.
///
/// Built once per aggregate per segment outside the `active_codes` loop so
/// inner accumulation performs zero `WorkerScratch` or `DictValuesCache`
/// lookups and zero `ahash` calls for `MIN`/`MAX` byte accumulators.
pub(crate) enum PreResolvedDictAgg {
    /// `COUNT(*)`.
    CountStar,
    /// `COUNT(col)`: `1` when dictionary entry is valid, `0` when `NULL`.
    CountValid(Vec<u8>),
    /// `SUM(col)` as `i64`.
    SumI64(Vec<Option<i64>>),
    /// `SUM(col)` as `u64`.
    SumU64(Vec<Option<u64>>),
    /// `SUM(col)` as `f64`.
    SumF64(Vec<Option<f64>>),
    /// `AVG(col)` as `f64`.
    AvgF64(Vec<Option<f64>>),
    /// `MIN`/`MAX(col)` as `i64`.
    MinMaxI64 {
        /// `true` for `MIN`, `false` for `MAX`.
        is_min: bool,
        /// Per-active-code values.
        vals: Vec<Option<i64>>,
    },
    /// `MIN`/`MAX(col)` as `u64`.
    MinMaxU64 {
        /// `true` for `MIN`, `false` for `MAX`.
        is_min: bool,
        /// Per-active-code values.
        vals: Vec<Option<u64>>,
    },
    /// `MIN`/`MAX(col)` as `f64`.
    MinMaxF64 {
        /// `true` for `MIN`, `false` for `MAX`.
        is_min: bool,
        /// Per-active-code values.
        vals: Vec<Option<f64>>,
    },
    /// `MIN`/`MAX(col)` over UTF-8/binary strings (`GermanStr::NULL` for nulls, zero hashing).
    MinMaxBytes {
        /// `true` for `MIN`, `false` for `MAX`.
        is_min: bool,
        /// Per-active-code [`GermanStr`] handles.
        vals: Vec<GermanStr>,
    },
}

impl PreResolvedDictAgg {
    /// Estimates heap bytes retained by this pre-resolved dictionary buffer.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::CountStar => 0,
            Self::CountValid(v) => v.capacity(),
            Self::SumI64(v) | Self::MinMaxI64 { vals: v, .. } => {
                v.capacity() * size_of::<Option<i64>>()
            }
            Self::SumU64(v) | Self::MinMaxU64 { vals: v, .. } => {
                v.capacity() * size_of::<Option<u64>>()
            }
            Self::SumF64(v) | Self::AvgF64(v) | Self::MinMaxF64 { vals: v, .. } => {
                v.capacity() * size_of::<Option<f64>>()
            }
            Self::MinMaxBytes { vals: v, .. } => v.capacity() * size_of::<GermanStr>(),
        }
    }

    /// Creates an empty reusable [`PreResolvedDictAgg`] matching `kind` so its
    /// backing `Vec` allocation can be reused across segments via [`Self::refill_for_codes`].
    #[must_use]
    pub(crate) fn new_for_kind(kind: &AggKind) -> Self {
        match kind {
            AggKind::CountStar => Self::CountStar,
            AggKind::Count { .. } => Self::CountValid(Vec::new()),
            AggKind::Sum { output_type, .. } => match output_type {
                DataType::Float32 | DataType::Float64 => Self::SumF64(Vec::new()),
                DataType::UInt64 => Self::SumU64(Vec::new()),
                _ => Self::SumI64(Vec::new()),
            },
            AggKind::Avg { .. } => Self::AvgF64(Vec::new()),
            AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                match data_type {
                    DataType::Float32 | DataType::Float64 => Self::MinMaxF64 {
                        is_min,
                        vals: Vec::new(),
                    },
                    DataType::UInt64 => Self::MinMaxU64 {
                        is_min,
                        vals: Vec::new(),
                    },
                    _ => Self::MinMaxI64 {
                        is_min,
                        vals: Vec::new(),
                    },
                }
            }
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => Self::MinMaxBytes {
                is_min: matches!(kind, AggKind::MinBytes { .. }),
                vals: Vec::new(),
            },
        }
    }

    /// Fills `valid` (`0`/`1` per active code) from a dictionary values array.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    fn refill_count_valid(
        valid: &mut Vec<u8>,
        values: &vortex::array::ArrayRef,
        active_codes: &[u32],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        valid.reserve(active_codes.len());
        if matches!(
            values.dtype(),
            vortex::dtype::DType::Utf8(_) | vortex::dtype::DType::Binary(_)
        ) {
            let (_, _, validity) = scratch.resolve_str_dict_direct(values)?;
            if validity.all_true() {
                valid.resize(active_codes.len(), 1);
            } else {
                for &c in active_codes {
                    valid.push(u8::from(validity.value(c as usize)));
                }
            }
        } else {
            let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
            for &c in active_codes {
                valid.push(u8::from(cached.is_valid(c as usize)));
            }
        }
        Ok(())
    }

    /// Fills `vals` with dictionary-backed [`GermanStr`] handles for `active_codes`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary resolution fails.
    fn refill_bytes_values(
        vals: &mut Vec<GermanStr>,
        values: &vortex::array::ArrayRef,
        active_codes: &[u32],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let (dict_slot, dict, validity) = scratch.resolve_str_dict_direct(values)?;
        vals.reserve(active_codes.len());
        let all_valid = validity.all_true();
        match &dict {
            super::german_str::BorrowedDict::Decoded(vbv) => {
                for &c in active_codes {
                    let idx = c as usize;
                    if all_valid || validity.value(idx) {
                        let bytes = vbv.bytes_at(idx);
                        vals.push(GermanStr::from_dict_entry(bytes, dict_slot, c));
                    } else {
                        vals.push(GermanStr::NULL);
                    }
                }
            }
            super::german_str::BorrowedDict::Compressed(comp) => {
                for &c in active_codes {
                    let idx = c as usize;
                    if all_valid || validity.value(idx) {
                        let tok = comp.token_bytes_at(idx);
                        vals.push(GermanStr::from_compressed_dict_entry(tok, dict_slot, c));
                    } else {
                        vals.push(GermanStr::NULL);
                    }
                }
            }
            super::german_str::BorrowedDict::FrontCodedFingerprints(_) => {
                unreachable!(
                    "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                )
            }
        }
        Ok(())
    }

    /// Resolves `kind`'s dictionary values array once for all `active_codes`,
    /// refilling `self` in place to reuse existing `Vec` allocations across
    /// dictionary flushes (zero per-segment heap alloc/free).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn refill_for_values(
        &mut self,
        kind: &AggKind,
        values_opt: Option<&vortex::array::ArrayRef>,
        active_codes: &[u32],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let k = active_codes.len();
        match (self, kind) {
            (Self::CountStar, AggKind::CountStar) => Ok(()),
            (Self::CountValid(valid), AggKind::Count { .. }) => {
                valid.clear();
                let Some(values) = values_opt else {
                    return Ok(());
                };
                Self::refill_count_valid(valid, values, active_codes, scratch)
            }
            (Self::SumF64(vals), AggKind::Sum { .. })
            | (Self::AvgF64(vals), AggKind::Avg { .. })
            | (Self::MinMaxF64 { vals, .. }, AggKind::Min { .. } | AggKind::Max { .. }) => {
                vals.clear();
                let Some(values) = values_opt else {
                    return Ok(());
                };
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                vals.reserve(k);
                for &c in active_codes {
                    vals.push(cached.get_f64(c as usize));
                }
                Ok(())
            }
            (Self::SumU64(vals), AggKind::Sum { .. })
            | (Self::MinMaxU64 { vals, .. }, AggKind::Min { .. } | AggKind::Max { .. }) => {
                vals.clear();
                let Some(values) = values_opt else {
                    return Ok(());
                };
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                vals.reserve(k);
                for &c in active_codes {
                    vals.push(cached.get_u64(c as usize));
                }
                Ok(())
            }
            (Self::SumI64(vals), AggKind::Sum { .. })
            | (Self::MinMaxI64 { vals, .. }, AggKind::Min { .. } | AggKind::Max { .. }) => {
                vals.clear();
                let Some(values) = values_opt else {
                    return Ok(());
                };
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                vals.reserve(k);
                for &c in active_codes {
                    vals.push(cached.get_i64(c as usize));
                }
                Ok(())
            }
            (
                Self::MinMaxBytes { vals, .. },
                AggKind::MinBytes { .. } | AggKind::MaxBytes { .. },
            ) => {
                vals.clear();
                let Some(values) = values_opt else {
                    return Ok(());
                };
                Self::refill_bytes_values(vals, values, active_codes, scratch)
            }
            _ => unreachable!("PreResolvedDictAgg variant always matches AggKind"),
        }
    }
}

/// Fixed 16-byte accumulator slot shared by Phase 1 L2 tables, Phase 2 tables,
/// and `FlushedPart` chunks.
///
/// - `CountStar` / `Count` / `CountDistinct`: `lo = count as u64`, `hi = 0`.
/// - `Sum` (signed/unsigned int): `lo = sum bits`, `hi = has_val as u64`.
/// - `Sum` (float): `lo = sum.to_bits()`, `hi = has_val as u64`.
/// - `Avg`: `lo = sum.to_bits()`, `hi = count as u64`.
/// - `Min` / `Max` (signed/unsigned int): `lo = val bits`, `hi = has_val as u64`.
/// - `Min` / `Max` (float): `lo = val.to_bits()`, `hi = has_val as u64`.
/// - `MinBytes` / `MaxBytes`: `(lo, hi) = GermanStr::to_u64_pair()` (`GermanStr::NULL` when empty).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccSlot {
    /// First 64-bit state word.
    pub lo: u64,
    /// Second 64-bit state word.
    pub hi: u64,
}

impl AccSlot {
    /// Returns the initial identity accumulator state for `kind`.
    #[inline]
    pub(crate) const fn init(kind: &AggKind) -> Self {
        match kind {
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                let (lo, hi) = GermanStr::NULL.to_u64_pair();
                Self { lo, hi }
            }
            _ => Self { lo: 0, hi: 0 },
        }
    }

    /// Updates a `CountStar` slot by `delta`.
    #[inline]
    pub fn add_count(&mut self, delta: u64) {
        self.lo = self.lo.wrapping_add(delta);
    }

    /// Updates a `SUM` slot across all non-null rows of `col`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding fails.
    fn update_sum_from_segment_batch(
        &mut self,
        col: &super::vector::VortexColumn,
        len: usize,
        output_type: &DataType,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut super::ingest::SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let valid_buf = &mut bufs.work.valid_buf;
        match output_type {
            DataType::Float32 | DataType::Float64 => {
                let f64_buf = &mut bufs.work.f64_buf;
                let has_nulls = resolve_f64_segment(
                    col,
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    f64_buf,
                    valid_buf,
                )?;
                for_each_valid(f64_buf, valid_buf, has_nulls, |v| self.update_sum_f64(v));
            }
            DataType::UInt64 => {
                let u64_buf = &mut bufs.work.u64_buf;
                let has_nulls = resolve_u64_segment(
                    col,
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    u64_buf,
                    valid_buf,
                )?;
                for_each_valid(u64_buf, valid_buf, has_nulls, |v| self.update_sum_u64(v));
            }
            _ => {
                let i64_buf = &mut bufs.work.i64_buf;
                let has_nulls = resolve_i64_segment(
                    col,
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    i64_buf,
                    valid_buf,
                )?;
                for_each_valid(i64_buf, valid_buf, has_nulls, |v| self.update_sum_i64(v));
            }
        }
        Ok(())
    }

    /// Updates a numeric `MIN`/`MAX` slot across all non-null rows of `col`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding fails.
    fn update_minmax_from_segment_batch(
        &mut self,
        col: &super::vector::VortexColumn,
        len: usize,
        data_type: &DataType,
        is_min: bool,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut super::ingest::SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let valid_buf = &mut bufs.work.valid_buf;
        match data_type {
            DataType::Float32 | DataType::Float64 => {
                let f64_buf = &mut bufs.work.f64_buf;
                let has_nulls = resolve_f64_segment(
                    col,
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    f64_buf,
                    valid_buf,
                )?;
                for_each_valid(f64_buf, valid_buf, has_nulls, |v| {
                    self.update_minmax_f64(v, is_min);
                });
            }
            DataType::UInt64 => {
                let u64_buf = &mut bufs.work.u64_buf;
                let has_nulls = resolve_u64_segment(
                    col,
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    u64_buf,
                    valid_buf,
                )?;
                for_each_valid(u64_buf, valid_buf, has_nulls, |v| {
                    self.update_minmax_u64(v, is_min);
                });
            }
            _ => {
                let i64_buf = &mut bufs.work.i64_buf;
                let has_nulls = resolve_i64_segment(
                    col,
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    i64_buf,
                    valid_buf,
                )?;
                for_each_valid(i64_buf, valid_buf, has_nulls, |v| {
                    self.update_minmax_i64(v, is_min);
                });
            }
        }
        Ok(())
    }

    /// Updates this slot across an entire [`DecodedSegment`] (used by global
    /// `Empty`-key aggregation), hoisting `VortexColumn` dispatch and
    /// `DictValuesCache::get_or_decode_prim` outside the row loop.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn update_from_segment_batch(
        &mut self,
        kind: &AggKind,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        bufs: &mut super::ingest::SegmentScratchBufs,
    ) -> DataFusionResult<()> {
        let len = seg.len;
        match kind {
            AggKind::CountStar => {
                self.lo = self.lo.wrapping_add(len as u64);
            }
            AggKind::Count { proj_col, .. } => {
                let valid_buf = &mut bufs.work.valid_buf;
                resolve_valid_segment(&seg.columns[*proj_col], len, scratch, valid_buf)?;
                let non_nulls: u64 = valid_buf.iter().map(|&b| u64::from(b)).sum();
                self.lo = self.lo.wrapping_add(non_nulls);
            }
            AggKind::Sum {
                proj_col,
                output_type,
                ..
            } => {
                self.update_sum_from_segment_batch(
                    &seg.columns[*proj_col],
                    len,
                    output_type,
                    scratch,
                    bufs,
                )?;
            }
            AggKind::Avg { proj_col, .. } => {
                let f64_buf = &mut bufs.work.f64_buf;
                let valid_buf = &mut bufs.work.valid_buf;
                let has_nulls = resolve_f64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    f64_buf,
                    valid_buf,
                )?;
                for_each_valid(f64_buf, valid_buf, has_nulls, |v| self.update_avg_f64(v));
            }
            AggKind::Min {
                proj_col,
                data_type,
                ..
            }
            | AggKind::Max {
                proj_col,
                data_type,
                ..
            } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                self.update_minmax_from_segment_batch(
                    &seg.columns[*proj_col],
                    len,
                    data_type,
                    is_min,
                    scratch,
                    bufs,
                )?;
            }
            AggKind::MinBytes { proj_col, .. } | AggKind::MaxBytes { proj_col, .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                let str_buf = &mut bufs.work.aux_str_buf;
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for &(gs, _) in str_buf.iter() {
                    if !gs.is_null() {
                        self.update_minmax_bytes(gs, &store, is_min);
                    }
                }
            }
        }
        Ok(())
    }

    /// Updates this slot from a pre-resolved [`PreResolvedDictAgg`] entry at
    /// `active_idx` with multiplicity `run_len` (zero per-code dictionary lookups
    /// or hashing).
    #[inline]
    pub(crate) fn update_from_pre_resolved_dict(
        &mut self,
        pre: &PreResolvedDictAgg,
        active_idx: usize,
        run_len: u64,
        store: &StrStore<'_>,
    ) {
        match pre {
            PreResolvedDictAgg::CountStar => {
                self.lo = self.lo.wrapping_add(run_len);
            }
            PreResolvedDictAgg::CountValid(valid) => {
                if valid[active_idx] != 0 {
                    self.lo = self.lo.wrapping_add(run_len);
                }
            }
            PreResolvedDictAgg::SumI64(vals) => {
                if let Some(v) = vals[active_idx] {
                    self.update_sum_i64(v.wrapping_mul(run_len.cast_signed()));
                }
            }
            PreResolvedDictAgg::SumU64(vals) => {
                if let Some(v) = vals[active_idx] {
                    self.update_sum_u64(v.wrapping_mul(run_len));
                }
            }
            PreResolvedDictAgg::SumF64(vals) => {
                if let Some(v) = vals[active_idx] {
                    self.update_sum_f64(v * (run_len as f64));
                }
            }
            PreResolvedDictAgg::AvgF64(vals) => {
                if let Some(v) = vals[active_idx] {
                    let prev = if self.hi == 0 {
                        0.0
                    } else {
                        f64::from_bits(self.lo)
                    };
                    self.lo = (prev + v * (run_len as f64)).to_bits();
                    self.hi = self.hi.wrapping_add(run_len);
                }
            }
            PreResolvedDictAgg::MinMaxI64 { is_min, vals } => {
                if let Some(v) = vals[active_idx] {
                    self.update_minmax_i64(v, *is_min);
                }
            }
            PreResolvedDictAgg::MinMaxU64 { is_min, vals } => {
                if let Some(v) = vals[active_idx] {
                    self.update_minmax_u64(v, *is_min);
                }
            }
            PreResolvedDictAgg::MinMaxF64 { is_min, vals } => {
                if let Some(v) = vals[active_idx] {
                    self.update_minmax_f64(v, *is_min);
                }
            }
            PreResolvedDictAgg::MinMaxBytes { is_min, vals } => {
                let gs = vals[active_idx];
                if !gs.is_null() {
                    self.update_minmax_bytes(gs, store, *is_min);
                }
            }
        }
    }

    /// Updates a numeric `MIN`/`MAX` slot from one `row` of `col`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding fails.
    #[inline]
    fn update_minmax_from_segment_row(
        &mut self,
        col: &super::vector::VortexColumn,
        row: usize,
        data_type: &DataType,
        is_min: bool,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        match data_type {
            DataType::Float32 | DataType::Float64 => {
                if let Some(v) = read_f64_col_row(col, row, scratch.dict_cache, scratch.ctx)? {
                    self.update_minmax_f64(v, is_min);
                }
            }
            DataType::UInt64 => {
                if let Some(v) = read_u64_col_row(col, row, scratch.dict_cache, scratch.ctx)? {
                    self.update_minmax_u64(v, is_min);
                }
            }
            _ => {
                if let Some(v) = read_i64_col_row(col, row, scratch.dict_cache, scratch.ctx)? {
                    self.update_minmax_i64(v, is_min);
                }
            }
        }
        Ok(())
    }

    /// Updates this slot from one row of a [`DecodedSegment`].
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or memory reservation fails.
    #[inline]
    pub(crate) fn update_from_segment(
        &mut self,
        kind: &AggKind,
        seg: &DecodedSegment,
        row: usize,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        match kind {
            AggKind::CountStar => {
                self.lo = self.lo.wrapping_add(1);
            }
            AggKind::Count { proj_col, .. } => {
                if col_is_valid_row(&seg.columns[*proj_col], row, scratch)? {
                    self.lo = self.lo.wrapping_add(1);
                }
            }
            AggKind::Sum {
                proj_col,
                output_type,
                ..
            } => match output_type {
                DataType::Float32 | DataType::Float64 => {
                    if let Some(v) = read_f64_col_row(
                        &seg.columns[*proj_col],
                        row,
                        scratch.dict_cache,
                        scratch.ctx,
                    )? {
                        self.update_sum_f64(v);
                    }
                }
                DataType::UInt64 => {
                    if let Some(v) = read_u64_col_row(
                        &seg.columns[*proj_col],
                        row,
                        scratch.dict_cache,
                        scratch.ctx,
                    )? {
                        self.update_sum_u64(v);
                    }
                }
                _ => {
                    if let Some(v) = read_i64_col_row(
                        &seg.columns[*proj_col],
                        row,
                        scratch.dict_cache,
                        scratch.ctx,
                    )? {
                        self.update_sum_i64(v);
                    }
                }
            },
            AggKind::Avg { proj_col, .. } => {
                if let Some(v) = read_f64_col_row(
                    &seg.columns[*proj_col],
                    row,
                    scratch.dict_cache,
                    scratch.ctx,
                )? {
                    self.update_avg_f64(v);
                }
            }
            AggKind::Min {
                proj_col,
                data_type,
                ..
            }
            | AggKind::Max {
                proj_col,
                data_type,
                ..
            } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                self.update_minmax_from_segment_row(
                    &seg.columns[*proj_col],
                    row,
                    data_type,
                    is_min,
                    scratch,
                )?;
            }
            AggKind::MinBytes { proj_col, .. } | AggKind::MaxBytes { proj_col, .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                let (gs, _) = read_str_col_row(&seg.columns[*proj_col], row, scratch)?;
                if !gs.is_null() {
                    let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    self.update_minmax_bytes(gs, &store, is_min);
                }
            }
        }
        Ok(())
    }

    /// Updates this slot from a scattered SoA value at `row`.
    #[inline]
    pub(crate) fn update_from_scatter(
        &mut self,
        kind: &AggKind,
        scatter_col: Option<&TypedScatterCol>,
        row: usize,
        run_len: u64,
        store: &StrStore<'_>,
    ) {
        match kind {
            AggKind::CountStar => {
                self.lo = self.lo.wrapping_add(run_len);
            }
            AggKind::Count { .. } => {
                if let Some(col) = scatter_col
                    && col.is_valid(row)
                {
                    self.lo = self.lo.wrapping_add(run_len);
                }
            }
            AggKind::Sum { output_type, .. } => {
                if let Some(col) = scatter_col {
                    match output_type {
                        DataType::Float32 | DataType::Float64 => {
                            if let Some(v) = col.get_f64(row) {
                                self.update_sum_f64(v * (run_len as f64));
                            }
                        }
                        DataType::UInt64 => {
                            if let Some(v) = col.get_u64(row) {
                                self.update_sum_u64(v.wrapping_mul(run_len));
                            }
                        }
                        _ => {
                            if let Some(v) = col.get_i64(row) {
                                self.update_sum_i64(v.wrapping_mul(run_len.cast_signed()));
                            }
                        }
                    }
                }
            }
            AggKind::Avg { .. } => {
                if let Some(col) = scatter_col
                    && let Some(v) = col.get_f64(row)
                {
                    let prev_sum = if self.hi == 0 {
                        0.0
                    } else {
                        f64::from_bits(self.lo)
                    };
                    self.lo = (prev_sum + v * (run_len as f64)).to_bits();
                    self.hi = self.hi.wrapping_add(run_len);
                }
            }
            AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                if let Some(col) = scatter_col {
                    match data_type {
                        DataType::Float32 | DataType::Float64 => {
                            if let Some(v) = col.get_f64(row) {
                                self.update_minmax_f64(v, is_min);
                            }
                        }
                        DataType::UInt64 => {
                            if let Some(v) = col.get_u64(row) {
                                self.update_minmax_u64(v, is_min);
                            }
                        }
                        _ => {
                            if let Some(v) = col.get_i64(row) {
                                self.update_minmax_i64(v, is_min);
                            }
                        }
                    }
                }
            }
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                if let Some(col) = scatter_col
                    && let Some(gs) = col.get_str(row)
                {
                    self.update_minmax_bytes(gs, store, is_min);
                }
            }
        }
    }

    /// Updates this slot from a segment-resolved [`ResolvedScatterCol`] at `row`
    /// (zero per-row `VortexColumn`, `PType`, or `DictValuesCache` dispatch).
    #[inline]
    pub(crate) fn update_from_resolved(
        &mut self,
        kind: &AggKind,
        resolved_col: Option<&ResolvedScatterCol>,
        row: usize,
        store: &StrStore<'_>,
    ) {
        match kind {
            AggKind::CountStar => {
                self.lo = self.lo.wrapping_add(1);
            }
            AggKind::Count { .. } => {
                if let Some(col) = resolved_col
                    && col.is_valid(row)
                {
                    self.lo = self.lo.wrapping_add(1);
                }
            }
            AggKind::Sum { output_type, .. } => {
                if let Some(col) = resolved_col {
                    match output_type {
                        DataType::Float32 | DataType::Float64 => {
                            if let Some(v) = col.get_f64(row) {
                                self.update_sum_f64(v);
                            }
                        }
                        DataType::UInt64 => {
                            if let Some(v) = col.get_u64(row) {
                                self.update_sum_u64(v);
                            }
                        }
                        _ => {
                            if let Some(v) = col.get_i64(row) {
                                self.update_sum_i64(v);
                            }
                        }
                    }
                }
            }
            AggKind::Avg { .. } => {
                if let Some(col) = resolved_col
                    && let Some(v) = col.get_f64(row)
                {
                    self.update_avg_f64(v);
                }
            }
            AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                if let Some(col) = resolved_col {
                    match data_type {
                        DataType::Float32 | DataType::Float64 => {
                            if let Some(v) = col.get_f64(row) {
                                self.update_minmax_f64(v, is_min);
                            }
                        }
                        DataType::UInt64 => {
                            if let Some(v) = col.get_u64(row) {
                                self.update_minmax_u64(v, is_min);
                            }
                        }
                        _ => {
                            if let Some(v) = col.get_i64(row) {
                                self.update_minmax_i64(v, is_min);
                            }
                        }
                    }
                }
            }
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                if let Some(col) = resolved_col
                    && let Some(gs) = col.get_str(row)
                {
                    self.update_minmax_bytes(gs, store, is_min);
                }
            }
        }
    }

    /// Merges another partial [`AccSlot`] of the same `kind` into `self`.
    #[inline]
    pub(crate) fn merge(&mut self, kind: &AggKind, other: Self, store: &StrStore<'_>) {
        match kind {
            AggKind::CountStar | AggKind::Count { .. } => {
                self.lo = self.lo.wrapping_add(other.lo);
            }
            AggKind::Sum { output_type, .. } => {
                if other.hi == 0 {
                    return;
                }
                match output_type {
                    DataType::Float32 | DataType::Float64 => {
                        self.update_sum_f64(f64::from_bits(other.lo));
                    }
                    DataType::UInt64 => self.update_sum_u64(other.lo),
                    _ => self.update_sum_i64(other.lo.cast_signed()),
                }
            }
            AggKind::Avg { .. } => {
                if other.hi == 0 {
                    return;
                }
                let prev = if self.hi == 0 {
                    0.0
                } else {
                    f64::from_bits(self.lo)
                };
                self.lo = (prev + f64::from_bits(other.lo)).to_bits();
                self.hi = self.hi.wrapping_add(other.hi);
            }
            AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
                if other.hi == 0 {
                    return;
                }
                let is_min = matches!(kind, AggKind::Min { .. });
                match data_type {
                    DataType::Float32 | DataType::Float64 => {
                        self.update_minmax_f64(f64::from_bits(other.lo), is_min);
                    }
                    DataType::UInt64 => self.update_minmax_u64(other.lo, is_min),
                    _ => self.update_minmax_i64(other.lo.cast_signed(), is_min),
                }
            }
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                let gs = GermanStr::from_u64_pair(other.lo, other.hi);
                if !gs.is_null() {
                    self.update_minmax_bytes(gs, store, matches!(kind, AggKind::MinBytes { .. }));
                }
            }
        }
    }

    /// Vectorized agg-outer, row-inner L2 accumulator update over all non-distinct
    /// aggregates in `aggs`, hoisting [`AggKind`], [`ResolvedScatterCol`] variant,
    /// and `has_nulls` dispatch **once per segment** instead of per row.
    ///
    /// # Invariants
    ///
    /// - `l2_accs` is laid out row-major with stride `aggs.len()`: group `slot`
    ///   owns `l2_accs[slot * aggs.len()..(slot + 1) * aggs.len()]`.
    /// - Every `s` in `slot_indices` satisfies `(s as usize + 1) * aggs.len() <= l2_accs.len()`.
    /// - When `row_indices` is `None`, `slot_indices[r]` maps to segment row `r`;
    ///   when `Some(rows)`, `rows.len() == slot_indices.len()` and `slot_indices[i]`
    ///   maps to segment row `rows[i] as usize`.
    /// - `resolved` was populated from the same segment and [`ScatterSpec`] as `aggs`,
    ///   so each `resolved.col_for_agg(ai)` matches `aggs[ai]`'s physical type.
    pub(crate) fn update_l2_from_resolved(
        l2_accs: &mut [Self],
        aggs: &[AggKind],
        resolved: ResolvedSegment<'_>,
        slot_indices: &[u32],
        row_indices: Option<&[u32]>,
        store: &StrStore<'_>,
    ) {
        let num_aggs = aggs.len();
        for (agg_idx, kind) in aggs.iter().enumerate() {
            let resolved_col = resolved.col_for_agg(agg_idx);
            Self::update_l2_single_agg_from_resolved(
                l2_accs,
                (num_aggs, agg_idx, kind),
                resolved_col,
                slot_indices,
                row_indices,
                store,
            );
        }
    }

    /// Updates one `COUNT(col)` aggregate column across `slot_indices`.
    fn update_l2_count_from_resolved(
        l2_accs: &mut [Self],
        agg_pos: (usize, usize),
        col: &ResolvedScatterCol,
        slot_indices: &[u32],
        row_indices: Option<&[u32]>,
    ) {
        let (num_aggs, agg_idx) = agg_pos;
        match col {
            ResolvedScatterCol::Bool(valid) => {
                visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if valid[r] != 0 {
                        slot.lo = slot.lo.wrapping_add(1);
                    }
                });
            }
            ResolvedScatterCol::I64 {
                valid, has_nulls, ..
            }
            | ResolvedScatterCol::U64 {
                valid, has_nulls, ..
            }
            | ResolvedScatterCol::F64 {
                valid, has_nulls, ..
            } => {
                if *has_nulls {
                    visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                        if valid[r] != 0 {
                            slot.lo = slot.lo.wrapping_add(1);
                        }
                    });
                } else {
                    for &s in slot_indices {
                        let idx = (s as usize) * num_aggs + agg_idx;
                        l2_accs[idx].lo = l2_accs[idx].lo.wrapping_add(1);
                    }
                }
            }
            ResolvedScatterCol::Str(vals) => {
                visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if !vals[r].0.is_null() {
                        slot.lo = slot.lo.wrapping_add(1);
                    }
                });
            }
        }
    }

    /// Updates one `SUM(col)` aggregate column across `slot_indices`.
    fn update_l2_sum_from_resolved(
        l2_accs: &mut [Self],
        agg_pos: (usize, usize),
        output_type: &DataType,
        col: &ResolvedScatterCol,
        slot_indices: &[u32],
        row_indices: Option<&[u32]>,
    ) {
        match output_type {
            DataType::Float32 | DataType::Float64 => match col {
                ResolvedScatterCol::F64 {
                    vals,
                    valid,
                    has_nulls,
                } => visit_l2_typed_rows(
                    l2_accs,
                    agg_pos,
                    slot_indices,
                    row_indices,
                    (vals, valid, *has_nulls),
                    Self::update_sum_f64,
                ),
                _ => visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if let Some(v) = col.get_f64(r) {
                        slot.update_sum_f64(v);
                    }
                }),
            },
            DataType::UInt64 => match col {
                ResolvedScatterCol::U64 {
                    vals,
                    valid,
                    has_nulls,
                } => visit_l2_typed_rows(
                    l2_accs,
                    agg_pos,
                    slot_indices,
                    row_indices,
                    (vals, valid, *has_nulls),
                    Self::update_sum_u64,
                ),
                _ => visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if let Some(v) = col.get_u64(r) {
                        slot.update_sum_u64(v);
                    }
                }),
            },
            _ => match col {
                ResolvedScatterCol::I64 {
                    vals,
                    valid,
                    has_nulls,
                } => visit_l2_typed_rows(
                    l2_accs,
                    agg_pos,
                    slot_indices,
                    row_indices,
                    (vals, valid, *has_nulls),
                    Self::update_sum_i64,
                ),
                _ => visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if let Some(v) = col.get_i64(r) {
                        slot.update_sum_i64(v);
                    }
                }),
            },
        }
    }

    /// Updates one `AVG(col)` aggregate column across `slot_indices`.
    fn update_l2_avg_from_resolved(
        l2_accs: &mut [Self],
        agg_pos: (usize, usize),
        col: &ResolvedScatterCol,
        slot_indices: &[u32],
        row_indices: Option<&[u32]>,
    ) {
        match col {
            ResolvedScatterCol::F64 {
                vals,
                valid,
                has_nulls,
            } => visit_l2_typed_rows(
                l2_accs,
                agg_pos,
                slot_indices,
                row_indices,
                (vals, valid, *has_nulls),
                Self::update_avg_f64,
            ),
            ResolvedScatterCol::I64 {
                vals,
                valid,
                has_nulls,
            } => visit_l2_typed_rows(
                l2_accs,
                agg_pos,
                slot_indices,
                row_indices,
                (vals, valid, *has_nulls),
                |slot, v| slot.update_avg_f64(v as f64),
            ),
            _ => visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                if let Some(v) = col.get_f64(r) {
                    slot.update_avg_f64(v);
                }
            }),
        }
    }

    /// Updates one numeric `MIN`/`MAX` aggregate column across `slot_indices`.
    fn update_l2_minmax_from_resolved(
        l2_accs: &mut [Self],
        agg_pos: (usize, usize),
        data_type: &DataType,
        is_min: bool,
        col: &ResolvedScatterCol,
        slot_indices: &[u32],
        row_indices: Option<&[u32]>,
    ) {
        match data_type {
            DataType::Float32 | DataType::Float64 => {
                visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if let Some(v) = col.get_f64(r) {
                        slot.update_minmax_f64(v, is_min);
                    }
                });
            }
            DataType::UInt64 => {
                visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if let Some(v) = col.get_u64(r) {
                        slot.update_minmax_u64(v, is_min);
                    }
                });
            }
            _ => match col {
                ResolvedScatterCol::I64 {
                    vals,
                    valid,
                    has_nulls,
                } => visit_l2_typed_rows(
                    l2_accs,
                    agg_pos,
                    slot_indices,
                    row_indices,
                    (vals, valid, *has_nulls),
                    |slot, v| slot.update_minmax_i64(v, is_min),
                ),
                _ => visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                    if let Some(v) = col.get_i64(r) {
                        slot.update_minmax_i64(v, is_min);
                    }
                }),
            },
        }
    }

    /// Updates one aggregate column `(num_aggs, agg_idx, kind)` across all
    /// rows in `slot_indices` from `resolved_col`.
    pub(crate) fn update_l2_single_agg_from_resolved(
        l2_accs: &mut [Self],
        agg_layout: (usize, usize, &AggKind),
        resolved_col: Option<&ResolvedScatterCol>,
        slot_indices: &[u32],
        row_indices: Option<&[u32]>,
        store: &StrStore<'_>,
    ) {
        let (num_aggs, agg_idx, kind) = agg_layout;
        let agg_pos = (num_aggs, agg_idx);
        match kind {
            AggKind::CountStar => {
                for &s in slot_indices {
                    let idx = (s as usize) * num_aggs + agg_idx;
                    l2_accs[idx].lo = l2_accs[idx].lo.wrapping_add(1);
                }
            }
            AggKind::Count { .. } => {
                if let Some(col) = resolved_col {
                    Self::update_l2_count_from_resolved(
                        l2_accs,
                        agg_pos,
                        col,
                        slot_indices,
                        row_indices,
                    );
                }
            }
            AggKind::Sum { output_type, .. } => {
                if let Some(col) = resolved_col {
                    Self::update_l2_sum_from_resolved(
                        l2_accs,
                        agg_pos,
                        output_type,
                        col,
                        slot_indices,
                        row_indices,
                    );
                }
            }
            AggKind::Avg { .. } => {
                if let Some(col) = resolved_col {
                    Self::update_l2_avg_from_resolved(
                        l2_accs,
                        agg_pos,
                        col,
                        slot_indices,
                        row_indices,
                    );
                }
            }
            AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                if let Some(col) = resolved_col {
                    Self::update_l2_minmax_from_resolved(
                        l2_accs,
                        agg_pos,
                        data_type,
                        is_min,
                        col,
                        slot_indices,
                        row_indices,
                    );
                }
            }
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                if let Some(ResolvedScatterCol::Str(vals)) = resolved_col {
                    visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
                        let gs = vals[r].0;
                        if !gs.is_null() {
                            slot.update_minmax_bytes(gs, store, is_min);
                        }
                    });
                }
            }
        }
    }

    /// Tags any arena-backed [`GermanStr`] inside `MinBytes`/`MaxBytes` slots
    /// with `worker_idx` before handing off to Phase 2.
    #[inline]
    pub(crate) fn tag_arena_id(&mut self, kind: &AggKind, worker_idx: u16) {
        if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }) {
            let gs = GermanStr::from_u64_pair(self.lo, self.hi).with_arena_id(worker_idx);
            let (lo, hi) = gs.to_u64_pair();
            self.lo = lo;
            self.hi = hi;
        }
    }

    /// Adds signed integer `v` into a `SUM` slot.
    #[inline]
    pub fn update_sum_i64(&mut self, v: i64) {
        if self.hi == 0 {
            self.lo = v.cast_unsigned();
            self.hi = 1;
        } else {
            self.lo = self.lo.cast_signed().wrapping_add(v).cast_unsigned();
        }
    }

    /// Adds unsigned integer `v` into a `SUM` slot.
    #[inline]
    pub(crate) fn update_sum_u64(&mut self, v: u64) {
        if self.hi == 0 {
            self.lo = v;
            self.hi = 1;
        } else {
            self.lo = self.lo.wrapping_add(v);
        }
    }

    /// Adds floating-point `v` into a `SUM` slot.
    #[inline]
    pub(crate) fn update_sum_f64(&mut self, v: f64) {
        if self.hi == 0 {
            self.lo = v.to_bits();
            self.hi = 1;
        } else {
            self.lo = (f64::from_bits(self.lo) + v).to_bits();
        }
    }

    /// Accumulates one floating-point sample `v` into an `AVG` `(sum, count)` slot.
    #[inline]
    pub(crate) fn update_avg_f64(&mut self, v: f64) {
        let prev = if self.hi == 0 {
            0.0
        } else {
            f64::from_bits(self.lo)
        };
        self.lo = (prev + v).to_bits();
        self.hi = self.hi.wrapping_add(1);
    }

    /// Updates a signed integer `MIN`/`MAX` slot with `v`.
    #[inline]
    pub(crate) fn update_minmax_i64(&mut self, v: i64, is_min: bool) {
        let replace = if self.hi == 0 {
            true
        } else if is_min {
            v < self.lo.cast_signed()
        } else {
            v > self.lo.cast_signed()
        };
        if replace {
            self.lo = v.cast_unsigned();
            self.hi = 1;
        }
    }

    /// Updates an unsigned integer `MIN`/`MAX` slot with `v`.
    #[inline]
    pub(crate) fn update_minmax_u64(&mut self, v: u64, is_min: bool) {
        let replace = if self.hi == 0 {
            true
        } else if is_min {
            v < self.lo
        } else {
            v > self.lo
        };
        if replace {
            self.lo = v;
            self.hi = 1;
        }
    }

    /// Updates a floating-point `MIN`/`MAX` slot with `v` using `f64::total_cmp`.
    #[inline]
    pub(crate) fn update_minmax_f64(&mut self, v: f64, is_min: bool) {
        let target = if is_min {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        if self.hi == 0 || v.total_cmp(&f64::from_bits(self.lo)) == target {
            self.lo = v.to_bits();
            self.hi = 1;
        }
    }

    /// Updates a string/binary `MIN`/`MAX` slot with `gs`.
    #[inline]
    fn update_minmax_bytes(&mut self, gs: GermanStr, store: &StrStore<'_>, is_min: bool) {
        let cur = GermanStr::from_u64_pair(self.lo, self.hi);
        let target = if is_min {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        if cur.is_null() || store.cmp_non_null(gs, cur) == target {
            let (lo, hi) = gs.to_u64_pair();
            self.lo = lo;
            self.hi = hi;
        }
    }

    /// Evaluates this slot to a signed `Option<i64>` for Top-K comparison.
    #[inline]
    pub(crate) fn final_i64_opt(self, kind: &AggKind) -> Option<i64> {
        match kind {
            AggKind::CountStar | AggKind::Count { .. } => Some(self.lo.cast_signed()),
            AggKind::Sum { .. } | AggKind::Min { .. } | AggKind::Max { .. } => {
                (self.hi != 0).then_some(self.lo.cast_signed())
            }
            _ => None,
        }
    }

    /// Evaluates this slot to an unsigned `Option<u64>` for Top-K comparison.
    #[inline]
    pub(crate) fn final_u64_opt(self, kind: &AggKind) -> Option<u64> {
        match kind {
            AggKind::Sum { .. } | AggKind::Min { .. } | AggKind::Max { .. } => {
                (self.hi != 0).then_some(self.lo)
            }
            _ => None,
        }
    }

    /// Evaluates this slot to a final `Option<f64>` for float Top-K comparison.
    #[inline]
    pub(crate) fn final_f64_opt(self, kind: &AggKind) -> Option<f64> {
        match kind {
            AggKind::Sum { .. } | AggKind::Min { .. } | AggKind::Max { .. } => {
                (self.hi != 0).then_some(f64::from_bits(self.lo))
            }
            AggKind::Avg { .. } => {
                (self.hi != 0).then(|| f64::from_bits(self.lo) / (self.hi as f64))
            }
            _ => None,
        }
    }
}

/// Polls an optional [`CancellationToken`] via [`check_cancel`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
#[inline]
fn check_cancel_opt(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    match cancel {
        Some(token) => check_cancel(token),
        None => Ok(()),
    }
}

/// Builds a primitive Arrow array with entry and `<= 1,024`-row cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
fn emit_prim_array_checked<T: ArrowPrimitiveType>(
    len: usize,
    cancel: Option<&CancellationToken>,
    value_at: impl Fn(usize) -> Option<T::Native>,
) -> DataFusionResult<ArrayRef> {
    check_cancel_opt(cancel)?;
    let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
    for i in 0..len {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel_opt(cancel)?;
        }
        builder.append_option(value_at(i));
    }
    Ok(Arc::new(builder.finish()))
}

/// Builds a timestamp Arrow array with optional timezone and bounded cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
fn emit_timestamp_array_checked<T: ArrowPrimitiveType<Native = i64>>(
    len: usize,
    tz: Option<Arc<str>>,
    cancel: Option<&CancellationToken>,
    value_at: impl Fn(usize) -> Option<i64>,
) -> DataFusionResult<ArrayRef> {
    check_cancel_opt(cancel)?;
    let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
    for i in 0..len {
        if i.is_multiple_of(CANCEL_POLL_INTERVAL) {
            check_cancel_opt(cancel)?;
        }
        builder.append_option(value_at(i));
    }
    let arr = builder.finish();
    let unit = match arr.data_type() {
        DataType::Timestamp(u, _) => *u,
        _ => TimeUnit::Microsecond,
    };
    let arr = match tz {
        Some(tz) => arr.with_data_type(DataType::Timestamp(unit, Some(tz))),
        None => arr,
    };
    Ok(Arc::new(arr))
}

/// Emits `Final` or `Partial` `AVG` Arrow array(s) with bounded cancellation polling.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is cancelled.
fn emit_avg_arrays_checked(
    mode: AggregateOutputMode,
    num_groups: usize,
    get: impl Fn(usize) -> AccSlot,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<ArrayRef>> {
    check_cancel_opt(cancel)?;
    match mode {
        AggregateOutputMode::Final => {
            let mut b = Float64Builder::with_capacity(num_groups);
            for g in 0..num_groups {
                if g.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel_opt(cancel)?;
                }
                let s = get(g);
                b.append_option((s.hi != 0).then(|| f64::from_bits(s.lo) / (s.hi as f64)));
            }
            Ok(vec![Arc::new(b.finish())])
        }
        AggregateOutputMode::Partial => {
            // DataFusion Avg::state_fields = [count: UInt64, sum: Float64].
            // When count == 0, emit NULL for both count and sum so DataFusion's
            // AvgGroupsAccumulator::merge_batch yields NULL (never 0.0 / 0.0 = NaN).
            let mut cnt = UInt64Builder::with_capacity(num_groups);
            let mut sum = Float64Builder::with_capacity(num_groups);
            for g in 0..num_groups {
                if g.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel_opt(cancel)?;
                }
                let s = get(g);
                if s.hi == 0 {
                    cnt.append_null();
                    sum.append_null();
                } else {
                    cnt.append_value(s.hi);
                    sum.append_value(f64::from_bits(s.lo));
                }
            }
            Ok(vec![Arc::new(cnt.finish()), Arc::new(sum.finish())])
        }
    }
}

/// Emits Arrow output array(s) for aggregate `agg_idx` across `num_groups`
/// stored in row-major `slots` (`slots[group * num_aggs + agg_idx]`).
///
/// Supports both [`AggregateOutputMode::Final`] and [`AggregateOutputMode::Partial`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 decoding fails or an unsupported
/// aggregate type is encountered.
pub(crate) fn emit_agg_arrays(
    kind: &AggKind,
    mode: AggregateOutputMode,
    slots: &[AccSlot],
    num_groups: usize,
    num_aggs: usize,
    agg_idx: usize,
    store: &StrStore<'_>,
) -> DataFusionResult<Vec<ArrayRef>> {
    emit_agg_arrays_with_cancel(
        kind,
        mode,
        slots,
        (num_groups, num_aggs, agg_idx),
        store,
        None,
    )
}

/// Emits Arrow output array(s) for aggregate `agg_idx` across `num_groups`
/// (`dims = (num_groups, num_aggs, agg_idx)`) with entry and bounded
/// (`<= 1,024` rows) cooperative cancellation polling.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if execution is cancelled, UTF-8 decoding
/// fails, or an unsupported aggregate type is encountered.
pub(crate) fn emit_agg_arrays_cancellable(
    kind: &AggKind,
    mode: AggregateOutputMode,
    slots: &[AccSlot],
    dims: (usize, usize, usize),
    store: &StrStore<'_>,
    cancel: &CancellationToken,
) -> DataFusionResult<Vec<ArrayRef>> {
    emit_agg_arrays_with_cancel(kind, mode, slots, dims, store, Some(cancel))
}

/// Shared implementation for [`emit_agg_arrays`] and [`emit_agg_arrays_cancellable`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if execution is cancelled, UTF-8 decoding
/// fails, or an unsupported aggregate type is encountered.
fn emit_agg_arrays_with_cancel(
    kind: &AggKind,
    mode: AggregateOutputMode,
    slots: &[AccSlot],
    dims: (usize, usize, usize),
    store: &StrStore<'_>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<ArrayRef>> {
    check_cancel_opt(cancel)?;
    let (num_groups, num_aggs, agg_idx) = dims;
    let get = |g: usize| slots[g * num_aggs + agg_idx];
    match kind {
        AggKind::CountStar | AggKind::Count { .. } => {
            let mut b = Int64Builder::with_capacity(num_groups);
            for g in 0..num_groups {
                if g.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel_opt(cancel)?;
                }
                b.append_value(get(g).lo.cast_signed());
            }
            Ok(vec![Arc::new(b.finish())])
        }
        AggKind::Sum { output_type, .. } => match output_type {
            DataType::Int64 => Ok(vec![emit_prim_array_checked::<Int64Type>(
                num_groups,
                cancel,
                |g| {
                    let s = get(g);
                    (s.hi != 0).then_some(s.lo.cast_signed())
                },
            )?]),
            DataType::UInt64 => Ok(vec![emit_prim_array_checked::<UInt64Type>(
                num_groups,
                cancel,
                |g| {
                    let s = get(g);
                    (s.hi != 0).then_some(s.lo)
                },
            )?]),
            DataType::Float64 => Ok(vec![emit_prim_array_checked::<Float64Type>(
                num_groups,
                cancel,
                |g| {
                    let s = get(g);
                    (s.hi != 0).then_some(f64::from_bits(s.lo))
                },
            )?]),
            other => Err(DataFusionError::Execution(format!(
                "unsupported SUM output type: {other:?}"
            ))),
        },
        AggKind::Avg { .. } => emit_avg_arrays_checked(mode, num_groups, get, cancel),
        AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
            Ok(vec![emit_typed_minmax_checked(
                data_type, num_groups, cancel, get,
            )?])
        }
        AggKind::MinBytes { data_type, .. } | AggKind::MaxBytes { data_type, .. } => {
            let mut strs = Vec::with_capacity(num_groups);
            for g in 0..num_groups {
                if g.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    check_cancel_opt(cancel)?;
                }
                let s = get(g);
                strs.push(GermanStr::from_u64_pair(s.lo, s.hi));
            }
            check_cancel_opt(cancel)?;
            Ok(vec![decode_german_str_array(data_type, &strs, store)?])
        }
    }
}

/// Decodes a numeric/date/timestamp `MIN`/`MAX` slot sequence into a typed Arrow
/// array with entry and `<= 1,024`-row cancellation polling.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if execution is cancelled or `dt` is unsupported.
fn emit_typed_minmax_checked(
    dt: &DataType,
    num_groups: usize,
    cancel: Option<&CancellationToken>,
    get: impl Fn(usize) -> AccSlot,
) -> DataFusionResult<ArrayRef> {
    let opt_slot = |g: usize| {
        let s = get(g);
        (s.hi != 0).then_some(s.lo)
    };
    match dt {
        DataType::Int8 => emit_prim_array_checked::<Int8Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i8::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Int16 => emit_prim_array_checked::<Int16Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i16::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Int32 => emit_prim_array_checked::<Int32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i32::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Int64 => emit_prim_array_checked::<Int64Type>(num_groups, cancel, |g| {
            opt_slot(g).map(u64::cast_signed)
        }),
        DataType::UInt8 => emit_prim_array_checked::<UInt8Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| lo.to_le_bytes()[0])
        }),
        DataType::UInt16 => emit_prim_array_checked::<UInt16Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| {
                let bs = lo.to_le_bytes();
                u16::from_le_bytes([bs[0], bs[1]])
            })
        }),
        DataType::UInt32 => emit_prim_array_checked::<UInt32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| {
                let bs = lo.to_le_bytes();
                u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
            })
        }),
        DataType::UInt64 => emit_prim_array_checked::<UInt64Type>(num_groups, cancel, opt_slot),
        DataType::Float32 => emit_prim_array_checked::<Float32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| narrow_f64_to_f32(f64::from_bits(lo)))
        }),
        DataType::Float64 => emit_prim_array_checked::<Float64Type>(num_groups, cancel, |g| {
            opt_slot(g).map(f64::from_bits)
        }),
        DataType::Date32 => emit_prim_array_checked::<Date32Type>(num_groups, cancel, |g| {
            opt_slot(g).map(|lo| i32::try_from(lo.cast_signed()).unwrap_or(0))
        }),
        DataType::Date64 => emit_prim_array_checked::<Date64Type>(num_groups, cancel, |g| {
            opt_slot(g).map(u64::cast_signed)
        }),
        DataType::Timestamp(TimeUnit::Second, tz) => {
            emit_timestamp_array_checked::<TimestampSecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            emit_timestamp_array_checked::<TimestampMillisecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            emit_timestamp_array_checked::<TimestampMicrosecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            emit_timestamp_array_checked::<TimestampNanosecondType>(
                num_groups,
                tz.clone(),
                cancel,
                |g| opt_slot(g).map(u64::cast_signed),
            )
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported MIN/MAX output type: {other:?}"
        ))),
    }
}

/// Calls `f` for each valid element in `vals`, skipping validity checks when
/// `has_nulls` is `false`.
#[inline]
fn for_each_valid<T: Copy>(vals: &[T], valid: &[u8], has_nulls: bool, mut f: impl FnMut(T)) {
    if has_nulls {
        for (r, &v) in vals.iter().enumerate() {
            if valid[r] != 0 {
                f(v);
            }
        }
    } else {
        for &v in vals {
            f(v);
        }
    }
}

/// Iterates over `(slot, row_idx)` pairs for one aggregate column `agg_pos =
/// (num_aggs, agg_idx)` across `slot_indices` and optional `row_indices`.
#[inline]
fn visit_l2_rows(
    l2_accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    slot_indices: &[u32],
    row_indices: Option<&[u32]>,
    mut f: impl FnMut(&mut AccSlot, usize),
) {
    let (num_aggs, agg_idx) = agg_pos;
    if let Some(rows) = row_indices {
        for (&s, &r) in slot_indices.iter().zip(rows.iter()) {
            let idx = (s as usize) * num_aggs + agg_idx;
            f(&mut l2_accs[idx], r as usize);
        }
    } else {
        for (r, &s) in slot_indices.iter().enumerate() {
            let idx = (s as usize) * num_aggs + agg_idx;
            f(&mut l2_accs[idx], r);
        }
    }
}

/// Iterates over valid typed values from `src = (vals, valid, has_nulls)` and
/// applies `f` to each target L2 accumulator slot.
#[inline]
fn visit_l2_typed_rows<T: Copy>(
    l2_accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    slot_indices: &[u32],
    row_indices: Option<&[u32]>,
    src: (&[T], &[u8], bool),
    mut f: impl FnMut(&mut AccSlot, T),
) {
    let (vals, valid, has_nulls) = src;
    if has_nulls {
        visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
            if valid[r] != 0 {
                f(slot, vals[r]);
            }
        });
    } else {
        visit_l2_rows(l2_accs, agg_pos, slot_indices, row_indices, |slot, r| {
            f(slot, vals[r]);
        });
    }
}

mod scatter;

pub use scatter::ScatterSpec;
pub(super) use scatter::validity_bytes;
pub(crate) use scatter::{
    InlineFastPlan, InlinePayloadSpec, ResolvedScatterCol, ScatterColKind, TypedScatterCol,
};
#[cfg(test)]
pub(crate) use scatter::{InlineValKind, NullableVec};

#[cfg(test)]
mod tests;
