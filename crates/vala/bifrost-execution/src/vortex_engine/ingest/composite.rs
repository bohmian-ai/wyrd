//! Composite fixed + multi-string [`DictHandle`] key ingestion and native
//! `CASE WHEN <int_pred> THEN <dict_col> ELSE <const> END` handle selection.
//!
//! Avoids Arrow [`arrow::row::RowConverter`] materialization. Fixed columns, a
//! separate string null-validity mask, and query-stable 64-bit [`DictHandle`]s
//! are probed directly against the worker L2 table with semantic hashing and
//! exact cross-dictionary byte equality; a compact arena record is allocated
//! only when a probe miss inserts a new group or a row spills to scatter.

use std::sync::Arc;

use arrow::array::{
    Array as _, BinaryArray, BinaryViewArray, LargeBinaryArray, LargeStringArray, StringArray,
    StringViewArray,
};
use arrow::datatypes::DataType;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::VarBinViewArray;
use vortex::dtype::PType;

use crate::resources::memory::vec_growth_bytes_for;

use super::super::agg_state::{AccSlot, AggKind, ResolvedSegment};
use super::super::dict_eval::{COMPACT_NULL_ID, CompactedDict};
use super::super::german_str::{
    DictHandle, GermanStr, HashedGermanStr, StrArena, StrStore, mix_u128,
};
use super::super::key_layout::{CaseIntPred, CompositeDictKeySchema, CompositeStrCol, IntCmpOp};
use super::super::memory::TrackedReservation;
use super::super::vector::{
    DecodedSegment, DictCodes, VortexColumn, WorkerScratch, resolve_i64_segment,
    resolve_u64_segment, visit_dict_codes,
};
use crate::storage::CachedDecodedVarBinView;
use crate::storage::dictionary::hash::{STR_NULL_HASH, mix_u64};

/// Maximum composite arena record byte size (`16 B fixed + 8 B mask + 64 * 8 B handles`).
const MAX_COMPOSITE_RECORD_BYTES: usize = 16 + 8 + 64 * 8;

/// SQL three-valued logic encoding for [`CasePredScratch::eval_pred`].
const PRED_FALSE: u8 = 0;
/// SQL three-valued logic `TRUE`.
const PRED_TRUE: u8 = 1;
/// SQL three-valued logic `NULL`.
const PRED_NULL: u8 = 2;

/// Per-row resolved string handle entry `(valid, handle, semantic_hash)`.
#[derive(Clone, Copy)]
struct ResolvedHandleRow {
    /// `true` when non-null; `false` for SQL `NULL` (distinct from `""` and code `0`).
    valid: bool,
    /// Packed `(dict_slot << 32) | code` handle (`DictHandle::ZERO` when `!valid`).
    handle: DictHandle,
    /// Canonical 64-bit semantic hash (`STR_NULL_HASH` when `!valid`).
    hash: u64,
}

impl ResolvedHandleRow {
    /// Canonical SQL `NULL` row entry.
    const NULL: Self = Self {
        valid: false,
        handle: DictHandle::ZERO,
        hash: STR_NULL_HASH,
    };
}

/// Typed composite key layout selected once per execution from a
/// [`CompositeDictKeySchema`]: fixed header width, string-validity mask width,
/// and string column count.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompositeLayout {
    /// Fixed-width header class: `0` (0 B), `1` (8 B), or `2` (16 B).
    fixed_class: u8,
    /// Fixed-width header byte length (`0`, `8`, or `16`).
    fixed_bytes: usize,
    /// String null-validity mask byte length (`1` or `8`).
    valid_bytes: usize,
    /// Number of string/binary handle columns (`1..=64`).
    num_strs: usize,
}

impl CompositeLayout {
    /// Selects the typed record layout for `composite`.
    #[must_use]
    pub(crate) fn select(composite: &CompositeDictKeySchema) -> Self {
        Self {
            fixed_class: composite.fixed_class,
            fixed_bytes: composite.fixed_bytes(),
            valid_bytes: composite.valid_bytes(),
            num_strs: composite.str_cols.len(),
        }
    }

    /// Byte length of the fixed header plus validity mask.
    #[inline]
    const fn header_bytes(self) -> usize {
        self.fixed_bytes + self.valid_bytes
    }

    /// Total record byte length (`header + 8 * num_strs`).
    #[inline]
    const fn record_bytes(self) -> usize {
        self.header_bytes() + self.num_strs * 8
    }
}

/// Work counters for composite direct ingest, accumulated per worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompositeIngestStats {
    /// Rows presented to the composite ingest loop.
    pub(crate) rows: usize,
    /// L2 hash-table probes issued (adjacent identical rows reuse the previous probe).
    pub(crate) probes: usize,
    /// Key hashes actually evaluated (adjacent identical rows reuse the previous hash).
    pub(crate) hashes: usize,
    /// Owned composite arena records allocated (L2 miss inserts and scatter keys only).
    pub(crate) arena_records: usize,
}

impl std::ops::AddAssign for CompositeIngestStats {
    #[inline]
    fn add_assign(&mut self, rhs: Self) {
        self.rows += rhs.rows;
        self.probes += rhs.probes;
        self.hashes += rhs.hashes;
        self.arena_records += rhs.arena_records;
    }
}

