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

use arrow::array::{ArrayRef, Float64Builder, Int64Builder, NullBufferBuilder, UInt64Builder};
use arrow::datatypes::{
    DataType, Date32Type, Date64Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use num_traits::ToPrimitive as _;

use super::german_str::{GermanStr, StrStore};
use super::key_layout::{decode_german_str_array, emit_prim_array, emit_timestamp_array};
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
    /// Underlying peeled segment (used for `COUNT(DISTINCT)` column access and `len`).
    pub(crate) seg: &'a DecodedSegment,
    /// Segment-resolved scatter columns indexed by scatter column index.
    pub(crate) cols: &'a [ResolvedScatterCol],
    /// Mapping from aggregate index `0..aggs.len()` to scatter column index.
    pub(crate) agg_to_col: &'a [Option<usize>],
}

impl<'a> ResolvedSegment<'a> {
    /// Returns an empty [`ResolvedSegment`] for aggregate plans with no scatter
    /// columns (`COUNT(*)` / `COUNT(DISTINCT)` only).
    #[inline]
    pub(crate) fn empty(seg: &'a DecodedSegment, agg_to_col: &'a [Option<usize>]) -> Self {
        Self {
            seg,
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
        f32::NAN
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
pub(crate) enum AggKind {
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
    },
    /// `AVG(col)` accumulating `(count: u64, sum: f64)`.
    Avg {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
    },
    /// `MIN(col)` over numeric, date, or timestamp types.
    Min {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
    },
    /// `MAX(col)` over numeric, date, or timestamp types.
    Max {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input/output column data type.
        data_type: DataType,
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
    /// `COUNT(DISTINCT col)` over `Int32`, `Int64`, or string/binary columns.
    CountDistinct {
        /// Column index in the scan's needed-column projection.
        proj_col: usize,
        /// Input column data type.
        input_type: DataType,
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

    /// Returns `true` when this aggregate is `COUNT(DISTINCT col)`.
    #[inline]
    pub(crate) const fn is_count_distinct(&self) -> bool {
        matches!(self, Self::CountDistinct { .. })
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
            | Self::MaxBytes { proj_col, .. }
            | Self::CountDistinct { proj_col, .. } => Some(*proj_col),
        }
    }

    /// Returns the number of 64-bit state words required by this aggregate in
    /// compact word-packed Phase 2 storage (`1` = 8 B for `CountStar`/`Count`/
    /// `CountDistinct`; `2` = 16 B for `Sum`/`Avg`/`Min`/`Max`/`MinBytes`/`MaxBytes`).
    #[inline]
    pub(crate) const fn word_count(&self) -> usize {
        match self {
            Self::CountStar | Self::Count { .. } | Self::CountDistinct { .. } => 1,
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
            Self::CountStar | Self::Count { .. } | Self::CountDistinct { .. } => {
                vec![DataType::Int64]
            }
            Self::Sum { output_type, .. } => vec![output_type.clone()],
            Self::Avg { .. } => vec![DataType::UInt64, DataType::Float64],
            Self::Min { data_type, .. }
            | Self::Max { data_type, .. }
            | Self::MinBytes { data_type, .. }
            | Self::MaxBytes { data_type, .. } => vec![data_type.clone()],
        }
    }

    /// Returns the referenced `proj_col` and its [`ScatterColKind`], or `None`
    /// when this aggregate requires no scattered input column (`CountStar` or `CountDistinct`).
    pub(crate) fn scatter_requirement(&self) -> Option<(usize, ScatterColKind)> {
        match self {
            Self::CountStar | Self::CountDistinct { .. } => None,
            Self::Count { proj_col, .. } => Some((*proj_col, ScatterColKind::Bool)),
            Self::Sum {
                proj_col,
                input_type,
                ..
            }
            | Self::Avg {
                proj_col,
                input_type,
            } => Some((*proj_col, ScatterColKind::from_data_type(input_type))),
            Self::Min {
                proj_col,
                data_type,
            }
            | Self::Max {
                proj_col,
                data_type,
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
}

/// Compact word-packed accumulator layout for Phase 2 hash tables.
///
/// `CountStar`, `Count`, and `CountDistinct` occupy **1 `u64` word (8 B)**
/// instead of a 16-byte [`AccSlot`]; `Sum`, `Avg`, `Min`, `Max`, `MinBytes`,
/// and `MaxBytes` occupy **2 `u64` words (16 B)**.
pub(crate) struct AccWordLayout {
    /// Total `u64` words per group.
    pub(crate) stride: usize,
    /// Word offset of each aggregate within a group's `stride`-word slice.
    pub(crate) offsets: Vec<usize>,
}

impl AccWordLayout {
    /// Builds a compact word-packed layout for `aggs`.
    #[must_use]
    pub(crate) fn new(aggs: &[AggKind]) -> Self {
        let mut offsets = Vec::with_capacity(aggs.len());
        let mut stride = 0usize;
        for kind in aggs {
            offsets.push(stride);
            stride += kind.word_count();
        }
        Self { stride, offsets }
    }

    /// Appends one group's initial identity accumulator words to `dst`.
    #[inline]
    pub(crate) fn init_group(&self, dst: &mut Vec<u64>, aggs: &[AggKind]) {
        for kind in aggs {
            if kind.word_count() == 1 {
                dst.push(0);
            } else {
                let slot = AccSlot::init(kind);
                dst.push(slot.lo);
                dst.push(slot.hi);
            }
        }
    }

    /// Reads aggregate `kind` at `offset` from `group_words` as an [`AccSlot`].
    #[inline]
    pub(crate) fn read_slot(group_words: &[u64], offset: usize, kind: &AggKind) -> AccSlot {
        if kind.word_count() == 1 {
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

    /// Merges a pre-aggregated [`AccSlot`] into `group_words` at `offset`.
    #[inline]
    pub(crate) fn merge_slot(
        group_words: &mut [u64],
        offset: usize,
        kind: &AggKind,
        other: AccSlot,
        store: &StrStore<'_>,
    ) {
        if kind.word_count() == 1 {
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

    /// Updates `group_words` at `offset` from a scattered SoA value at `row`.
    #[inline]
    pub(crate) fn update_from_scatter(
        group_words: &mut [u64],
        offset: usize,
        kind: &AggKind,
        scatter_col: Option<&TypedScatterCol>,
        row: usize,
        run_len: u64,
        store: &StrStore<'_>,
    ) {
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
            AggKind::CountDistinct { .. } => {}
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

    /// Adds `delta` to a 1-word count accumulator (`CountStar`/`Count`/`CountDistinct`).
    #[inline]
    pub(crate) fn add_count(group_words: &mut [u64], offset: usize, delta: u64) {
        group_words[offset] = group_words[offset].wrapping_add(delta);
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
            dst.push(Self::read_slot(group_words, self.offsets[ai], kind));
        }
    }

    /// Unpacks all `num_groups` groups from `acc_words` into a flat `Vec<AccSlot>`
    /// for batch emission.
    pub(crate) fn unpack_all(
        &self,
        acc_words: &[u64],
        num_groups: usize,
        aggs: &[AggKind],
    ) -> Vec<AccSlot> {
        let mut out = Vec::with_capacity(num_groups * aggs.len());
        if self.stride == 0 {
            return out;
        }
        for gi in 0..num_groups {
            let gw = &acc_words[gi * self.stride..(gi + 1) * self.stride];
            for (ai, kind) in aggs.iter().enumerate() {
                out.push(Self::read_slot(gw, self.offsets[ai], kind));
            }
        }
        out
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
    /// Aggregate handled outside the dict co-pre-agg path (`CountDistinct`).
    NoOp,
}

impl PreResolvedDictAgg {
    /// Estimates heap bytes retained by this pre-resolved dictionary buffer.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::CountStar | Self::NoOp => 0,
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
            AggKind::CountDistinct { .. } => Self::NoOp,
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
            (Self::CountStar, AggKind::CountStar) | (Self::NoOp, AggKind::CountDistinct { .. }) => {
                Ok(())
            }
            (Self::CountValid(valid), AggKind::Count { .. }) => {
                valid.clear();
                let Some(values) = values_opt else {
                    return Ok(());
                };
                valid.reserve(k);
                if matches!(
                    values.dtype(),
                    vortex::dtype::DType::Utf8(_) | vortex::dtype::DType::Binary(_)
                ) {
                    let (_, _, validity) = scratch.resolve_str_dict_direct(values)?;
                    if validity.all_true() {
                        valid.resize(k, 1);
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
                let (dict_slot, dict, validity) = scratch.resolve_str_dict_direct(values)?;
                vals.reserve(k);
                let all_valid = validity.all_true();
                match &dict {
                    super::german_str::BorrowedDict::Decoded(vbv) => {
                        for &c in active_codes {
                            let idx = c as usize;
                            if all_valid || validity.value(idx) {
                                let bytes = super::german_str::varbinview_bytes_at(vbv, idx);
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
                }
                Ok(())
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
pub(crate) struct AccSlot {
    /// First 64-bit state word.
    pub(crate) lo: u64,
    /// Second 64-bit state word.
    pub(crate) hi: u64,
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
    pub(crate) fn add_count(&mut self, delta: u64) {
        self.lo = self.lo.wrapping_add(delta);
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
        let i64_buf = &mut bufs.work.i64_buf;
        let u64_buf = &mut bufs.work.u64_buf;
        let f64_buf = &mut bufs.work.f64_buf;
        let valid_buf = &mut bufs.work.valid_buf;
        let str_buf = &mut bufs.work.aux_str_buf;
        match kind {
            AggKind::CountStar => {
                self.lo = self.lo.wrapping_add(len as u64);
            }
            AggKind::Count { proj_col, .. } => {
                resolve_valid_segment(&seg.columns[*proj_col], len, scratch, valid_buf)?;
                let non_nulls: u64 = valid_buf.iter().map(|&b| u64::from(b)).sum();
                self.lo = self.lo.wrapping_add(non_nulls);
            }
            AggKind::Sum {
                proj_col,
                output_type,
                ..
            } => match output_type {
                DataType::Float32 | DataType::Float64 => {
                    let has_nulls = resolve_f64_segment(
                        &seg.columns[*proj_col],
                        len,
                        scratch.dict_cache,
                        scratch.ctx,
                        f64_buf,
                        valid_buf,
                    )?;
                    if has_nulls {
                        for (r, &v) in f64_buf.iter().enumerate() {
                            if valid_buf[r] != 0 {
                                self.update_sum_f64(v);
                            }
                        }
                    } else {
                        for &v in f64_buf.iter() {
                            self.update_sum_f64(v);
                        }
                    }
                }
                DataType::UInt64 => {
                    let has_nulls = resolve_u64_segment(
                        &seg.columns[*proj_col],
                        len,
                        scratch.dict_cache,
                        scratch.ctx,
                        u64_buf,
                        valid_buf,
                    )?;
                    if has_nulls {
                        for (r, &v) in u64_buf.iter().enumerate() {
                            if valid_buf[r] != 0 {
                                self.update_sum_u64(v);
                            }
                        }
                    } else {
                        for &v in u64_buf.iter() {
                            self.update_sum_u64(v);
                        }
                    }
                }
                _ => {
                    let has_nulls = resolve_i64_segment(
                        &seg.columns[*proj_col],
                        len,
                        scratch.dict_cache,
                        scratch.ctx,
                        i64_buf,
                        valid_buf,
                    )?;
                    if has_nulls {
                        for (r, &v) in i64_buf.iter().enumerate() {
                            if valid_buf[r] != 0 {
                                self.update_sum_i64(v);
                            }
                        }
                    } else {
                        for &v in i64_buf.iter() {
                            self.update_sum_i64(v);
                        }
                    }
                }
            },
            AggKind::Avg { proj_col, .. } => {
                let has_nulls = resolve_f64_segment(
                    &seg.columns[*proj_col],
                    len,
                    scratch.dict_cache,
                    scratch.ctx,
                    f64_buf,
                    valid_buf,
                )?;
                if has_nulls {
                    for (r, &v) in f64_buf.iter().enumerate() {
                        if valid_buf[r] != 0 {
                            self.update_avg_f64(v);
                        }
                    }
                } else {
                    for &v in f64_buf.iter() {
                        self.update_avg_f64(v);
                    }
                }
            }
            AggKind::Min {
                proj_col,
                data_type,
            }
            | AggKind::Max {
                proj_col,
                data_type,
            } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                match data_type {
                    DataType::Float32 | DataType::Float64 => {
                        let has_nulls = resolve_f64_segment(
                            &seg.columns[*proj_col],
                            len,
                            scratch.dict_cache,
                            scratch.ctx,
                            f64_buf,
                            valid_buf,
                        )?;
                        if has_nulls {
                            for (r, &v) in f64_buf.iter().enumerate() {
                                if valid_buf[r] != 0 {
                                    self.update_minmax_f64(v, is_min);
                                }
                            }
                        } else {
                            for &v in f64_buf.iter() {
                                self.update_minmax_f64(v, is_min);
                            }
                        }
                    }
                    DataType::UInt64 => {
                        let has_nulls = resolve_u64_segment(
                            &seg.columns[*proj_col],
                            len,
                            scratch.dict_cache,
                            scratch.ctx,
                            u64_buf,
                            valid_buf,
                        )?;
                        if has_nulls {
                            for (r, &v) in u64_buf.iter().enumerate() {
                                if valid_buf[r] != 0 {
                                    self.update_minmax_u64(v, is_min);
                                }
                            }
                        } else {
                            for &v in u64_buf.iter() {
                                self.update_minmax_u64(v, is_min);
                            }
                        }
                    }
                    _ => {
                        let has_nulls = resolve_i64_segment(
                            &seg.columns[*proj_col],
                            len,
                            scratch.dict_cache,
                            scratch.ctx,
                            i64_buf,
                            valid_buf,
                        )?;
                        if has_nulls {
                            for (r, &v) in i64_buf.iter().enumerate() {
                                if valid_buf[r] != 0 {
                                    self.update_minmax_i64(v, is_min);
                                }
                            }
                        } else {
                            for &v in i64_buf.iter() {
                                self.update_minmax_i64(v, is_min);
                            }
                        }
                    }
                }
            }
            AggKind::MinBytes { proj_col, .. } | AggKind::MaxBytes { proj_col, .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                resolve_str_segment(&seg.columns[*proj_col], len, scratch, str_buf)?;
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                for &(gs, _) in str_buf.iter() {
                    if !gs.is_null() {
                        self.update_minmax_bytes(gs, &store, is_min);
                    }
                }
            }
            AggKind::CountDistinct { .. } => {}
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
            PreResolvedDictAgg::NoOp => {}
        }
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
            }
            | AggKind::Max {
                proj_col,
                data_type,
            } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                match data_type {
                    DataType::Float32 | DataType::Float64 => {
                        if let Some(v) = read_f64_col_row(
                            &seg.columns[*proj_col],
                            row,
                            scratch.dict_cache,
                            scratch.ctx,
                        )? {
                            self.update_minmax_f64(v, is_min);
                        }
                    }
                    DataType::UInt64 => {
                        if let Some(v) = read_u64_col_row(
                            &seg.columns[*proj_col],
                            row,
                            scratch.dict_cache,
                            scratch.ctx,
                        )? {
                            self.update_minmax_u64(v, is_min);
                        }
                    }
                    _ => {
                        if let Some(v) = read_i64_col_row(
                            &seg.columns[*proj_col],
                            row,
                            scratch.dict_cache,
                            scratch.ctx,
                        )? {
                            self.update_minmax_i64(v, is_min);
                        }
                    }
                }
            }
            AggKind::MinBytes { proj_col, .. } | AggKind::MaxBytes { proj_col, .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                let (gs, _) = read_str_col_row(&seg.columns[*proj_col], row, scratch)?;
                if !gs.is_null() {
                    let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                    self.update_minmax_bytes(gs, &store, is_min);
                }
            }
            AggKind::CountDistinct { .. } => {}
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
            AggKind::CountDistinct { .. } => {}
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
            AggKind::CountDistinct { .. } => {}
        }
    }

    /// Merges another partial [`AccSlot`] of the same `kind` into `self`.
    #[inline]
    pub(crate) fn merge(&mut self, kind: &AggKind, other: Self, store: &StrStore<'_>) {
        match kind {
            AggKind::CountStar | AggKind::Count { .. } | AggKind::CountDistinct { .. } => {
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
            if kind.is_count_distinct() {
                continue;
            }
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

    /// Updates one aggregate column `(num_aggs, agg_idx, kind)` across all
    /// rows in `slot_indices` from `resolved_col`.
    fn update_l2_single_agg_from_resolved(
        l2_accs: &mut [Self],
        agg_layout: (usize, usize, &AggKind),
        resolved_col: Option<&ResolvedScatterCol>,
        slot_indices: &[u32],
        row_indices: Option<&[u32]>,
        store: &StrStore<'_>,
    ) {
        let (num_aggs, agg_idx, kind) = agg_layout;
        macro_rules! for_each_row {
            ($slot:ident, $row:ident, $body:block) => {
                if let Some(rows) = row_indices {
                    for (&s, &r) in slot_indices.iter().zip(rows.iter()) {
                        let $slot = (s as usize) * num_aggs + agg_idx;
                        let $row = r as usize;
                        $body
                    }
                } else {
                    for ($row, &s) in slot_indices.iter().enumerate() {
                        let $slot = (s as usize) * num_aggs + agg_idx;
                        $body
                    }
                }
            };
        }
        match kind {
            AggKind::CountStar => {
                for &s in slot_indices {
                    let idx = (s as usize) * num_aggs + agg_idx;
                    l2_accs[idx].lo = l2_accs[idx].lo.wrapping_add(1);
                }
            }
            AggKind::Count { .. } => {
                if let Some(col) = resolved_col {
                    match col {
                        ResolvedScatterCol::Bool(valid) => {
                            for_each_row!(idx, r, {
                                if valid[r] != 0 {
                                    l2_accs[idx].lo = l2_accs[idx].lo.wrapping_add(1);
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
                                for_each_row!(idx, r, {
                                    if valid[r] != 0 {
                                        l2_accs[idx].lo = l2_accs[idx].lo.wrapping_add(1);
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
                            for_each_row!(idx, r, {
                                if !vals[r].0.is_null() {
                                    l2_accs[idx].lo = l2_accs[idx].lo.wrapping_add(1);
                                }
                            });
                        }
                    }
                }
            }
            AggKind::Sum { output_type, .. } => {
                if let Some(col) = resolved_col {
                    match output_type {
                        DataType::Float32 | DataType::Float64 => match col {
                            ResolvedScatterCol::F64 {
                                vals,
                                valid,
                                has_nulls,
                            } => {
                                if *has_nulls {
                                    for_each_row!(idx, r, {
                                        if valid[r] != 0 {
                                            l2_accs[idx].update_sum_f64(vals[r]);
                                        }
                                    });
                                } else {
                                    for_each_row!(idx, r, {
                                        l2_accs[idx].update_sum_f64(vals[r]);
                                    });
                                }
                            }
                            _ => {
                                for_each_row!(idx, r, {
                                    if let Some(v) = col.get_f64(r) {
                                        l2_accs[idx].update_sum_f64(v);
                                    }
                                });
                            }
                        },
                        DataType::UInt64 => match col {
                            ResolvedScatterCol::U64 {
                                vals,
                                valid,
                                has_nulls,
                            } => {
                                if *has_nulls {
                                    for_each_row!(idx, r, {
                                        if valid[r] != 0 {
                                            l2_accs[idx].update_sum_u64(vals[r]);
                                        }
                                    });
                                } else {
                                    for_each_row!(idx, r, {
                                        l2_accs[idx].update_sum_u64(vals[r]);
                                    });
                                }
                            }
                            _ => {
                                for_each_row!(idx, r, {
                                    if let Some(v) = col.get_u64(r) {
                                        l2_accs[idx].update_sum_u64(v);
                                    }
                                });
                            }
                        },
                        _ => match col {
                            ResolvedScatterCol::I64 {
                                vals,
                                valid,
                                has_nulls,
                            } => {
                                if *has_nulls {
                                    for_each_row!(idx, r, {
                                        if valid[r] != 0 {
                                            l2_accs[idx].update_sum_i64(vals[r]);
                                        }
                                    });
                                } else {
                                    for_each_row!(idx, r, {
                                        l2_accs[idx].update_sum_i64(vals[r]);
                                    });
                                }
                            }
                            _ => {
                                for_each_row!(idx, r, {
                                    if let Some(v) = col.get_i64(r) {
                                        l2_accs[idx].update_sum_i64(v);
                                    }
                                });
                            }
                        },
                    }
                }
            }
            AggKind::Avg { .. } => {
                if let Some(col) = resolved_col {
                    match col {
                        ResolvedScatterCol::F64 {
                            vals,
                            valid,
                            has_nulls,
                        } => {
                            if *has_nulls {
                                for_each_row!(idx, r, {
                                    if valid[r] != 0 {
                                        l2_accs[idx].update_avg_f64(vals[r]);
                                    }
                                });
                            } else {
                                for_each_row!(idx, r, {
                                    l2_accs[idx].update_avg_f64(vals[r]);
                                });
                            }
                        }
                        ResolvedScatterCol::I64 {
                            vals,
                            valid,
                            has_nulls,
                        } => {
                            if *has_nulls {
                                for_each_row!(idx, r, {
                                    if valid[r] != 0 {
                                        l2_accs[idx].update_avg_f64(vals[r] as f64);
                                    }
                                });
                            } else {
                                for_each_row!(idx, r, {
                                    l2_accs[idx].update_avg_f64(vals[r] as f64);
                                });
                            }
                        }
                        _ => {
                            for_each_row!(idx, r, {
                                if let Some(v) = col.get_f64(r) {
                                    l2_accs[idx].update_avg_f64(v);
                                }
                            });
                        }
                    }
                }
            }
            AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
                let is_min = matches!(kind, AggKind::Min { .. });
                if let Some(col) = resolved_col {
                    match data_type {
                        DataType::Float32 | DataType::Float64 => {
                            for_each_row!(idx, r, {
                                if let Some(v) = col.get_f64(r) {
                                    l2_accs[idx].update_minmax_f64(v, is_min);
                                }
                            });
                        }
                        DataType::UInt64 => {
                            for_each_row!(idx, r, {
                                if let Some(v) = col.get_u64(r) {
                                    l2_accs[idx].update_minmax_u64(v, is_min);
                                }
                            });
                        }
                        _ => match col {
                            ResolvedScatterCol::I64 {
                                vals,
                                valid,
                                has_nulls,
                            } => {
                                if *has_nulls {
                                    for_each_row!(idx, r, {
                                        if valid[r] != 0 {
                                            l2_accs[idx].update_minmax_i64(vals[r], is_min);
                                        }
                                    });
                                } else {
                                    for_each_row!(idx, r, {
                                        l2_accs[idx].update_minmax_i64(vals[r], is_min);
                                    });
                                }
                            }
                            _ => {
                                for_each_row!(idx, r, {
                                    if let Some(v) = col.get_i64(r) {
                                        l2_accs[idx].update_minmax_i64(v, is_min);
                                    }
                                });
                            }
                        },
                    }
                }
            }
            AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                if let Some(ResolvedScatterCol::Str(vals)) = resolved_col {
                    for_each_row!(idx, r, {
                        let gs = vals[r].0;
                        if !gs.is_null() {
                            l2_accs[idx].update_minmax_bytes(gs, store, is_min);
                        }
                    });
                }
            }
            AggKind::CountDistinct { .. } => {}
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
    pub(crate) fn update_sum_i64(&mut self, v: i64) {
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
    fn update_avg_f64(&mut self, v: f64) {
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
    fn update_minmax_i64(&mut self, v: i64, is_min: bool) {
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
    fn update_minmax_u64(&mut self, v: u64, is_min: bool) {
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
    fn update_minmax_f64(&mut self, v: f64, is_min: bool) {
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
            AggKind::CountStar | AggKind::Count { .. } | AggKind::CountDistinct { .. } => {
                Some(self.lo.cast_signed())
            }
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

/// Emits Arrow output array(s) for aggregate `agg_idx` across `num_groups`
/// stored in row-major `slots` (`slots[group * num_aggs + agg_idx]`).
///
/// Supports both [`AggregateOutputMode::Final`] and [`AggregateOutputMode::Partial`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if UTF-8 decoding fails.
pub(crate) fn emit_agg_arrays(
    kind: &AggKind,
    mode: AggregateOutputMode,
    slots: &[AccSlot],
    num_groups: usize,
    num_aggs: usize,
    agg_idx: usize,
    store: &StrStore<'_>,
) -> DataFusionResult<Vec<ArrayRef>> {
    let get = |g: usize| slots[g * num_aggs + agg_idx];
    match kind {
        AggKind::CountStar | AggKind::Count { .. } | AggKind::CountDistinct { .. } => {
            let mut b = Int64Builder::with_capacity(num_groups);
            for g in 0..num_groups {
                b.append_value(get(g).lo.cast_signed());
            }
            Ok(vec![Arc::new(b.finish())])
        }
        AggKind::Sum { output_type, .. } => match output_type {
            DataType::Int64 => Ok(vec![emit_prim_array::<Int64Type>(num_groups, |g| {
                let s = get(g);
                (s.hi != 0).then_some(s.lo.cast_signed())
            })]),
            DataType::UInt64 => Ok(vec![emit_prim_array::<UInt64Type>(num_groups, |g| {
                let s = get(g);
                (s.hi != 0).then_some(s.lo)
            })]),
            DataType::Float64 => Ok(vec![emit_prim_array::<Float64Type>(num_groups, |g| {
                let s = get(g);
                (s.hi != 0).then_some(f64::from_bits(s.lo))
            })]),
            other => Err(DataFusionError::Execution(format!(
                "unsupported SUM output type: {other:?}"
            ))),
        },
        AggKind::Avg { .. } => match mode {
            AggregateOutputMode::Final => {
                let mut b = Float64Builder::with_capacity(num_groups);
                for g in 0..num_groups {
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
        },
        AggKind::Min { data_type, .. } | AggKind::Max { data_type, .. } => {
            Ok(vec![emit_typed_minmax(data_type, num_groups, get)?])
        }
        AggKind::MinBytes { data_type, .. } | AggKind::MaxBytes { data_type, .. } => {
            let strs: Vec<GermanStr> = (0..num_groups)
                .map(|g| {
                    let s = get(g);
                    GermanStr::from_u64_pair(s.lo, s.hi)
                })
                .collect();
            Ok(vec![decode_german_str_array(data_type, &strs, store)?])
        }
    }
}

/// Decodes a numeric/date/timestamp `MIN`/`MAX` slot sequence into a typed Arrow array.
fn emit_typed_minmax(
    dt: &DataType,
    num_groups: usize,
    get: impl Fn(usize) -> AccSlot,
) -> DataFusionResult<ArrayRef> {
    let opt_slot = |g: usize| {
        let s = get(g);
        (s.hi != 0).then_some(s.lo)
    };
    match dt {
        DataType::Int8 => Ok(emit_prim_array::<Int8Type>(num_groups, |g| {
            opt_slot(g).map(|lo| i8::try_from(lo.cast_signed()).unwrap_or(0))
        })),
        DataType::Int16 => Ok(emit_prim_array::<Int16Type>(num_groups, |g| {
            opt_slot(g).map(|lo| i16::try_from(lo.cast_signed()).unwrap_or(0))
        })),
        DataType::Int32 => Ok(emit_prim_array::<Int32Type>(num_groups, |g| {
            opt_slot(g).map(|lo| i32::try_from(lo.cast_signed()).unwrap_or(0))
        })),
        DataType::Int64 => Ok(emit_prim_array::<Int64Type>(num_groups, |g| {
            opt_slot(g).map(u64::cast_signed)
        })),
        DataType::UInt8 => Ok(emit_prim_array::<UInt8Type>(num_groups, |g| {
            opt_slot(g).map(|lo| lo.to_le_bytes()[0])
        })),
        DataType::UInt16 => Ok(emit_prim_array::<UInt16Type>(num_groups, |g| {
            opt_slot(g).map(|lo| {
                let bs = lo.to_le_bytes();
                u16::from_le_bytes([bs[0], bs[1]])
            })
        })),
        DataType::UInt32 => Ok(emit_prim_array::<UInt32Type>(num_groups, |g| {
            opt_slot(g).map(|lo| {
                let bs = lo.to_le_bytes();
                u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
            })
        })),
        DataType::UInt64 => Ok(emit_prim_array::<UInt64Type>(num_groups, opt_slot)),
        DataType::Float32 => Ok(emit_prim_array::<Float32Type>(num_groups, |g| {
            opt_slot(g).map(|lo| narrow_f64_to_f32(f64::from_bits(lo)))
        })),
        DataType::Float64 => Ok(emit_prim_array::<Float64Type>(num_groups, |g| {
            opt_slot(g).map(f64::from_bits)
        })),
        DataType::Date32 => Ok(emit_prim_array::<Date32Type>(num_groups, |g| {
            opt_slot(g).map(|lo| i32::try_from(lo.cast_signed()).unwrap_or(0))
        })),
        DataType::Date64 => Ok(emit_prim_array::<Date64Type>(num_groups, |g| {
            opt_slot(g).map(u64::cast_signed)
        })),
        DataType::Timestamp(TimeUnit::Second, tz) => Ok(
            emit_timestamp_array::<TimestampSecondType>(num_groups, tz.clone(), |g| {
                opt_slot(g).map(u64::cast_signed)
            }),
        ),
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            Ok(emit_timestamp_array::<TimestampMillisecondType>(
                num_groups,
                tz.clone(),
                |g| opt_slot(g).map(u64::cast_signed),
            ))
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            Ok(emit_timestamp_array::<TimestampMicrosecondType>(
                num_groups,
                tz.clone(),
                |g| opt_slot(g).map(u64::cast_signed),
            ))
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            Ok(emit_timestamp_array::<TimestampNanosecondType>(
                num_groups,
                tz.clone(),
                |g| opt_slot(g).map(u64::cast_signed),
            ))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported MIN/MAX output type: {other:?}"
        ))),
    }
}

/// Native physical storage width for one scattered SoA column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScatterColKind {
    /// 1-byte validity-only flag (`0` = null, `1` = non-null) for `COUNT(col)`
    /// on any Arrow type (bool, decimal, string, numeric) without copying bytes.
    Bool,
    /// 2-byte signed integer (`Int8`, `Int16`, `UInt8`).
    I16,
    /// 4-byte signed integer (`Int32`, `UInt16`, `Date32`).
    I32,
    /// 8-byte signed integer (`Int64`, `UInt32`, `Date64`, `Timestamp`).
    I64,
    /// 8-byte unsigned integer (`UInt64`).
    U64,
    /// 8-byte floating-point (`Float32`, `Float64`).
    F64,
    /// 16-byte [`GermanStr`] (`Utf8`, `LargeUtf8`, `Utf8View`, `Binary`, etc.).
    Str,
}

impl ScatterColKind {
    /// Selects the narrowest native scatter width for `dt`.
    #[inline]
    pub(crate) const fn from_data_type(dt: &DataType) -> Self {
        match dt {
            DataType::Int8 | DataType::Int16 | DataType::UInt8 => Self::I16,
            DataType::Int32 | DataType::UInt16 | DataType::Date32 => Self::I32,
            DataType::UInt64 => Self::U64,
            DataType::Float32 | DataType::Float64 => Self::F64,
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => Self::Str,
            _ => Self::I64,
        }
    }
}

/// Deduplicated SoA scatter column descriptor shared by Phase 1 and Phase 2.
#[derive(Debug, Clone)]
pub(crate) struct ScatterSpec {
    /// Unique `(proj_col, ScatterColKind)` columns to scatter (`empty` for `COUNT(*)`).
    pub(crate) cols: Vec<(usize, ScatterColKind)>,
    /// For each `AggKind` in `aggs`, the index in `self.cols` (or `None` for `CountStar`/`CountDistinct`).
    pub(crate) agg_to_col: Vec<Option<usize>>,
}

impl ScatterSpec {
    /// Builds a deduplicated [`ScatterSpec`] from `aggs`.
    ///
    /// A validity-only `COUNT(col)` ([`ScatterColKind::Bool`]) shares any richer
    /// scatter column already present for the same `proj_col`, and is upgraded
    /// in place if a subsequent aggregate needs the typed values of `proj_col`.
    #[must_use]
    pub(crate) fn build(aggs: &[AggKind]) -> Self {
        let mut cols: Vec<(usize, ScatterColKind)> = Vec::new();
        let mut agg_to_col = Vec::with_capacity(aggs.len());
        for agg in aggs {
            if let Some((proj_col, kind)) = agg.scatter_requirement() {
                if kind == ScatterColKind::Bool {
                    if let Some(pos) = cols.iter().position(|(p, _)| *p == proj_col) {
                        agg_to_col.push(Some(pos));
                    } else {
                        let pos = cols.len();
                        cols.push((proj_col, kind));
                        agg_to_col.push(Some(pos));
                    }
                } else if let Some(pos) = cols.iter().position(|c| *c == (proj_col, kind)) {
                    agg_to_col.push(Some(pos));
                } else if let Some(pos) = cols
                    .iter()
                    .position(|&(p, k)| p == proj_col && k == ScatterColKind::Bool)
                {
                    cols[pos].1 = kind;
                    agg_to_col.push(Some(pos));
                } else {
                    let pos = cols.len();
                    cols.push((proj_col, kind));
                    agg_to_col.push(Some(pos));
                }
            } else {
                agg_to_col.push(None);
            }
        }
        Self { cols, agg_to_col }
    }

    /// Returns the number of scattered input columns (`0` for `COUNT(*)` / `DISTINCT`).
    #[inline]
    pub(crate) fn num_cols(&self) -> usize {
        self.cols.len()
    }

    /// Allocates empty [`TypedScatterCol`] vectors matching `self.cols`.
    pub(crate) fn new_empty_cols(&self) -> Vec<TypedScatterCol> {
        self.cols
            .iter()
            .map(|&(_, kind)| TypedScatterCol::new(kind))
            .collect()
    }
}

/// Generic compact vector paired with a lazily allocated validity bitmap.
///
/// When no `NULL` is observed, `nulls` stays `None` (zero extra memory or bitmap work).
pub(crate) struct NullableVec<T> {
    /// Packed values (`T::default()` at null positions).
    values: Vec<T>,
    /// Lazily allocated validity bitmap.
    nulls: Option<NullBufferBuilder>,
}

impl<T: Copy + Default> NullableVec<T> {
    /// Creates an empty [`NullableVec`].
    #[must_use]
    const fn new() -> Self {
        Self {
            values: Vec::new(),
            nulls: None,
        }
    }

    /// Returns estimated heap bytes retained by this vector and its null bitmap.
    fn allocated_bytes(&self) -> usize {
        self.values.capacity() * size_of::<T>()
            + self.nulls.as_ref().map_or(0, |n| n.len().div_ceil(8))
    }

    /// Clears all buffered values while retaining the backing `values` capacity.
    #[inline]
    fn clear(&mut self) {
        self.values.clear();
        self.nulls = None;
    }

    /// Reserves capacity for at least `additional` more elements.
    #[inline]
    fn reserve(&mut self, additional: usize) {
        self.values.reserve(additional);
    }

    /// Appends a known non-null value (zero null-bitmap overhead when no nulls exist).
    #[inline]
    fn push_non_null(&mut self, v: T) {
        if let Some(nb) = self.nulls.as_mut() {
            nb.append_non_null();
        }
        self.values.push(v);
    }

    /// Appends an optional value, initializing `nulls` lazily on the first `None`.
    #[inline]
    pub(crate) fn push_opt(&mut self, opt: Option<T>) {
        if let Some(v) = opt {
            if let Some(nb) = self.nulls.as_mut() {
                nb.append_non_null();
            }
            self.values.push(v);
        } else {
            let nb = self.nulls.get_or_insert_with(|| {
                let mut b = NullBufferBuilder::new(self.values.len() + 64);
                b.append_n_non_nulls(self.values.len());
                b
            });
            nb.append_null();
            self.values.push(T::default());
        }
    }

    /// Returns `true` when `row` is non-null.
    #[inline]
    fn is_valid(&self, row: usize) -> bool {
        self.nulls.as_ref().is_none_or(|b| b.is_valid(row))
    }

    /// Reads `row` as `Option<T>`.
    #[inline]
    fn get(&self, row: usize) -> Option<T> {
        self.is_valid(row).then(|| self.values[row])
    }

    /// Copies row `src_row` from `src` into `self` with a fast zero-branch path
    /// when `src` contains no nulls.
    #[inline]
    fn push_from(&mut self, src: &Self, src_row: usize) {
        if let Some(sn) = &src.nulls {
            self.push_opt(sn.is_valid(src_row).then(|| src.values[src_row]));
        } else {
            self.push_non_null(src.values[src_row]);
        }
    }
}

/// Structure-of-Arrays (SoA) native-width scatter buffer with lazy validity tracking.
pub(crate) enum TypedScatterCol {
    /// 1-byte validity-only column (`0` = null, `1` = valid).
    Bool(Vec<u8>),
    /// 2-byte signed integer column.
    I16(NullableVec<i16>),
    /// 4-byte signed integer column.
    I32(NullableVec<i32>),
    /// 8-byte signed integer column.
    I64(NullableVec<i64>),
    /// 8-byte unsigned integer column.
    U64(NullableVec<u64>),
    /// 8-byte floating-point column.
    F64(NullableVec<f64>),
    /// 16-byte [`GermanStr`] column (`GermanStr::NULL` encodes null natively).
    Str(Vec<GermanStr>),
}

impl TypedScatterCol {
    /// Creates an empty [`TypedScatterCol`] of `kind`.
    #[must_use]
    pub(crate) fn new(kind: ScatterColKind) -> Self {
        match kind {
            ScatterColKind::Bool => Self::Bool(Vec::new()),
            ScatterColKind::I16 => Self::I16(NullableVec::new()),
            ScatterColKind::I32 => Self::I32(NullableVec::new()),
            ScatterColKind::I64 => Self::I64(NullableVec::new()),
            ScatterColKind::U64 => Self::U64(NullableVec::new()),
            ScatterColKind::F64 => Self::F64(NullableVec::new()),
            ScatterColKind::Str => Self::Str(Vec::new()),
        }
    }

    /// Clears buffered values while retaining inner vector capacities for reuse.
    #[inline]
    pub(crate) fn clear(&mut self) {
        match self {
            Self::Bool(v) => v.clear(),
            Self::I16(v) => v.clear(),
            Self::I32(v) => v.clear(),
            Self::I64(v) => v.clear(),
            Self::U64(v) => v.clear(),
            Self::F64(v) => v.clear(),
            Self::Str(v) => v.clear(),
        }
    }

    /// Creates an empty [`TypedScatterCol`] matching the variant of `self`.
    #[must_use]
    pub(crate) fn new_empty_like(&self) -> Self {
        match self {
            Self::Bool(_) => Self::Bool(Vec::new()),
            Self::I16(_) => Self::I16(NullableVec::new()),
            Self::I32(_) => Self::I32(NullableVec::new()),
            Self::I64(_) => Self::I64(NullableVec::new()),
            Self::U64(_) => Self::U64(NullableVec::new()),
            Self::F64(_) => Self::F64(NullableVec::new()),
            Self::Str(_) => Self::Str(Vec::new()),
        }
    }

    /// Copies row `row` from `src` (constructed from the same [`ScatterSpec`]
    /// column variant) into `self`.
    ///
    /// # Panics
    ///
    /// Panics if `self` and `src` have different [`TypedScatterCol`] variants.
    #[inline]
    pub(crate) fn push_row_from(&mut self, src: &Self, row: usize) {
        match (self, src) {
            (Self::Bool(dst), Self::Bool(s)) => dst.push(s[row]),
            (Self::I16(dst), Self::I16(s)) => dst.push_from(s, row),
            (Self::I32(dst), Self::I32(s)) => dst.push_from(s, row),
            (Self::I64(dst), Self::I64(s)) => dst.push_from(s, row),
            (Self::U64(dst), Self::U64(s)) => dst.push_from(s, row),
            (Self::F64(dst), Self::F64(s)) => dst.push_from(s, row),
            (Self::Str(dst), Self::Str(s)) => dst.push(s[row]),
            _ => unreachable!("mismatched TypedScatterCol variants"),
        }
    }

    /// Scatters all rows of `self` into `dsts[indices[i]].cols[col_idx]` using
    /// a single hoisted variant + nullability check outside the row loop.
    pub(crate) fn scatter_by_indices<K: super::key_layout::GroupKey>(
        &self,
        indices: &[u8],
        dsts: &mut [super::partitions::PartitionScatter<K>],
        col_idx: usize,
    ) {
        if indices.is_empty() {
            return;
        }
        macro_rules! scatter_nullable {
            ($src:expr, $variant:ident) => {{
                if let Some(src_nulls) = &$src.nulls {
                    for (i, &sb) in indices.iter().enumerate() {
                        let Self::$variant(dst) = &mut dsts[usize::from(sb)].cols[col_idx] else {
                            unreachable!();
                        };
                        if src_nulls.is_valid(i) {
                            dst.push_non_null($src.values[i]);
                        } else {
                            dst.push_opt(None);
                        }
                    }
                } else {
                    for (i, &sb) in indices.iter().enumerate() {
                        let Self::$variant(dst) = &mut dsts[usize::from(sb)].cols[col_idx] else {
                            unreachable!();
                        };
                        dst.push_non_null($src.values[i]);
                    }
                }
            }};
        }
        match self {
            Self::Bool(src) => {
                for (i, &sb) in indices.iter().enumerate() {
                    let Self::Bool(dst) = &mut dsts[usize::from(sb)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[i]);
                }
            }
            Self::I16(src) => scatter_nullable!(src, I16),
            Self::I32(src) => scatter_nullable!(src, I32),
            Self::I64(src) => scatter_nullable!(src, I64),
            Self::U64(src) => scatter_nullable!(src, U64),
            Self::F64(src) => scatter_nullable!(src, F64),
            Self::Str(src) => {
                for (i, &sb) in indices.iter().enumerate() {
                    let Self::Str(dst) = &mut dsts[usize::from(sb)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[i]);
                }
            }
        }
    }

    /// Reserves capacity for at least `additional` more rows.
    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) {
        match self {
            Self::Bool(v) => v.reserve(additional),
            Self::I16(v) => v.reserve(additional),
            Self::I32(v) => v.reserve(additional),
            Self::I64(v) => v.reserve(additional),
            Self::U64(v) => v.reserve(additional),
            Self::F64(v) => v.reserve(additional),
            Self::Str(v) => v.reserve(additional),
        }
    }

    /// Returns estimated heap bytes reserved by this column.
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Bool(v) => v.capacity(),
            Self::I16(v) => v.allocated_bytes(),
            Self::I32(v) => v.allocated_bytes(),
            Self::I64(v) => v.allocated_bytes(),
            Self::U64(v) => v.allocated_bytes(),
            Self::F64(v) => v.allocated_bytes(),
            Self::Str(v) => v.capacity() * size_of::<GermanStr>(),
        }
    }

    /// Tags any arena-backed [`GermanStr`] values in this column with `worker_idx`.
    pub(crate) fn tag_arena_id(&mut self, worker_idx: u16) {
        if let Self::Str(values) = self {
            for v in values.iter_mut() {
                *v = v.with_arena_id(worker_idx);
            }
        }
    }

    /// Returns `true` when `row` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, row: usize) -> bool {
        match self {
            Self::Bool(v) => v[row] != 0,
            Self::I16(v) => v.is_valid(row),
            Self::I32(v) => v.is_valid(row),
            Self::I64(v) => v.is_valid(row),
            Self::U64(v) => v.is_valid(row),
            Self::F64(v) => v.is_valid(row),
            Self::Str(v) => !v[row].is_null(),
        }
    }

    /// Reads `row` as `Option<i64>`.
    #[inline]
    pub(crate) fn get_i64(&self, row: usize) -> Option<i64> {
        match self {
            Self::I16(v) => v.get(row).map(i64::from),
            Self::I32(v) => v.get(row).map(i64::from),
            Self::I64(v) => v.get(row),
            Self::U64(v) => v.get(row).map(u64::cast_signed),
            Self::Bool(_) | Self::F64(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<u64>`.
    #[inline]
    pub(crate) fn get_u64(&self, row: usize) -> Option<u64> {
        match self {
            Self::U64(v) => v.get(row),
            Self::I16(v) => v.get(row).and_then(|x| u64::try_from(x).ok()),
            Self::I32(v) => v.get(row).and_then(|x| u64::try_from(x).ok()),
            Self::I64(v) => v.get(row).map(i64::cast_unsigned),
            Self::Bool(_) | Self::F64(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<f64>`.
    #[inline]
    pub(crate) fn get_f64(&self, row: usize) -> Option<f64> {
        match self {
            Self::I16(v) => v.get(row).map(f64::from),
            Self::I32(v) => v.get(row).map(f64::from),
            Self::I64(v) => v.get(row).map(|x| x as f64),
            Self::U64(v) => v.get(row).map(|x| x as f64),
            Self::F64(v) => v.get(row),
            Self::Bool(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<GermanStr>` (non-null).
    #[inline]
    pub(crate) fn get_str(&self, row: usize) -> Option<GermanStr> {
        match self {
            Self::Str(v) => {
                let g = v[row];
                (!g.is_null()).then_some(g)
            }
            _ => None,
        }
    }
}

/// Pre-resolved segment-level scatter column buffer hoisting `VortexColumn` and
/// `DictValuesCache::get_or_decode_prim` outside the Phase 1 row loop.
pub(crate) enum ResolvedScatterCol {
    /// 1-byte validity flags (`0` = null, `1` = valid).
    Bool(Vec<u8>),
    /// Resolved `i64` values with optional validity flags (`has_nulls`).
    I64 {
        /// Resolved signed integer values (`0` at null positions).
        vals: Vec<i64>,
        /// Validity flags (`0` = null, `1` = valid), populated only when `has_nulls`.
        valid: Vec<u8>,
        /// Whether any row in the segment is null.
        has_nulls: bool,
    },
    /// Resolved `u64` values with optional validity flags (`has_nulls`).
    U64 {
        /// Resolved unsigned integer values (`0` at null positions).
        vals: Vec<u64>,
        /// Validity flags (`0` = null, `1` = valid), populated only when `has_nulls`.
        valid: Vec<u8>,
        /// Whether any row in the segment is null.
        has_nulls: bool,
    },
    /// Resolved `f64` values with optional validity flags (`has_nulls`).
    F64 {
        /// Resolved floating-point values (`0.0` at null positions).
        vals: Vec<f64>,
        /// Validity flags (`0` = null, `1` = valid), populated only when `has_nulls`.
        valid: Vec<u8>,
        /// Whether any row in the segment is null.
        has_nulls: bool,
    },
    /// Resolved `(GermanStr, hash)` string values.
    Str(Vec<(GermanStr, u64)>),
}

impl ResolvedScatterCol {
    /// Creates an empty reusable [`ResolvedScatterCol`] matching `kind`.
    #[must_use]
    pub(crate) fn new(kind: ScatterColKind) -> Self {
        match kind {
            ScatterColKind::Bool => Self::Bool(Vec::new()),
            ScatterColKind::I16 | ScatterColKind::I32 | ScatterColKind::I64 => Self::I64 {
                vals: Vec::new(),
                valid: Vec::new(),
                has_nulls: false,
            },
            ScatterColKind::U64 => Self::U64 {
                vals: Vec::new(),
                valid: Vec::new(),
                has_nulls: false,
            },
            ScatterColKind::F64 => Self::F64 {
                vals: Vec::new(),
                valid: Vec::new(),
                has_nulls: false,
            },
            ScatterColKind::Str => Self::Str(Vec::new()),
        }
    }

    /// Estimates heap bytes retained by this reusable segment scatter buffer.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Bool(v) => v.capacity(),
            Self::I64 { vals, valid, .. } => vals.capacity() * size_of::<i64>() + valid.capacity(),
            Self::U64 { vals, valid, .. } => vals.capacity() * size_of::<u64>() + valid.capacity(),
            Self::F64 { vals, valid, .. } => vals.capacity() * size_of::<f64>() + valid.capacity(),
            Self::Str(v) => v.capacity() * size_of::<(GermanStr, u64)>(),
        }
    }

    /// Returns `true` when `row` is non-null.
    #[inline]
    pub(crate) fn is_valid(&self, row: usize) -> bool {
        match self {
            Self::Bool(v) => v[row] != 0,
            Self::I64 {
                valid, has_nulls, ..
            }
            | Self::U64 {
                valid, has_nulls, ..
            }
            | Self::F64 {
                valid, has_nulls, ..
            } => !*has_nulls || valid[row] != 0,
            Self::Str(v) => !v[row].0.is_null(),
        }
    }

    /// Reads `row` as `Option<i64>`.
    #[inline]
    pub(crate) fn get_i64(&self, row: usize) -> Option<i64> {
        match self {
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row]),
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row].cast_signed()),
            Self::Bool(_) | Self::F64 { .. } | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<u64>`.
    #[inline]
    pub(crate) fn get_u64(&self, row: usize) -> Option<u64> {
        match self {
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row]),
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row].cast_unsigned()),
            Self::Bool(_) | Self::F64 { .. } | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<f64>`.
    #[inline]
    pub(crate) fn get_f64(&self, row: usize) -> Option<f64> {
        match self {
            Self::F64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row]),
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row] as f64),
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => (!*has_nulls || valid[row] != 0).then(|| vals[row] as f64),
            Self::Bool(_) | Self::Str(_) => None,
        }
    }

    /// Reads `row` as `Option<GermanStr>` (non-null).
    #[inline]
    pub(crate) fn get_str(&self, row: usize) -> Option<GermanStr> {
        match self {
            Self::Str(v) => {
                let gs = v[row].0;
                (!gs.is_null()).then_some(gs)
            }
            _ => None,
        }
    }

    /// Scatters the selected segment `row_indices` into
    /// `dsts[part_indices[i]].cols[col_idx]` using a single hoisted variant +
    /// nullability dispatch outside the row loop (used by batched `FixedPlusStr`
    /// and single-column `NULL` side-accumulator subsets).
    pub(crate) fn scatter_by_row_indices<K: super::key_layout::GroupKey>(
        &self,
        row_indices: &[u32],
        part_indices: &[u8],
        dsts: &mut [super::partitions::PartitionScatter<K>],
        col_idx: usize,
    ) {
        if row_indices.is_empty() {
            return;
        }
        match (self, &dsts[0].cols[col_idx]) {
            (Self::Bool(src), TypedScatterCol::Bool(_)) => {
                for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                    let TypedScatterCol::Bool(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[r as usize]);
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::I16(_),
            ) => {
                if *has_nulls {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let r = r as usize;
                        let TypedScatterCol::I16(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        if valid[r] != 0 {
                            dst.push_non_null(i16::try_from(vals[r]).unwrap_or(0));
                        } else {
                            dst.push_opt(None);
                        }
                    }
                } else {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let TypedScatterCol::I16(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(i16::try_from(vals[r as usize]).unwrap_or(0));
                    }
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::I32(_),
            ) => {
                if *has_nulls {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let r = r as usize;
                        let TypedScatterCol::I32(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        if valid[r] != 0 {
                            dst.push_non_null(i32::try_from(vals[r]).unwrap_or(0));
                        } else {
                            dst.push_opt(None);
                        }
                    }
                } else {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let TypedScatterCol::I32(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(i32::try_from(vals[r as usize]).unwrap_or(0));
                    }
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::I64(_),
            ) => {
                if *has_nulls {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let r = r as usize;
                        let TypedScatterCol::I64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        if valid[r] != 0 {
                            dst.push_non_null(vals[r]);
                        } else {
                            dst.push_opt(None);
                        }
                    }
                } else {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let TypedScatterCol::I64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(vals[r as usize]);
                    }
                }
            }
            (
                Self::U64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::U64(_),
            ) => {
                if *has_nulls {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let r = r as usize;
                        let TypedScatterCol::U64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        if valid[r] != 0 {
                            dst.push_non_null(vals[r]);
                        } else {
                            dst.push_opt(None);
                        }
                    }
                } else {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let TypedScatterCol::U64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(vals[r as usize]);
                    }
                }
            }
            (
                Self::F64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::F64(_),
            ) => {
                if *has_nulls {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let r = r as usize;
                        let TypedScatterCol::F64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        if valid[r] != 0 {
                            dst.push_non_null(vals[r]);
                        } else {
                            dst.push_opt(None);
                        }
                    }
                } else {
                    for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                        let TypedScatterCol::F64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(vals[r as usize]);
                    }
                }
            }
            (Self::Str(src), TypedScatterCol::Str(_)) => {
                for (&r, &p) in row_indices.iter().zip(part_indices.iter()) {
                    let TypedScatterCol::Str(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[r as usize].0);
                }
            }
            _ => unreachable!("mismatched ResolvedScatterCol and TypedScatterCol"),
        }
    }

    /// Populates this reusable buffer from `seg.columns[proj_col]` in one
    /// segment-level pass (hoisting dictionary decoding outside the row loop).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or reservation fails.
    pub(crate) fn resolve_from_segment(
        &mut self,
        seg: &DecodedSegment,
        proj_col: usize,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let col = &seg.columns[proj_col];
        let len = seg.len;
        match self {
            Self::Bool(v) => resolve_valid_segment(col, len, scratch, v),
            Self::I64 {
                vals,
                valid,
                has_nulls,
            } => {
                *has_nulls =
                    resolve_i64_segment(col, len, scratch.dict_cache, scratch.ctx, vals, valid)?;
                Ok(())
            }
            Self::U64 {
                vals,
                valid,
                has_nulls,
            } => {
                *has_nulls =
                    resolve_u64_segment(col, len, scratch.dict_cache, scratch.ctx, vals, valid)?;
                Ok(())
            }
            Self::F64 {
                vals,
                valid,
                has_nulls,
            } => {
                *has_nulls =
                    resolve_f64_segment(col, len, scratch.dict_cache, scratch.ctx, vals, valid)?;
                Ok(())
            }
            Self::Str(v) => resolve_str_segment(col, len, scratch, v),
        }
    }

    /// Scatters rows `start_row..start_row + indices.len()` from `self` into
    /// `dsts[indices[i]].cols[col_idx]` using a single hoisted variant + null-flag
    /// dispatch outside the row loop (zero per-row enum branching).
    pub(crate) fn scatter_by_indices<K: super::key_layout::GroupKey>(
        &self,
        start_row: usize,
        indices: &[u8],
        dsts: &mut [super::partitions::PartitionScatter<K>],
        col_idx: usize,
    ) {
        if indices.is_empty() {
            return;
        }
        match (self, &dsts[0].cols[col_idx]) {
            (Self::Bool(src), TypedScatterCol::Bool(_)) => {
                for (i, &p) in indices.iter().enumerate() {
                    let TypedScatterCol::Bool(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[start_row + i]);
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::I16(_),
            ) => {
                if *has_nulls {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::I16(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_opt((valid[r] != 0).then(|| i16::try_from(vals[r]).unwrap_or(0)));
                    }
                } else {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::I16(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(i16::try_from(vals[r]).unwrap_or(0));
                    }
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::I32(_),
            ) => {
                if *has_nulls {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::I32(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_opt((valid[r] != 0).then(|| i32::try_from(vals[r]).unwrap_or(0)));
                    }
                } else {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::I32(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(i32::try_from(vals[r]).unwrap_or(0));
                    }
                }
            }
            (
                Self::I64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::I64(_),
            ) => {
                if *has_nulls {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::I64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_opt((valid[r] != 0).then(|| vals[r]));
                    }
                } else {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::I64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(vals[r]);
                    }
                }
            }
            (
                Self::U64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::U64(_),
            ) => {
                if *has_nulls {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::U64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_opt((valid[r] != 0).then(|| vals[r]));
                    }
                } else {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::U64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(vals[r]);
                    }
                }
            }
            (
                Self::F64 {
                    vals,
                    valid,
                    has_nulls,
                },
                TypedScatterCol::F64(_),
            ) => {
                if *has_nulls {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::F64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_opt((valid[r] != 0).then(|| vals[r]));
                    }
                } else {
                    for (i, &p) in indices.iter().enumerate() {
                        let r = start_row + i;
                        let TypedScatterCol::F64(dst) = &mut dsts[usize::from(p)].cols[col_idx]
                        else {
                            unreachable!();
                        };
                        dst.push_non_null(vals[r]);
                    }
                }
            }
            (Self::Str(src), TypedScatterCol::Str(_)) => {
                for (i, &p) in indices.iter().enumerate() {
                    let TypedScatterCol::Str(dst) = &mut dsts[usize::from(p)].cols[col_idx] else {
                        unreachable!();
                    };
                    dst.push(src[start_row + i].0);
                }
            }
            _ => unreachable!("mismatched ResolvedScatterCol and TypedScatterCol"),
        }
    }
}