/// Compiled per-aggregate L2 update operation for single-probe composite
/// ingestion without per-row [`AggKind`] or [`DataType`] branching.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FixedIngestOp {
    /// `COUNT(*)` at aggregate slot `agg_idx`.
    CountStar {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `COUNT(col)` at aggregate slot `agg_idx`.
    Count {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `SUM(signed)` at aggregate slot `agg_idx`.
    SumI64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `SUM(unsigned)` at aggregate slot `agg_idx`.
    SumU64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `SUM(float)` at aggregate slot `agg_idx`.
    SumF64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `AVG(col)` at aggregate slot `agg_idx`.
    Avg {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `MIN(signed)` at aggregate slot `agg_idx`.
    MinI64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `MAX(signed)` at aggregate slot `agg_idx`.
    MaxI64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `MIN(unsigned)` at aggregate slot `agg_idx`.
    MinU64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `MAX(unsigned)` at aggregate slot `agg_idx`.
    MaxU64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `MIN(float)` at aggregate slot `agg_idx`.
    MinF64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
    /// `MAX(float)` at aggregate slot `agg_idx`.
    MaxF64 {
        /// Index of this aggregate in the worker's `aggs` slice.
        agg_idx: usize,
    },
}

/// Updates a float `SUM` (`is_avg == false`) or `AVG` (`is_avg == true`)
/// accumulator slot with non-null value `v`.
#[inline]
fn update_f64_sum_or_avg(slot: &mut AccSlot, v: f64, is_avg: bool) {
    let prev = if slot.hi == 0 {
        0.0
    } else {
        f64::from_bits(slot.lo)
    };
    slot.lo = (prev + v).to_bits();
    slot.hi = if is_avg { slot.hi.wrapping_add(1) } else { 1 };
}

/// Updates a signed integer `MIN` (`is_min == true`) or `MAX` accumulator slot.
#[inline]
fn update_min_max_i64(slot: &mut AccSlot, v: i64, is_min: bool) {
    let replace = slot.hi == 0
        || if is_min {
            v < slot.lo.cast_signed()
        } else {
            v > slot.lo.cast_signed()
        };
    if replace {
        slot.lo = v.cast_unsigned();
        slot.hi = 1;
    }
}

/// Updates an unsigned integer `MIN` (`is_min == true`) or `MAX` accumulator slot.
#[inline]
fn update_min_max_u64(slot: &mut AccSlot, v: u64, is_min: bool) {
    let replace = slot.hi == 0 || if is_min { v < slot.lo } else { v > slot.lo };
    if replace {
        slot.lo = v;
        slot.hi = 1;
    }
}

/// Updates a floating-point `MIN` (`is_min == true`) or `MAX` accumulator slot
/// using IEEE total order.
#[inline]
fn update_min_max_f64(slot: &mut AccSlot, v: f64, is_min: bool) {
    let replace = slot.hi == 0 || {
        let ord = v.total_cmp(&f64::from_bits(slot.lo));
        if is_min { ord.is_lt() } else { ord.is_gt() }
    };
    if replace {
        slot.lo = v.to_bits();
        slot.hi = 1;
    }
}

impl FixedIngestOp {
    /// Applies this compiled operation for segment row `r` directly onto `group_accs`.
    ///
    /// # Panics
    ///
    /// Panics if `agg_idx >= group_accs.len()` or if `r` is out of bounds for
    /// the resolved scatter column referenced by `agg_idx`.
    #[inline]
    pub(crate) fn update_row(
        self,
        group_accs: &mut [AccSlot],
        resolved: ResolvedSegment<'_>,
        r: usize,
    ) {
        match self {
            Self::CountStar { agg_idx } => {
                group_accs[agg_idx].lo = group_accs[agg_idx].lo.wrapping_add(1);
            }
            Self::Count { agg_idx } => {
                if resolved.col_for_agg(agg_idx).is_some_and(|c| c.is_valid(r)) {
                    group_accs[agg_idx].lo = group_accs[agg_idx].lo.wrapping_add(1);
                }
            }
            Self::SumI64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_i64(r)) {
                    group_accs[agg_idx].lo = group_accs[agg_idx].lo.wrapping_add(v.cast_unsigned());
                    group_accs[agg_idx].hi = 1;
                }
            }
            Self::SumU64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_u64(r)) {
                    group_accs[agg_idx].lo = group_accs[agg_idx].lo.wrapping_add(v);
                    group_accs[agg_idx].hi = 1;
                }
            }
            Self::SumF64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_f64(r)) {
                    update_f64_sum_or_avg(&mut group_accs[agg_idx], v, false);
                }
            }
            Self::Avg { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_f64(r)) {
                    update_f64_sum_or_avg(&mut group_accs[agg_idx], v, true);
                }
            }
            Self::MinI64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_i64(r)) {
                    update_min_max_i64(&mut group_accs[agg_idx], v, true);
                }
            }
            Self::MaxI64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_i64(r)) {
                    update_min_max_i64(&mut group_accs[agg_idx], v, false);
                }
            }
            Self::MinU64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_u64(r)) {
                    update_min_max_u64(&mut group_accs[agg_idx], v, true);
                }
            }
            Self::MaxU64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_u64(r)) {
                    update_min_max_u64(&mut group_accs[agg_idx], v, false);
                }
            }
            Self::MinF64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_f64(r)) {
                    update_min_max_f64(&mut group_accs[agg_idx], v, true);
                }
            }
            Self::MaxF64 { agg_idx } => {
                if let Some(v) = resolved.col_for_agg(agg_idx).and_then(|c| c.get_f64(r)) {
                    update_min_max_f64(&mut group_accs[agg_idx], v, false);
                }
            }
        }
    }
}

/// Typed aggregate update layout selected once per execution for single-probe
/// composite L2 ingestion.
#[derive(Clone, Debug)]
pub(crate) enum FixedIngestPlan {
    /// Zero aggregates (`GROUP BY` / `DISTINCT` only).
    Empty,
    /// Single `COUNT(*)` updated inline in 1 register add per row.
    CountStar,
    /// Fixed-width numeric/count/avg aggregate suite updated inline per probed row.
    FixedOps(Box<[FixedIngestOp]>),
    /// Exact generic fallback for byte extremes (`MinBytes`/`MaxBytes`).
    Generic,
}

impl FixedIngestPlan {
    /// Selects the typed aggregate update layout once for `aggs`.
    #[must_use]
    pub(crate) fn select(aggs: &[AggKind]) -> Self {
        if aggs.is_empty() {
            return Self::Empty;
        }
        if aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar) {
            return Self::CountStar;
        }
        let mut ops = Vec::with_capacity(aggs.len());
        for (agg_idx, kind) in aggs.iter().enumerate() {
            let op = match kind {
                AggKind::CountStar => FixedIngestOp::CountStar { agg_idx },
                AggKind::Count { .. } => FixedIngestOp::Count { agg_idx },
                AggKind::Sum { output_type, .. } => match output_type {
                    DataType::Float32 | DataType::Float64 => FixedIngestOp::SumF64 { agg_idx },
                    DataType::UInt64 => FixedIngestOp::SumU64 { agg_idx },
                    _ => FixedIngestOp::SumI64 { agg_idx },
                },
                AggKind::Avg { .. } => FixedIngestOp::Avg { agg_idx },
                AggKind::Min { data_type, .. } => match data_type {
                    DataType::Float32 | DataType::Float64 => FixedIngestOp::MinF64 { agg_idx },
                    DataType::UInt64 => FixedIngestOp::MinU64 { agg_idx },
                    _ => FixedIngestOp::MinI64 { agg_idx },
                },
                AggKind::Max { data_type, .. } => match data_type {
                    DataType::Float32 | DataType::Float64 => FixedIngestOp::MaxF64 { agg_idx },
                    DataType::UInt64 => FixedIngestOp::MaxU64 { agg_idx },
                    _ => FixedIngestOp::MaxI64 { agg_idx },
                },
                AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => {
                    return Self::Generic;
                }
            };
            ops.push(op);
        }
        Self::FixedOps(ops.into_boxed_slice())
    }
}

/// Reusable scratch buffers for native `CASE WHEN <int_pred>` evaluation,
/// hoisted inside [`CompositeRows`] so steady-state segments perform zero
/// per-segment `Vec` allocations.
#[derive(Default)]
struct CasePredScratch {
    /// Stack of reusable RHS predicate byte buffers for nested `AND`/`OR` evaluation.
    rhs_stack: Vec<Vec<u8>>,
    /// Reusable `i64` values buffer for non-primitive signed predicate columns.
    i64_buf: Vec<i64>,
    /// Reusable `u64` values buffer for `UInt64` predicate columns.
    u64_buf: Vec<u64>,
    /// Reusable validity byte buffer (`0` = null, `1` = valid) for predicate columns.
    valid_buf: Vec<u8>,
    /// Live byte total of outer [`CompositeRows`] and popped RHS buffers
    /// retained during recursive predicate evaluation for pre-admission math.
    outer_bytes: usize,
}

impl CasePredScratch {
    /// Estimates heap bytes retained by all predicate scratch buffers,
    /// including the outer `rhs_stack` backing allocation.
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        let rhs_outer = self
            .rhs_stack
            .capacity()
            .saturating_mul(size_of::<Vec<u8>>());
        let rhs_inner: usize = self.rhs_stack.iter().map(Vec::capacity).sum();
        rhs_outer
            .saturating_add(rhs_inner)
            .saturating_add(self.i64_buf.capacity().saturating_mul(size_of::<i64>()))
            .saturating_add(self.u64_buf.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.valid_buf.capacity())
    }
}

/// Pre-admits the full replacement-overlap peak of `vec.reserve(add)` against
/// `res` before growing `vec`, returning `ResourcesExhausted` without mutating
/// `vec` if the query memory pool cannot admit the growth peak.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving the peak bytes
/// exceeds the memory pool budget.
fn pre_admit_vec_reserve<T>(
    vec: &mut Vec<T>,
    add: usize,
    res: &mut TrackedReservation,
    cur_total_bytes: usize,
) -> DataFusionResult<()> {
    let delta = vec_growth_bytes_for(vec, add);
    if delta == 0 {
        return Ok(());
    }
    let old_bytes = vec.capacity().saturating_mul(size_of::<T>());
    let peak = cur_total_bytes
        .saturating_add(old_bytes)
        .saturating_add(delta);
    res.try_grow_to(peak)?;
    vec.reserve(add);
    Ok(())
}

/// Reusable per-worker composite key input buffers hoisted across segments so
/// steady-state composite ingestion performs zero per-segment scratch `Vec`
/// allocations.
///
/// Owns its live [`TrackedReservation`] covering all retained buffer capacities
/// for the lifetime of the buffers. Fixed-width key words live in the caller's
/// `fixed_keys` buffer. No owned composite arena record exists until
/// [`Self::materialize`] is called for a row that must be stored.
#[derive(Default)]
pub(crate) struct CompositeRows {
    /// Number of rows populated for the current segment.
    len: usize,
    /// Per-string-column resolved handle rows, each of length `len`.
    cols: Vec<Vec<ResolvedHandleRow>>,
    /// Reusable `CASE` predicate byte buffer (`PRED_FALSE` / `PRED_TRUE` / `PRED_NULL`).
    pred_buf: Vec<u8>,
    /// Hoisted `CASE` predicate RHS and numeric scratch buffers.
    case_scratch: CasePredScratch,
    /// Live memory reservation tracking [`Self::allocated_bytes`] until drop.
    reservation: Option<TrackedReservation>,
}

impl CompositeRows {
    /// Estimates heap bytes currently retained by these reusable scratch buffers,
    /// including outer `cols` backing capacity and hoisted `CASE` predicate scratch.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let cols_outer = self
            .cols
            .capacity()
            .saturating_mul(size_of::<Vec<ResolvedHandleRow>>());
        let cols_inner: usize = self
            .cols
            .iter()
            .map(|c| c.capacity().saturating_mul(size_of::<ResolvedHandleRow>()))
            .sum();
        cols_outer
            .saturating_add(cols_inner)
            .saturating_add(self.pred_buf.capacity())
            .saturating_add(self.case_scratch.allocated_bytes())
    }
}

/// Probe identity of one composite row: fixed word, string-validity mask, and
/// semantic hash.
#[derive(Clone, Copy)]
pub(crate) struct CompositeProbe {
    /// Packed fixed-width key bits (`0` when the layout has no fixed header).
    fixed_word: u128,
    /// Bit `i` set when string column `i` is non-null.
    valid_mask: u64,
    /// Semantic 64-bit composite hash.
    hash: u64,
}

impl CompositeProbe {
    /// Returns the semantic hash of this row.
    #[inline]
    pub(crate) const fn hash(self) -> u64 {
        self.hash
    }

    /// Writes the fixed header and validity mask into `hdr`.
    ///
    /// # Panics
    ///
    /// Panics if `hdr.len() < layout.header_bytes()`, if `layout.fixed_bytes == 8`
    /// and `self.fixed_word > u128::from(u64::MAX)`, or if `layout.valid_bytes == 1`
    /// and `self.valid_mask > u64::from(u8::MAX)`.
    #[inline]
    fn write_header(self, layout: CompositeLayout, hdr: &mut [u8]) {
        if layout.fixed_bytes == 8 {
            let lo = u64::try_from(self.fixed_word).expect("64-bit fixed key fits in u64");
            hdr[0..8].copy_from_slice(&lo.to_le_bytes());
        } else if layout.fixed_bytes == 16 {
            hdr[0..16].copy_from_slice(&self.fixed_word.to_le_bytes());
        }
        if layout.valid_bytes == 1 {
            hdr[layout.fixed_bytes] =
                u8::try_from(self.valid_mask).expect("<=8 string cols fit in u8 mask");
        } else {
            hdr[layout.fixed_bytes..layout.fixed_bytes + 8]
                .copy_from_slice(&self.valid_mask.to_le_bytes());
        }
    }
}

impl CompositeRows {
    /// Returns the number of rows in this segment.
    #[inline]
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when row `r` has the same fixed word and string handles
    /// (and validity) as row `r - 1`, so its hash and probe result are reusable.
    ///
    /// # Panics
    ///
    /// Panics if `r > 0` and `r` is out of bounds for `fixed_keys` (when
    /// non-empty) or any string column in `self.cols`.
    #[inline]
    pub(crate) fn same_as_prev(&self, fixed_keys: &[u128], r: usize) -> bool {
        if r == 0 || (!fixed_keys.is_empty() && fixed_keys[r] != fixed_keys[r - 1]) {
            return false;
        }
        for col in &self.cols {
            let cur = col[r];
            let prev = col[r - 1];
            if cur.valid != prev.valid || (cur.valid && cur.handle != prev.handle) {
                return false;
            }
        }
        true
    }

    /// Computes the probe identity (fixed word, validity mask, semantic hash) of row `r`.
    ///
    /// # Panics
    ///
    /// Panics if `r` is out of bounds for `fixed_keys` (when non-empty) or any
    /// string column in `self.cols`.
    #[inline]
    pub(crate) fn probe_at(&self, fixed_keys: &[u128], r: usize) -> CompositeProbe {
        let fixed_word = if fixed_keys.is_empty() {
            0
        } else {
            fixed_keys[r]
        };
        let mut valid_mask: u64 = 0;
        let mut h = mix_u128(fixed_word);
        for (s_idx, col) in self.cols.iter().enumerate() {
            let entry = col[r];
            if entry.valid {
                valid_mask |= 1u64 << s_idx;
            }
            let rot = u32::try_from((s_idx * 17) & 63).expect("rotation fits in u32");
            h = mix_u64(h ^ entry.hash.rotate_left(rot));
        }
        h = mix_u64(h ^ valid_mask.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        CompositeProbe {
            fixed_word,
            valid_mask,
            hash: h,
        }
    }

    /// Returns `true` when the arena-backed record `stored` is exactly equal to
    /// row `r` (fixed bits, validity mask, and semantic byte equality of every
    /// non-null handle across dictionaries), without building a record for `r`.
    ///
    /// # Panics
    ///
    /// Panics if `stored` is shorter than `layout.record_bytes()`, if `r` is
    /// out of bounds for any string column in `self.cols`, or if
    /// [`CompositeProbe::write_header`] panics.
    #[inline]
    pub(crate) fn eq_stored(
        &self,
        layout: CompositeLayout,
        probe: CompositeProbe,
        r: usize,
        stored: GermanStr,
        store: &StrStore<'_>,
    ) -> bool {
        if !stored.is_composite_key() {
            return false;
        }
        let sb = store.resolve_out_of_line(stored);
        let header = layout.header_bytes();
        let mut hdr = [0u8; 24];
        probe.write_header(layout, &mut hdr[..header]);
        if sb[..header] != hdr[..header] {
            return false;
        }
        for (i, col) in self.cols.iter().enumerate() {
            if (probe.valid_mask >> i) & 1 == 0 {
                continue;
            }
            let off = header + i * 8;
            let mut hb = [0u8; 8];
            hb.copy_from_slice(&sb[off..off + 8]);
            if !store.eq_dict_handles(DictHandle::from_le_bytes(hb), col[r].handle) {
                return false;
            }
        }
        true
    }

    /// Allocates the owned arena record for row `r` and returns its hashed key.
    ///
    /// Called only when a probe misses and a new group must be stored, or when
    /// rows spill to partition scatter buffers.
    ///
    /// # Panics
    ///
    /// Panics if `layout.num_strs > 64` or if `r` is out of bounds for any
    /// string column in `self.cols`.
    #[inline]
    pub(crate) fn materialize(
        &self,
        layout: CompositeLayout,
        probe: CompositeProbe,
        r: usize,
        arena: &mut StrArena,
    ) -> HashedGermanStr {
        let mut rec = [0u8; MAX_COMPOSITE_RECORD_BYTES];
        probe.write_header(layout, &mut rec[..layout.header_bytes()]);
        for (s_idx, col) in self.cols.iter().enumerate() {
            let entry = col[r];
            let off = layout.header_bytes() + s_idx * 8;
            let handle = if entry.valid {
                entry.handle
            } else {
                DictHandle::ZERO
            };
            rec[off..off + 8].copy_from_slice(&handle.to_le_bytes());
        }
        // Semantic prefix4 depends ONLY on fixed bits and string nullability
        // (never on dictionary slot/code numbers or string hashes), guaranteeing
        // equal semantic keys always match prefix4 even under forced collisions.
        let valid_mix = probe.valid_mask.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let prefix_word = mix_u128(probe.fixed_word) ^ valid_mix;
        let p = prefix_word.to_le_bytes();
        let num_strs_u8 = u8::try_from(layout.num_strs).expect("composite str_cols bounded by 64");
        let gs = GermanStr::from_composite_bytes_in_arena(
            &rec[..layout.record_bytes()],
            layout.fixed_class,
            num_strs_u8,
            [p[0], p[1], p[2], p[3]],
            arena,
        );
        HashedGermanStr::new(gs, probe.hash)
    }

    /// Materializes keys for rows `start..len` into `out`, allocating one arena
    /// record per run of identical adjacent rows (used for partition scatter).
    ///
    /// Counts actual hash evaluations and arena records in `stats`.
    ///
    /// # Panics
    ///
    /// Panics if `self.len` exceeds the length of `fixed_keys` (when non-empty)
    /// or any string column in `self.cols`, or if [`Self::materialize`] panics.
    pub(crate) fn materialize_tail(
        &self,
        layout: CompositeLayout,
        fixed_keys: &[u128],
        start: usize,
        arena: &mut StrArena,
        stats: &mut CompositeIngestStats,
        out: &mut Vec<(HashedGermanStr, u64)>,
    ) {
        out.clear();
        out.reserve(self.len.saturating_sub(start));
        for r in start..self.len {
            if r > start && self.same_as_prev(fixed_keys, r) {
                let last = out[out.len() - 1];
                out.push(last);
                continue;
            }
            let probe = self.probe_at(fixed_keys, r);
            stats.hashes += 1;
            stats.arena_records += 1;
            let key = self.materialize(layout, probe, r, arena);
            out.push((key, probe.hash));
        }
    }
}

/// Resolves the fixed columns and every composite string column of `seg` into
/// reusable `out` handle buffers, packing fixed keys into `fixed_keys`, without
/// allocating any composite arena record or fresh per-segment scratch vectors.
///
/// Refreshes `scratch.local_dicts` whenever new dictionary slots are registered
/// so downstream L2/scatter probes can resolve every [`DictHandle`] lock-free.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if fixed-key packing, dictionary decoding,
/// scratch-buffer reservation, or slot/code bounds checking fails.
pub(crate) fn resolve_composite_rows(
    composite: &CompositeDictKeySchema,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    fixed_keys: &mut Vec<u128>,
    out: &mut CompositeRows,
) -> DataFusionResult<()> {
    let n = seg.len;
    if composite.fixed_schema.cols.is_empty() {
        fixed_keys.clear();
    } else {
        composite.fixed_schema.pack_segment_u128(
            seg,
            scratch.dict_cache,
            scratch.ctx,
            fixed_keys,
        )?;
    }

    let num_strs = composite.str_cols.len();
    let has_case = composite.str_cols.iter().any(|c| c.case_sel.is_some());
    let mut res = out.reservation.take().unwrap_or_else(|| {
        TrackedReservation::new(
            "VortexAggregateExec[composite_scratch]",
            scratch.shared_dicts.memory_pool(),
        )
    });

    let resolve_res: DataFusionResult<()> = (|| {
        if out.cols.len() < num_strs {
            let add = num_strs - out.cols.len();
            let cur_total = out.allocated_bytes();
            pre_admit_vec_reserve(&mut out.cols, add, &mut res, cur_total)?;
            out.cols.resize_with(num_strs, Vec::new);
            res.sync(out.allocated_bytes())?;
        } else if out.cols.len() > num_strs {
            out.cols.truncate(num_strs);
        }
        if has_case {
            out.pred_buf.clear();
            let cur_total = out.allocated_bytes();
            pre_admit_vec_reserve(&mut out.pred_buf, n, &mut res, cur_total)?;
            res.sync(out.allocated_bytes())?;
        }
        for (idx, str_col) in composite.str_cols.iter().enumerate() {
            out.cols[idx].clear();
            let cur_total = out.allocated_bytes();
            pre_admit_vec_reserve(&mut out.cols[idx], n, &mut res, cur_total)?;
            res.sync(out.allocated_bytes())?;
            out.resolve_str_col(idx, str_col, seg, scratch, &mut res)?;
            res.sync(out.allocated_bytes())?;
        }
        out.len = n;
        Ok(())
    })();
    // Always re-attach the live reservation so retained capacities stay
    // accounted for across segments and release cleanly on drop/OOM.
    let _ = res.sync_exact(out.allocated_bytes());
    out.reservation = Some(res);
    resolve_res?;

    // Ensure `scratch.local_dicts` sees every slot registered during this segment.
    let mut max_slot: Option<usize> = None;
    for col in &out.cols {
        for row in col {
            if row.valid {
                let s = row.handle.slot() as usize;
                max_slot = Some(max_slot.map_or(s, |m| m.max(s)));
            }
        }
    }
    if let Some(ms) = max_slot
        && scratch.local_dicts.len() <= ms
    {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }

    Ok(())
}

impl CompositeRows {
    /// Resolves one [`CompositeStrCol`] (direct column or native `CASE` handle
    /// selection) into `self.cols[col_idx]`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if predicate evaluation, dictionary
    /// decoding, constant registration, or memory reservation fails.
    fn resolve_str_col(
        &mut self,
        col_idx: usize,
        str_col: &CompositeStrCol,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        res: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        let n = seg.len;
        let Some(case_sel) = &str_col.case_sel else {
            return resolve_vortex_str_col_handles(
                &seg.columns[str_col.proj_col],
                n,
                scratch,
                &mut self.cols[col_idx],
            );
        };

        let other_bytes = self
            .allocated_bytes()
            .saturating_sub(self.case_scratch.allocated_bytes())
            .saturating_sub(self.pred_buf.capacity());
        self.case_scratch.eval_root_pred(
            &case_sel.pred,
            seg,
            scratch,
            res,
            other_bytes,
            &mut self.pred_buf,
        )?;
        let any_true = self.pred_buf.contains(&PRED_TRUE);
        let any_else = self.pred_buf.iter().any(|&v| v != PRED_TRUE);

        let else_row = if any_else {
            match &case_sel.else_bytes {
                Some(bytes) => {
                    let (handle, hash) = scratch.shared_dicts.register_constant(bytes)?;
                    ResolvedHandleRow {
                        valid: true,
                        handle,
                        hash,
                    }
                }
                None => ResolvedHandleRow::NULL,
            }
        } else {
            ResolvedHandleRow::NULL
        };

        let out = &mut self.cols[col_idx];
        if !any_true {
            // Every row took ELSE (false or NULL predicate): skip touching the THEN column entirely.
            out.clear();
            out.resize(n, else_row);
            return Ok(());
        }

        resolve_vortex_str_col_handles(&seg.columns[str_col.proj_col], n, scratch, out)?;
        if any_else {
            for (row, &p) in out.iter_mut().zip(self.pred_buf.iter()) {
                // SQL CASE WHEN semantics: both FALSE (0) and NULL (2) take ELSE.
                if p != PRED_TRUE {
                    *row = else_row;
                }
            }
        }
        Ok(())
    }
}

/// Resolves a compacted [`VortexColumn::Dict`] slice into per-row
/// [`ResolvedHandleRow`] entries using its unique-values dictionary and remap.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding, hash registration, or dictionary
/// code traversal fails.
fn resolve_compacted_dict_handles(
    codes: &DictCodes,
    codes_validity: &vortex::mask::Mask,
    comp: &CompactedDict,
    off: usize,
    n: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    let (slot, cached) = scratch
        .shared_dicts
        .get_or_decode_varbinview(&comp.unique_values, scratch.ctx)?;
    let hashes = scratch
        .shared_dicts
        .entry_hashes_for_decoded(slot, &cached)?;
    let hash_slice = hashes.as_slice();
    let remap = comp.remap.as_slice();
    if codes_validity.all_true() {
        visit_dict_codes(codes, off, n, scratch.ctx, |_, code| {
            let cid = remap[code];
            if cid == COMPACT_NULL_ID {
                out.push(ResolvedHandleRow::NULL);
            } else {
                out.push(ResolvedHandleRow {
                    valid: true,
                    handle: DictHandle::new(slot, cid),
                    hash: hash_slice[cid as usize],
                });
            }
        })?;
    } else {
        visit_dict_codes(codes, off, n, scratch.ctx, |r, code| {
            if codes_validity.value(off + r) {
                let cid = remap[code];
                if cid == COMPACT_NULL_ID {
                    out.push(ResolvedHandleRow::NULL);
                } else {
                    out.push(ResolvedHandleRow {
                        valid: true,
                        handle: DictHandle::new(slot, cid),
                        hash: hash_slice[cid as usize],
                    });
                }
            } else {
                out.push(ResolvedHandleRow::NULL);
            }
        })?;
    }
    Ok(())
}

/// Resolves an uncompacted [`VortexColumn::Dict`] slice into per-row
/// [`ResolvedHandleRow`] entries.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding, validity extraction, hash
/// registration, or dictionary code traversal fails.
fn resolve_uncompacted_dict_handles(
    codes: &DictCodes,
    codes_validity: &vortex::mask::Mask,
    values: &vortex::array::ArrayRef,
    off: usize,
    n: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    let (slot, cached) = scratch
        .shared_dicts
        .get_or_decode_varbinview(values, scratch.ctx)?;
    let val_validity = cached.validity_mask(scratch.ctx)?;
    let hashes = scratch
        .shared_dicts
        .entry_hashes_for_decoded(slot, &cached)?;
    let hash_slice = hashes.as_slice();
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = val_validity.all_true();
    if codes_all_valid && vals_all_valid {
        visit_dict_codes(codes, off, n, scratch.ctx, |_, code| {
            let code_u32 = u32::try_from(code).expect("dictionary code validated within u32");
            out.push(ResolvedHandleRow {
                valid: true,
                handle: DictHandle::new(slot, code_u32),
                hash: hash_slice[code],
            });
        })?;
    } else {
        visit_dict_codes(codes, off, n, scratch.ctx, |r, code| {
            let is_valid = (codes_all_valid || codes_validity.value(off + r))
                && (vals_all_valid || val_validity.value(code));
            if is_valid {
                let code_u32 = u32::try_from(code).expect("dictionary code validated within u32");
                out.push(ResolvedHandleRow {
                    valid: true,
                    handle: DictHandle::new(slot, code_u32),
                    hash: hash_slice[code],
                });
            } else {
                out.push(ResolvedHandleRow::NULL);
            }
        })?;
    }
    Ok(())
}

/// Resolves a [`VortexColumn::Constant`] string/binary scalar into `n`
/// identical [`ResolvedHandleRow`] entries.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if the scalar dtype is unsupported or
/// constant registration fails.
fn resolve_constant_str_handles(
    scalar: &vortex::scalar::Scalar,
    n: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    if scalar.is_null() {
        out.resize(n, ResolvedHandleRow::NULL);
        return Ok(());
    }
    let bytes: Vec<u8> = if let Ok(s) = scalar.as_utf8_opt().ok_or(()) {
        s.value().map(|b| b.as_bytes().to_vec()).unwrap_or_default()
    } else if let Ok(b) = scalar.as_binary_opt().ok_or(()) {
        b.value().map(|b| b.as_slice().to_vec()).unwrap_or_default()
    } else {
        return Err(DataFusionError::Execution(format!(
            "unsupported constant string/binary scalar in composite key: {:?}",
            scalar.dtype()
        )));
    };
    let (handle, hash) = scratch.shared_dicts.register_constant(&bytes)?;
    out.resize(
        n,
        ResolvedHandleRow {
            valid: true,
            handle,
            hash,
        },
    );
    Ok(())
}

/// Resolves any string/binary [`VortexColumn`] encoding (`Dict`, `Constant`,
/// `ArrowFallback`, `OnPair`, `RunEnd`) into per-row [`ResolvedHandleRow`]s.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding, dictionary registration, hash
/// buffer reservation, or slot/code bounds checking fails.
fn resolve_vortex_str_col_handles(
    col: &VortexColumn,
    n: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    out.clear();
    out.reserve(n);
    match col {
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } => {
            if let Some(comp) = compacted {
                resolve_compacted_dict_handles(
                    codes,
                    codes_validity,
                    comp,
                    *offset,
                    n,
                    scratch,
                    out,
                )
            } else {
                resolve_uncompacted_dict_handles(
                    codes,
                    codes_validity,
                    values,
                    *offset,
                    n,
                    scratch,
                    out,
                )
            }
        }
        VortexColumn::Constant { scalar, .. } => {
            resolve_constant_str_handles(scalar, n, scratch, out)
        }
        VortexColumn::OnPair { array, offset, len } => {
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let vbv = sliced
                .execute::<VarBinViewArray>(scratch.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            register_non_dict_varbinview(vbv, n, scratch, out)
        }
        VortexColumn::ArrowFallback { array, offset, len } => {
            let vbv = arrow_str_slice_to_varbinview(array.as_ref(), *offset, *len)?;
            register_non_dict_varbinview(vbv, n, scratch, out)
        }
        VortexColumn::RunEnd {
            source,
            source_offset,
            len,
            ..
        } => {
            let sliced = if *source_offset == 0 && *len == source.len() {
                source.clone()
            } else {
                source
                    .slice(*source_offset..*source_offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let vbv = sliced
                .execute::<VarBinViewArray>(scratch.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            register_non_dict_varbinview(vbv, n, scratch, out)
        }
        VortexColumn::Primitive { .. } | VortexColumn::PackedPrimitive { .. } => {
            Err(DataFusionError::Execution(
                "unexpected primitive column in composite string key slot".to_owned(),
            ))
        }
    }
}

/// Registers an owned non-dictionary [`VarBinViewArray`] segment slice in
/// `scratch.shared_dicts` and emits per-row [`ResolvedHandleRow`]s.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if registration, validity extraction, or
/// charged hash-buffer reservation fails.
fn register_non_dict_varbinview(
    vbv: VarBinViewArray,
    n: usize,
    scratch: &mut WorkerScratch<'_>,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    let cached = Arc::new(CachedDecodedVarBinView::new_uncached(vbv));
    let validity = cached.validity_mask(scratch.ctx)?;
    let slot = scratch
        .shared_dicts
        .register_owned_decoded(Arc::clone(&cached))?;
    let hashes = scratch
        .shared_dicts
        .entry_hashes_for_decoded(slot, &cached)?;
    let hash_slice = hashes.as_slice();
    let all_valid = validity.all_true();
    for (r, &h) in hash_slice.iter().enumerate().take(n) {
        if !all_valid && !validity.value(r) {
            out.push(ResolvedHandleRow::NULL);
        } else {
            let code = u32::try_from(r).expect("segment row fits in u32");
            out.push(ResolvedHandleRow {
                valid: true,
                handle: DictHandle::new(slot, code),
                hash: h,
            });
        }
    }
    Ok(())
}

/// Converts a sliced Arrow string/binary array into a [`VarBinViewArray`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` is not a supported
/// Arrow string or binary array type.
fn arrow_str_slice_to_varbinview(
    array: &dyn arrow::array::Array,
    offset: usize,
    len: usize,
) -> DataFusionResult<VarBinViewArray> {
    let end = offset + len;
    if let Some(a) = array.as_any().downcast_ref::<StringViewArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_str(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<StringArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_str(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<LargeStringArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_str(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<BinaryViewArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_bin(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<BinaryArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_bin(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
        return Ok(VarBinViewArray::from_iter_nullable_bin(
            (offset..end).map(|i| (!a.is_null(i)).then(|| a.value(i))),
        ));
    }
    Err(DataFusionError::Execution(format!(
        "unsupported ArrowFallback string/binary array type in composite key: {:?}",
        array.data_type()
    )))
}

/// Returns the maximum number of simultaneously live RHS buffers required to
/// evaluate `pred` (accounting for right-nested `AND`/`OR` chains).
#[must_use]
fn max_rhs_depth(pred: &CaseIntPred) -> usize {
    match pred {
        CaseIntPred::ColCmpI64 { .. } | CaseIntPred::ColCmpU64 { .. } => 0,
        CaseIntPred::Not(inner) => max_rhs_depth(inner),
        CaseIntPred::And(lhs, rhs) | CaseIntPred::Or(lhs, rhs) => {
            max_rhs_depth(lhs).max(1 + max_rhs_depth(rhs))
        }
    }
}

/// Combines two SQL three-valued logic predicate bytes with `AND`.
#[inline]
fn combine_pred_and(a: &mut u8, b: u8) {
    *a = if *a == PRED_FALSE || b == PRED_FALSE {
        PRED_FALSE
    } else if *a == PRED_TRUE && b == PRED_TRUE {
        PRED_TRUE
    } else {
        PRED_NULL
    };
}

/// Combines two SQL three-valued logic predicate bytes with `OR`.
#[inline]
fn combine_pred_or(a: &mut u8, b: u8) {
    *a = if *a == PRED_TRUE || b == PRED_TRUE {
        PRED_TRUE
    } else if *a == PRED_FALSE && b == PRED_FALSE {
        PRED_FALSE
    } else {
        PRED_NULL
    };
}

/// Evaluates `<slice> <op> <rhs>` into `out` with exact SQL `NULL` propagation.
#[inline]
fn eval_prim_slice_cmp_i64<T: Copy>(
    slice: &[T],
    validity: &vortex::mask::Mask,
    off: usize,
    op: IntCmpOp,
    rhs: i64,
    out: &mut Vec<u8>,
    to_i64: impl Fn(T) -> i64,
) {
    if validity.all_true() {
        for &v in slice {
            out.push(u8::from(op.eval_i64(to_i64(v), rhs)));
        }
    } else {
        for (r, &v) in slice.iter().enumerate() {
            if validity.value(off + r) {
                out.push(u8::from(op.eval_i64(to_i64(v), rhs)));
            } else {
                out.push(PRED_NULL);
            }
        }
    }
}

/// Attempts direct evaluation of `<col> <op> <rhs>` over a canonical primitive
/// integer slice without intermediate buffering; returns `true` if handled.
fn try_eval_prim_cmp_i64(
    col: &VortexColumn,
    n: usize,
    op: IntCmpOp,
    rhs: i64,
    out: &mut Vec<u8>,
) -> bool {
    let VortexColumn::Primitive {
        array,
        validity,
        offset,
        ..
    } = col
    else {
        return false;
    };
    let off = *offset;
    let end = off + n;
    match array.ptype() {
        PType::I8 => {
            let s = &array.as_slice::<i8>()[off..end];
            eval_prim_slice_cmp_i64(s, validity, off, op, rhs, out, i64::from);
        }
        PType::I16 => {
            let s = &array.as_slice::<i16>()[off..end];
            eval_prim_slice_cmp_i64(s, validity, off, op, rhs, out, i64::from);
        }
        PType::I32 => {
            let s = &array.as_slice::<i32>()[off..end];
            eval_prim_slice_cmp_i64(s, validity, off, op, rhs, out, i64::from);
        }
        PType::I64 => {
            let s = &array.as_slice::<i64>()[off..end];
            eval_prim_slice_cmp_i64(s, validity, off, op, rhs, out, |v| v);
        }
        PType::U8 => {
            let s = &array.as_slice::<u8>()[off..end];
            eval_prim_slice_cmp_i64(s, validity, off, op, rhs, out, i64::from);
        }
        PType::U16 => {
            let s = &array.as_slice::<u16>()[off..end];
            eval_prim_slice_cmp_i64(s, validity, off, op, rhs, out, i64::from);
        }
        PType::U32 => {
            let s = &array.as_slice::<u32>()[off..end];
            eval_prim_slice_cmp_i64(s, validity, off, op, rhs, out, i64::from);
        }
        _ => return false,
    }
    true
}

impl CasePredScratch {
    /// Pre-admits `rhs_stack` to `max_rhs_depth(pred)` and evaluates root
    /// `pred` over `seg` using exact SQL three-valued logic.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if memory reservation or resolving a
    /// predicate column fails.
    fn eval_root_pred(
        &mut self,
        pred: &CaseIntPred,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        res: &mut TrackedReservation,
        outer_bytes: usize,
        out: &mut Vec<u8>,
    ) -> DataFusionResult<()> {
        let depth = max_rhs_depth(pred);
        let need_slots = depth.saturating_sub(self.rhs_stack.len());
        if need_slots > 0 {
            let cur_stack_total = outer_bytes
                .saturating_add(out.capacity())
                .saturating_add(self.allocated_bytes());
            pre_admit_vec_reserve(&mut self.rhs_stack, need_slots, res, cur_stack_total)?;
        }
        self.outer_bytes = outer_bytes;
        let eval_res = self.eval_pred(pred, seg, scratch, res, out);
        self.outer_bytes = 0;
        eval_res
    }

    /// Evaluates `pred` over `seg` using exact SQL three-valued logic (`0` =
    /// false, `1` = true, `2` = `NULL`), reusing hoisted buffers in `self`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if memory reservation or resolving a
    /// predicate column fails.
    fn eval_pred(
        &mut self,
        pred: &CaseIntPred,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        res: &mut TrackedReservation,
        out: &mut Vec<u8>,
    ) -> DataFusionResult<()> {
        match pred {
            CaseIntPred::ColCmpI64 { proj_col, op, rhs } => {
                self.pre_admit_out(out, seg.len, res)?;
                let col = &seg.columns[*proj_col];
                if try_eval_prim_cmp_i64(col, seg.len, *op, *rhs, out) {
                    return Ok(());
                }
                let has_nulls = self.resolve_i64_col(col, seg.len, scratch, res, out.capacity())?;
                self.write_i64_cmp_out(has_nulls, *op, *rhs, out);
                Ok(())
            }
            CaseIntPred::ColCmpU64 { proj_col, op, rhs } => {
                self.pre_admit_out(out, seg.len, res)?;
                let col = &seg.columns[*proj_col];
                let has_nulls = self.resolve_u64_col(col, seg.len, scratch, res, out.capacity())?;
                self.write_u64_cmp_out(has_nulls, *op, *rhs, out);
                Ok(())
            }
            CaseIntPred::And(lhs, rhs) => {
                self.eval_pred(lhs, seg, scratch, res, out)?;
                self.eval_binary_combine(rhs, seg, scratch, res, out, combine_pred_and)
            }
            CaseIntPred::Or(lhs, rhs) => {
                self.eval_pred(lhs, seg, scratch, res, out)?;
                self.eval_binary_combine(rhs, seg, scratch, res, out, combine_pred_or)
            }
            CaseIntPred::Not(inner) => {
                self.eval_pred(inner, seg, scratch, res, out)?;
                for v in out.iter_mut() {
                    if *v != PRED_NULL {
                        *v = 1 - *v;
                    }
                }
                Ok(())
            }
        }
    }

    /// Evaluates `rhs` into a popped `rhs_stack` buffer and folds it into `out`
    /// with `combine`, always returning the buffer to `rhs_stack` on unwind.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reserving `rhs_buf` or evaluating `rhs`
    /// fails.
    fn eval_binary_combine(
        &mut self,
        rhs: &CaseIntPred,
        seg: &DecodedSegment,
        scratch: &mut WorkerScratch<'_>,
        res: &mut TrackedReservation,
        out: &mut Vec<u8>,
        combine: fn(&mut u8, u8),
    ) -> DataFusionResult<()> {
        let mut rhs_buf = self.rhs_stack.pop().unwrap_or_default();
        rhs_buf.clear();
        let prev_outer = self.outer_bytes;
        let cur_total = prev_outer
            .saturating_add(out.capacity())
            .saturating_add(self.allocated_bytes())
            .saturating_add(rhs_buf.capacity());
        let eval_res =
            pre_admit_vec_reserve(&mut rhs_buf, seg.len, res, cur_total).and_then(|()| {
                self.outer_bytes = prev_outer.saturating_add(out.capacity());
                let r = self.eval_pred(rhs, seg, scratch, res, &mut rhs_buf);
                self.outer_bytes = prev_outer;
                r
            });
        if eval_res.is_ok() {
            for (a, &b) in out.iter_mut().zip(rhs_buf.iter()) {
                combine(a, b);
            }
        }
        // `rhs_stack` was pre-admitted to `max_rhs_depth(pred)` up front.
        self.rhs_stack.push(rhs_buf);
        eval_res
    }

    /// Clears `out` and pre-admits capacity for `n` predicate bytes against `res`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving `out` fails.
    fn pre_admit_out(
        &self,
        out: &mut Vec<u8>,
        n: usize,
        res: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        out.clear();
        let cur_total = self
            .outer_bytes
            .saturating_add(out.capacity())
            .saturating_add(self.allocated_bytes());
        pre_admit_vec_reserve(out, n, res, cur_total)
    }

    /// Pre-admits `self.i64_buf` and `self.valid_buf` and resolves `col` into
    /// them, returning whether any null rows are present.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reserving scratch buffers or resolving
    /// `col` fails.
    fn resolve_i64_col(
        &mut self,
        col: &VortexColumn,
        n: usize,
        scratch: &mut WorkerScratch<'_>,
        res: &mut TrackedReservation,
        out_cap: usize,
    ) -> DataFusionResult<bool> {
        self.i64_buf.clear();
        self.valid_buf.clear();
        let cur_i64_total = self
            .outer_bytes
            .saturating_add(out_cap)
            .saturating_add(self.allocated_bytes());
        pre_admit_vec_reserve(&mut self.i64_buf, n, res, cur_i64_total)?;
        let cur_valid_total = self
            .outer_bytes
            .saturating_add(out_cap)
            .saturating_add(self.allocated_bytes());
        pre_admit_vec_reserve(&mut self.valid_buf, n, res, cur_valid_total)?;
        resolve_i64_segment(
            col,
            n,
            scratch.dict_cache,
            scratch.ctx,
            &mut self.i64_buf,
            &mut self.valid_buf,
        )
    }

    /// Compares resolved values in `self.i64_buf` against `rhs`, writing SQL
    /// three-valued results into `out`.
    fn write_i64_cmp_out(&self, has_nulls: bool, op: IntCmpOp, rhs: i64, out: &mut Vec<u8>) {
        if has_nulls {
            for (&v, &ok) in self.i64_buf.iter().zip(self.valid_buf.iter()) {
                if ok == 0 {
                    out.push(PRED_NULL);
                } else {
                    out.push(u8::from(op.eval_i64(v, rhs)));
                }
            }
        } else {
            for &v in &self.i64_buf {
                out.push(u8::from(op.eval_i64(v, rhs)));
            }
        }
    }

    /// Pre-admits `self.u64_buf` and `self.valid_buf` and resolves `col` into
    /// them, returning whether any null rows are present.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reserving scratch buffers or resolving
    /// `col` fails.
    fn resolve_u64_col(
        &mut self,
        col: &VortexColumn,
        n: usize,
        scratch: &mut WorkerScratch<'_>,
        res: &mut TrackedReservation,
        out_cap: usize,
    ) -> DataFusionResult<bool> {
        self.u64_buf.clear();
        self.valid_buf.clear();
        let cur_u64_total = self
            .outer_bytes
            .saturating_add(out_cap)
            .saturating_add(self.allocated_bytes());
        pre_admit_vec_reserve(&mut self.u64_buf, n, res, cur_u64_total)?;
        let cur_valid_total = self
            .outer_bytes
            .saturating_add(out_cap)
            .saturating_add(self.allocated_bytes());
        pre_admit_vec_reserve(&mut self.valid_buf, n, res, cur_valid_total)?;
        resolve_u64_segment(
            col,
            n,
            scratch.dict_cache,
            scratch.ctx,
            &mut self.u64_buf,
            &mut self.valid_buf,
        )
    }

    /// Compares resolved values in `self.u64_buf` against `rhs`, writing SQL
    /// three-valued results into `out`.
    fn write_u64_cmp_out(&self, has_nulls: bool, op: IntCmpOp, rhs: u64, out: &mut Vec<u8>) {
        if has_nulls {
            for (&v, &ok) in self.u64_buf.iter().zip(self.valid_buf.iter()) {
                if ok == 0 {
                    out.push(PRED_NULL);
                } else {
                    out.push(u8::from(op.eval_u64(v, rhs)));
                }
            }
        } else {
            for &v in &self.u64_buf {
                out.push(u8::from(op.eval_u64(v, rhs)));
            }
        }
    }
}

#[cfg(test)]
mod tests;
