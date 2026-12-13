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

use crate::oracle::memory::vec_growth_bytes_for;

use super::super::agg_state::{AccSlot, AggKind, ResolvedSegment};
use super::super::dict_eval::COMPACT_NULL_ID;
use super::super::german_str::{
    DictHandle, GermanStr, HashedGermanStr, STR_NULL_HASH, StrArena, StrStore, mix_u64, mix_u128,
};
use super::super::key_layout::{CaseIntPred, CompositeDictKeySchema, CompositeStrCol, IntCmpOp};
use super::super::memory::TrackedReservation;
use super::super::vector::{
    DecodedSegment, VortexColumn, WorkerScratch, resolve_i64_segment, resolve_u64_segment,
    visit_dict_codes,
};
use crate::storage::CachedDecodedVarBinView;

/// Maximum composite arena record byte size (`16 B fixed + 8 B mask + 64 * 8 B handles`).
const MAX_COMPOSITE_RECORD_BYTES: usize = 16 + 8 + 64 * 8;

/// SQL three-valued logic encoding for [`eval_case_int_pred`].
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
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && col.is_valid(r)
                {
                    group_accs[agg_idx].lo = group_accs[agg_idx].lo.wrapping_add(1);
                }
            }
            Self::SumI64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_i64(r)
                {
                    group_accs[agg_idx].lo = group_accs[agg_idx].lo.wrapping_add(v.cast_unsigned());
                    group_accs[agg_idx].hi = 1;
                }
            }
            Self::SumU64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_u64(r)
                {
                    group_accs[agg_idx].lo = group_accs[agg_idx].lo.wrapping_add(v);
                    group_accs[agg_idx].hi = 1;
                }
            }
            Self::SumF64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_f64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    let prev = if slot.hi == 0 {
                        0.0
                    } else {
                        f64::from_bits(slot.lo)
                    };
                    slot.lo = (prev + v).to_bits();
                    slot.hi = 1;
                }
            }
            Self::Avg { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_f64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    let prev = if slot.hi == 0 {
                        0.0
                    } else {
                        f64::from_bits(slot.lo)
                    };
                    slot.lo = (prev + v).to_bits();
                    slot.hi = slot.hi.wrapping_add(1);
                }
            }
            Self::MinI64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_i64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    if slot.hi == 0 || v < slot.lo.cast_signed() {
                        slot.lo = v.cast_unsigned();
                        slot.hi = 1;
                    }
                }
            }
            Self::MaxI64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_i64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    if slot.hi == 0 || v > slot.lo.cast_signed() {
                        slot.lo = v.cast_unsigned();
                        slot.hi = 1;
                    }
                }
            }
            Self::MinU64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_u64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    if slot.hi == 0 || v < slot.lo {
                        slot.lo = v;
                        slot.hi = 1;
                    }
                }
            }
            Self::MaxU64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_u64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    if slot.hi == 0 || v > slot.lo {
                        slot.lo = v;
                        slot.hi = 1;
                    }
                }
            }
            Self::MinF64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_f64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    if slot.hi == 0 || v.total_cmp(&f64::from_bits(slot.lo)).is_lt() {
                        slot.lo = v.to_bits();
                        slot.hi = 1;
                    }
                }
            }
            Self::MaxF64 { agg_idx } => {
                if let Some(col) = resolved.col_for_agg(agg_idx)
                    && let Some(v) = col.get_f64(r)
                {
                    let slot = &mut group_accs[agg_idx];
                    if slot.hi == 0 || v.total_cmp(&f64::from_bits(slot.lo)).is_gt() {
                        slot.lo = v.to_bits();
                        slot.hi = 1;
                    }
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
            let other_bytes = out
                .allocated_bytes()
                .saturating_sub(out.case_scratch.allocated_bytes())
                .saturating_sub(out.pred_buf.capacity());
            resolve_composite_str_col(
                str_col,
                seg,
                scratch,
                &mut res,
                other_bytes,
                &mut out.pred_buf,
                &mut out.case_scratch,
                &mut out.cols[idx],
            )?;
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

/// Resolves one [`CompositeStrCol`] (direct column or native `CASE` handle
/// selection) into per-row [`ResolvedHandleRow`] entries.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if predicate evaluation, dictionary decoding,
/// constant registration, or memory reservation fails.
#[allow(
    clippy::too_many_arguments,
    reason = "resolving one composite string column threads the column spec, segment, worker scratch, live reservation, hoisted CASE scratch, and output handle buffer"
)]
fn resolve_composite_str_col(
    str_col: &CompositeStrCol,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    res: &mut TrackedReservation,
    other_bytes: usize,
    pred_buf: &mut Vec<u8>,
    case_scratch: &mut CasePredScratch,
    out: &mut Vec<ResolvedHandleRow>,
) -> DataFusionResult<()> {
    let n = seg.len;
    let Some(case_sel) = &str_col.case_sel else {
        return resolve_vortex_str_col_handles(&seg.columns[str_col.proj_col], n, scratch, out);
    };

    let depth = max_rhs_depth(&case_sel.pred);
    let need_slots = depth.saturating_sub(case_scratch.rhs_stack.len());
    if need_slots > 0 {
        let cur_stack_total = other_bytes
            .saturating_add(pred_buf.capacity())
            .saturating_add(case_scratch.allocated_bytes());
        pre_admit_vec_reserve(
            &mut case_scratch.rhs_stack,
            need_slots,
            res,
            cur_stack_total,
        )?;
    }

    eval_case_int_pred(
        &case_sel.pred,
        seg,
        scratch,
        res,
        other_bytes,
        case_scratch,
        pred_buf,
    )?;
    let any_true = pred_buf.contains(&PRED_TRUE);
    let any_else = pred_buf.iter().any(|&v| v != PRED_TRUE);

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

    if !any_true {
        // Every row took ELSE (false or NULL predicate): skip touching the THEN column entirely.
        out.clear();
        out.resize(n, else_row);
        return Ok(());
    }

    resolve_vortex_str_col_handles(&seg.columns[str_col.proj_col], n, scratch, out)?;
    if any_else {
        for (row, &p) in out.iter_mut().zip(pred_buf.iter()) {
            // SQL CASE WHEN semantics: both FALSE (0) and NULL (2) take ELSE.
            if p != PRED_TRUE {
                *row = else_row;
            }
        }
    }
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
            let off = *offset;
            if let Some(comp) = compacted {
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
                return Ok(());
            }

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
                    let code_u32 =
                        u32::try_from(code).expect("dictionary code validated within u32");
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
                        let code_u32 =
                            u32::try_from(code).expect("dictionary code validated within u32");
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
        VortexColumn::Constant { scalar, .. } => {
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

/// Evaluates `pred` over `seg` using exact SQL three-valued logic (`0` = false,
/// `1` = true, `2` = `NULL`), reusing hoisted scratch buffers in `case_scratch`
/// with live memory pre-admission through `res`.
///
/// Callers must pre-admit `case_scratch.rhs_stack` to at least
/// `max_rhs_depth(pred)` slots before recursing so unwinding never reallocates.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if memory reservation or resolving a predicate
/// column fails.
fn eval_case_int_pred(
    pred: &CaseIntPred,
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
    res: &mut TrackedReservation,
    other_bytes: usize,
    case_scratch: &mut CasePredScratch,
    out: &mut Vec<u8>,
) -> DataFusionResult<()> {
    match pred {
        CaseIntPred::ColCmpI64 { proj_col, op, rhs } => eval_col_cmp_i64(
            &seg.columns[*proj_col],
            seg.len,
            *op,
            *rhs,
            scratch,
            res,
            other_bytes,
            case_scratch,
            out,
        ),
        CaseIntPred::ColCmpU64 { proj_col, op, rhs } => eval_col_cmp_u64(
            &seg.columns[*proj_col],
            seg.len,
            *op,
            *rhs,
            scratch,
            res,
            other_bytes,
            case_scratch,
            out,
        ),
        CaseIntPred::And(lhs, rhs) => {
            eval_case_int_pred(lhs, seg, scratch, res, other_bytes, case_scratch, out)?;
            let mut rhs_buf = case_scratch.rhs_stack.pop().unwrap_or_default();
            rhs_buf.clear();
            let cur_total = other_bytes
                .saturating_add(out.capacity())
                .saturating_add(case_scratch.allocated_bytes())
                .saturating_add(rhs_buf.capacity());
            let eval_res =
                pre_admit_vec_reserve(&mut rhs_buf, seg.len, res, cur_total).and_then(|()| {
                    eval_case_int_pred(
                        rhs,
                        seg,
                        scratch,
                        res,
                        other_bytes.saturating_add(out.capacity()),
                        case_scratch,
                        &mut rhs_buf,
                    )
                });
            if eval_res.is_ok() {
                for (a, &b) in out.iter_mut().zip(rhs_buf.iter()) {
                    *a = if *a == PRED_FALSE || b == PRED_FALSE {
                        PRED_FALSE
                    } else if *a == PRED_TRUE && b == PRED_TRUE {
                        PRED_TRUE
                    } else {
                        PRED_NULL
                    };
                }
            }
            // `rhs_stack` was pre-admitted to `max_rhs_depth(pred)` up front.
            case_scratch.rhs_stack.push(rhs_buf);
            eval_res
        }
        CaseIntPred::Or(lhs, rhs) => {
            eval_case_int_pred(lhs, seg, scratch, res, other_bytes, case_scratch, out)?;
            let mut rhs_buf = case_scratch.rhs_stack.pop().unwrap_or_default();
            rhs_buf.clear();
            let cur_total = other_bytes
                .saturating_add(out.capacity())
                .saturating_add(case_scratch.allocated_bytes())
                .saturating_add(rhs_buf.capacity());
            let eval_res =
                pre_admit_vec_reserve(&mut rhs_buf, seg.len, res, cur_total).and_then(|()| {
                    eval_case_int_pred(
                        rhs,
                        seg,
                        scratch,
                        res,
                        other_bytes.saturating_add(out.capacity()),
                        case_scratch,
                        &mut rhs_buf,
                    )
                });
            if eval_res.is_ok() {
                for (a, &b) in out.iter_mut().zip(rhs_buf.iter()) {
                    *a = if *a == PRED_TRUE || b == PRED_TRUE {
                        PRED_TRUE
                    } else if *a == PRED_FALSE && b == PRED_FALSE {
                        PRED_FALSE
                    } else {
                        PRED_NULL
                    };
                }
            }
            // `rhs_stack` was pre-admitted to `max_rhs_depth(pred)` up front.
            case_scratch.rhs_stack.push(rhs_buf);
            eval_res
        }
        CaseIntPred::Not(inner) => {
            eval_case_int_pred(inner, seg, scratch, res, other_bytes, case_scratch, out)?;
            for v in out.iter_mut() {
                if *v != PRED_NULL {
                    *v = 1 - *v;
                }
            }
            Ok(())
        }
    }
}

/// Evaluates `<col> <op> <rhs>` for signed/narrow integer columns with exact
/// SQL `NULL` propagation, reusing hoisted `case_scratch` buffers.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reserving scratch buffers or resolving
/// a non-primitive column fails.
#[allow(
    clippy::too_many_arguments,
    reason = "predicate column evaluation threads column, length, comparator, worker scratch, live reservation, hoisted buffers, and output"
)]
fn eval_col_cmp_i64(
    col: &VortexColumn,
    n: usize,
    op: IntCmpOp,
    rhs: i64,
    scratch: &mut WorkerScratch<'_>,
    res: &mut TrackedReservation,
    other_bytes: usize,
    case_scratch: &mut CasePredScratch,
    out: &mut Vec<u8>,
) -> DataFusionResult<()> {
    out.clear();
    let cur_total = other_bytes
        .saturating_add(out.capacity())
        .saturating_add(case_scratch.allocated_bytes());
    pre_admit_vec_reserve(out, n, res, cur_total)?;
    if let VortexColumn::Primitive {
        array,
        validity,
        offset,
        ..
    } = col
    {
        let off = *offset;
        let end = off + n;
        let all_valid = validity.all_true();
        macro_rules! cmp_prim {
            ($slice:expr, $conv:expr) => {{
                if all_valid {
                    for &v in $slice {
                        out.push(u8::from(op.eval_i64(($conv)(v), rhs)));
                    }
                } else {
                    for (r, &v) in $slice.iter().enumerate() {
                        if !validity.value(off + r) {
                            out.push(PRED_NULL);
                        } else {
                            out.push(u8::from(op.eval_i64(($conv)(v), rhs)));
                        }
                    }
                }
                return Ok(());
            }};
        }
        match array.ptype() {
            PType::I8 => cmp_prim!(&array.as_slice::<i8>()[off..end], i64::from),
            PType::I16 => cmp_prim!(&array.as_slice::<i16>()[off..end], i64::from),
            PType::I32 => cmp_prim!(&array.as_slice::<i32>()[off..end], i64::from),
            PType::I64 => cmp_prim!(&array.as_slice::<i64>()[off..end], |v: i64| v),
            PType::U8 => cmp_prim!(&array.as_slice::<u8>()[off..end], i64::from),
            PType::U16 => cmp_prim!(&array.as_slice::<u16>()[off..end], i64::from),
            PType::U32 => cmp_prim!(&array.as_slice::<u32>()[off..end], i64::from),
            _ => {}
        }
    }
    case_scratch.i64_buf.clear();
    case_scratch.valid_buf.clear();
    let cur_i64_total = other_bytes
        .saturating_add(out.capacity())
        .saturating_add(case_scratch.allocated_bytes());
    pre_admit_vec_reserve(&mut case_scratch.i64_buf, n, res, cur_i64_total)?;
    let cur_valid_total = other_bytes
        .saturating_add(out.capacity())
        .saturating_add(case_scratch.allocated_bytes());
    pre_admit_vec_reserve(&mut case_scratch.valid_buf, n, res, cur_valid_total)?;
    let has_nulls = resolve_i64_segment(
        col,
        n,
        scratch.dict_cache,
        scratch.ctx,
        &mut case_scratch.i64_buf,
        &mut case_scratch.valid_buf,
    )?;
    if has_nulls {
        for (&v, &ok) in case_scratch
            .i64_buf
            .iter()
            .zip(case_scratch.valid_buf.iter())
        {
            if ok == 0 {
                out.push(PRED_NULL);
            } else {
                out.push(u8::from(op.eval_i64(v, rhs)));
            }
        }
    } else {
        for &v in &case_scratch.i64_buf {
            out.push(u8::from(op.eval_i64(v, rhs)));
        }
    }
    Ok(())
}

/// Evaluates `<col> <op> <rhs>` for `UInt64` columns with exact SQL `NULL`
/// propagation, reusing hoisted `case_scratch` buffers.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reserving scratch buffers or resolving
/// the column fails.
#[allow(
    clippy::too_many_arguments,
    reason = "predicate column evaluation threads column, length, comparator, worker scratch, live reservation, hoisted buffers, and output"
)]
fn eval_col_cmp_u64(
    col: &VortexColumn,
    n: usize,
    op: IntCmpOp,
    rhs: u64,
    scratch: &mut WorkerScratch<'_>,
    res: &mut TrackedReservation,
    other_bytes: usize,
    case_scratch: &mut CasePredScratch,
    out: &mut Vec<u8>,
) -> DataFusionResult<()> {
    out.clear();
    let cur_total = other_bytes
        .saturating_add(out.capacity())
        .saturating_add(case_scratch.allocated_bytes());
    pre_admit_vec_reserve(out, n, res, cur_total)?;
    case_scratch.u64_buf.clear();
    case_scratch.valid_buf.clear();
    let cur_u64_total = other_bytes
        .saturating_add(out.capacity())
        .saturating_add(case_scratch.allocated_bytes());
    pre_admit_vec_reserve(&mut case_scratch.u64_buf, n, res, cur_u64_total)?;
    let cur_valid_total = other_bytes
        .saturating_add(out.capacity())
        .saturating_add(case_scratch.allocated_bytes());
    pre_admit_vec_reserve(&mut case_scratch.valid_buf, n, res, cur_valid_total)?;
    let has_nulls = resolve_u64_segment(
        col,
        n,
        scratch.dict_cache,
        scratch.ctx,
        &mut case_scratch.u64_buf,
        &mut case_scratch.valid_buf,
    )?;
    if has_nulls {
        for (&v, &ok) in case_scratch
            .u64_buf
            .iter()
            .zip(case_scratch.valid_buf.iter())
        {
            if ok == 0 {
                out.push(PRED_NULL);
            } else {
                out.push(u8::from(op.eval_u64(v, rhs)));
            }
        }
    } else {
        for &v in &case_scratch.u64_buf {
            out.push(u8::from(op.eval_u64(v, rhs)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use arrow::array::{Int32Array, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::physical_plan::collect;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    use super::super::super::agg_state::{
        AccSlot, AggKind, AggregateOutputMode, ResolvedScatterCol, ResolvedSegment, ScatterSpec,
    };
    use super::super::super::fuse_vortex_plans;
    use super::super::super::german_str::{
        BYTE_HASHER_SEED, DictHandle, GermanStr, HashedGermanStr, SharedBorrowedDictRegistry,
        StrArena, StrStore,
    };
    use super::super::super::memory::{IngestReservationPool, TrackedReservation};
    use super::super::super::merge::{MergeContext, MergeTable};
    use super::super::super::tests::setup_vortex_table;
    use super::super::SegmentWorkBufs;
    use super::super::worker::WorkerKeyState;
    use super::{
        CasePredScratch, CompositeIngestStats, CompositeLayout, CompositeRows, FixedIngestPlan,
        ResolvedHandleRow,
    };
    use crate::storage::CachedDecodedVarBinView;

    /// Rows streamed through the single-probe composite ingest loop.
    const STREAM_ROWS: u64 = 100_000_000;
    /// Rows per streamed segment.
    const BATCH_ROWS: usize = 65_536;
    /// Semantic hosts (string column 0).
    const HOSTS: usize = 61;
    /// Distinct `(host, path)` group ids drawn by the generator.
    const GROUPS: usize = 8_192;
    /// Distinct path strings (string column 1).
    const PATHS: usize = GROUPS.div_ceil(HOSTS);
    /// Number of distinct fixed-key words.
    const FIXED: usize = 5;

    /// SplitMix64 finalizer used to derive deterministic run structure.
    fn splitmix(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    /// One registered dictionary: its slot and per-code semantic hashes.
    struct TestDict {
        /// Shared dictionary slot assigned by [`SharedBorrowedDictRegistry`].
        slot: u32,
        /// Per-code 64-bit semantic hashes matching `slot`'s entries.
        hashes: Vec<u64>,
    }

    impl TestDict {
        /// Returns the non-null [`ResolvedHandleRow`] for dictionary `code`.
        ///
        /// # Panics
        ///
        /// Panics if `code` exceeds `u32::MAX` or is out of bounds for [`Self::hashes`].
        fn row(&self, code: usize) -> ResolvedHandleRow {
            ResolvedHandleRow {
                valid: true,
                handle: DictHandle::new(self.slot, u32::try_from(code).expect("code")),
                hash: self.hashes[code],
            }
        }
    }

    /// Registers `values` as a decoded dictionary in `reg` and returns its
    /// [`TestDict`] handle metadata.
    ///
    /// # Panics
    ///
    /// Panics if dictionary registration or hash computation fails.
    fn register_dict(reg: &SharedBorrowedDictRegistry, values: &[String]) -> TestDict {
        let src = VarBinViewArray::from_iter_str(values.iter().map(String::as_str)).into_array();
        let cached = Arc::new(CachedDecodedVarBinView::new_uncached(
            VarBinViewArray::from_iter_str(values.iter().map(String::as_str)),
        ));
        let (slot, decoded) = reg.register(&src, &cached).expect("register dict");
        let hashes = reg
            .entry_hashes_for_decoded(slot, &decoded)
            .expect("entry hashes")
            .as_slice()
            .to_vec();
        TestDict { slot, hashes }
    }

    /// Canonical semantic group id of `(fixed, host, path)`; a `NULL` path
    /// collapses all paths of one `(fixed, host)` pair.
    fn canon(fixed: usize, host: usize, path: Option<usize>) -> usize {
        match path {
            Some(p) => p * HOSTS + host,
            None => PATHS * HOSTS + fixed * HOSTS + host,
        }
    }

    /// Total canonical group slot count across non-null and `NULL`-path groups.
    const CANON_SLOTS: usize = PATHS * HOSTS + FIXED * HOSTS;

    /// Deterministic skewed run generator over multi-dictionary composite rows.
    ///
    /// Each run repeats one semantic group under one of four handle encodings
    /// (two dictionaries per string column with differing code assignments and
    /// duplicate entries), so equal semantic keys arrive under different handles.
    struct RunGen {
        /// Monotonic PRNG block counter.
        block: u64,
        /// Remaining repetitions of the current run.
        remaining: u32,
        /// Current fixed-key word.
        fixed: u64,
        /// Current host handle row (string column 0).
        h0: ResolvedHandleRow,
        /// Current path handle row (string column 1, nullable).
        h1: ResolvedHandleRow,
        /// Canonical group id of the current run.
        canon: usize,
    }

    impl RunGen {
        /// Creates a fresh deterministic [`RunGen`] starting at block `0`.
        fn new() -> Self {
            Self {
                block: 0,
                remaining: 0,
                fixed: 0,
                h0: ResolvedHandleRow::NULL,
                h1: ResolvedHandleRow::NULL,
                canon: 0,
            }
        }

        /// Starts a new deterministic run with skewed group selection and
        /// alternating dictionary encodings.
        ///
        /// # Panics
        ///
        /// Panics if derived indices overflow `u32`/`usize`.
        fn start_run(&mut self, hosts: &[TestDict; 2], paths: &[TestDict; 2]) {
            let x = splitmix(self.block);
            self.block += 1;
            self.remaining = 1 + u32::try_from(x % 12).expect("run");
            let u = x >> 32;
            let skew = (u * u) >> 32;
            let g = usize::try_from((skew * GROUPS as u64) >> 32).expect("group");
            let host = g % HOSTS;
            let path = g / HOSTS;
            let fixed = g % FIXED;
            let enc = splitmix(self.block ^ 0x55);
            // Host: dictionary A holds duplicate entries at `host` and `host + HOSTS`;
            // dictionary B holds hosts in reverse order.
            self.h0 = if enc & 1 == 0 {
                hosts[0].row(host + HOSTS * usize::from(enc & 4 != 0))
            } else {
                hosts[1].row(HOSTS - 1 - host)
            };
            let null_path = g % 97 == 0;
            self.h1 = if null_path {
                ResolvedHandleRow::NULL
            } else if enc & 2 == 0 {
                paths[0].row(path)
            } else {
                paths[1].row(PATHS - 1 - path)
            };
            self.fixed = fixed as u64;
            self.canon = canon(fixed, host, (!null_path).then_some(path));
        }

        /// Advances the generator by one row, starting a new run when `remaining == 0`.
        ///
        /// # Panics
        ///
        /// Panics if [`Self::start_run`] panics on index conversion.
        fn next(&mut self, hosts: &[TestDict; 2], paths: &[TestDict; 2]) {
            if self.remaining == 0 {
                self.start_run(hosts, paths);
            }
            self.remaining -= 1;
        }
    }

    /// Decodes a stored composite record back to its canonical group id.
    ///
    /// # Panics
    ///
    /// Panics if `key` is malformed, non-UTF-8, or missing expected `"host-"`/`"path-"` prefixes.
    fn decode_canon(store: &StrStore<'_>, key: GermanStr) -> usize {
        let rec = store.resolve_out_of_line(key);
        let fixed = usize::try_from(u64::from_le_bytes(rec[0..8].try_into().expect("fixed")))
            .expect("fixed");
        let mask = rec[8];
        let handle = |i: usize| {
            let off = 9 + i * 8;
            DictHandle::from_le_bytes(rec[off..off + 8].try_into().expect("handle"))
        };
        let parse = |bytes: &[u8], prefix: &str| {
            std::str::from_utf8(bytes)
                .expect("utf8")
                .strip_prefix(prefix)
                .expect("prefix")
                .parse::<usize>()
                .expect("number")
        };
        assert_eq!(mask & 1, 1, "host column is never NULL");
        let host = parse(store.dict_handle_bytes(handle(0)), "host-");
        let path = (mask & 2 != 0).then(|| parse(store.dict_handle_bytes(handle(1)), "path-"));
        canon(fixed, host, path)
    }

    /// Streams `STREAM_ROWS` multi-dictionary composite rows through the
    /// worker's single-probe L2 ingest, then verifies exact COUNT/SUM/AVG,
    /// HAVING, and Top-K parity against a per-row reference and the probe,
    /// hash, and arena-record work budget.
    fn stream_single_probe_exact_merge() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 * 1024 * 1024));
        let reg = SharedBorrowedDictRegistry::new(&pool, false);
        let host_strs: Vec<String> = (0..HOSTS)
            .map(|h| format!("host-{h}"))
            .chain((0..HOSTS).map(|h| format!("host-{h}")))
            .collect();
        let host_rev: Vec<String> = (0..HOSTS).rev().map(|h| format!("host-{h}")).collect();
        let path_strs: Vec<String> = (0..PATHS).map(|p| format!("path-{p}")).collect();
        let path_rev: Vec<String> = (0..PATHS).rev().map(|p| format!("path-{p}")).collect();
        let hosts = [
            register_dict(&reg, &host_strs),
            register_dict(&reg, &host_rev),
        ];
        let paths = [
            register_dict(&reg, &path_strs),
            register_dict(&reg, &path_rev),
        ];
        let dicts = reg.snapshot();

        let aggs = [
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 0,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 0,
                input_type: DataType::Int64,
                input_nullable: false,
            },
        ];
        let spec = ScatterSpec::build(&aggs);
        let plan = FixedIngestPlan::select(&aggs);
        let mut worker =
            WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&pool))
                .with_l2_max_entries(CANON_SLOTS + 1);
        let layout = CompositeLayout {
            fixed_class: 1,
            fixed_bytes: 8,
            valid_bytes: 1,
            num_strs: 2,
        };
        let mut rows = CompositeRows {
            len: 0,
            cols: vec![
                Vec::with_capacity(BATCH_ROWS),
                Vec::with_capacity(BATCH_ROWS),
            ],
            pred_buf: Vec::new(),
            case_scratch: CasePredScratch::default(),
            reservation: None,
        };
        let mut fixed_keys: Vec<u128> = Vec::with_capacity(BATCH_ROWS);
        let mut vals: Vec<i64> = Vec::with_capacity(BATCH_ROWS);
        let mut arena = StrArena::new();
        let mut work = SegmentWorkBufs::default();
        let mut tail = Vec::new();
        let mut stats = CompositeIngestStats::default();

        let mut ref_count = vec![0u64; CANON_SLOTS];
        let mut ref_sum = vec![0i64; CANON_SLOTS];
        let mut expected_probes = 0usize;
        let mut generator = RunGen::new();
        let mut produced = 0u64;
        while produced < STREAM_ROWS {
            let n = usize::try_from((STREAM_ROWS - produced).min(BATCH_ROWS as u64)).expect("n");
            fixed_keys.clear();
            vals.clear();
            for c in &mut rows.cols {
                c.clear();
            }
            let mut prev: Option<(u64, DictHandle, DictHandle, bool, bool)> = None;
            for i in 0..n {
                generator.next(&hosts, &paths);
                let id = (
                    generator.fixed,
                    generator.h0.handle,
                    generator.h1.handle,
                    generator.h0.valid,
                    generator.h1.valid,
                );
                if prev != Some(id) {
                    expected_probes += 1;
                }
                prev = Some(id);
                let v = i64::try_from((produced + i as u64) % 1000).expect("v") - 500;
                fixed_keys.push(u128::from(generator.fixed));
                rows.cols[0].push(generator.h0);
                rows.cols[1].push(generator.h1);
                vals.push(v);
                ref_count[generator.canon] += 1;
                ref_sum[generator.canon] += v;
            }
            rows.len = n;
            let cols = [ResolvedScatterCol::I64 {
                vals: std::mem::take(&mut vals),
                valid: Vec::new(),
                has_nulls: false,
            }];
            let resolved = ResolvedSegment {
                cols: &cols,
                agg_to_col: &spec.agg_to_col,
            };
            worker.ingest_composite_segment(
                &rows,
                layout,
                &plan,
                &fixed_keys,
                resolved,
                &aggs,
                &dicts,
                &mut arena,
                &mut work,
                &mut tail,
                &mut stats,
            );
            let [ResolvedScatterCol::I64 { vals: v, .. }] = cols else {
                unreachable!("single i64 column")
            };
            vals = v;
            produced += n as u64;
        }

        // Work budget: one probe and one hash per run head, never per row.
        assert_eq!(stats.rows as u64, STREAM_ROWS);
        assert_eq!(
            stats.probes, expected_probes,
            "exactly one probe per run head"
        );
        assert_eq!(stats.hashes, stats.probes, "one hash evaluation per probe");
        assert!(
            stats.hashes < stats.rows / 2,
            "run-reused rows must not inflate hashes: {} vs {} rows",
            stats.hashes,
            stats.rows
        );
        assert!(!worker.is_scattered(), "admitted layout stays L2-resident");
        assert_eq!(
            worker.scattered_key_count(),
            0,
            "no raw aggregate replay rows"
        );

        let (keys, accs) = worker.l2_keys_and_accs();
        let distinct_seen = ref_count.iter().filter(|&&c| c > 0).count();
        assert_eq!(keys.len(), distinct_seen);
        assert_eq!(
            stats.arena_records, distinct_seen,
            "arena records only for L2 inserts; existing-key hits under other handles allocate none"
        );

        // Exact COUNT/SUM/AVG parity per canonical group.
        let store = StrStore::single(&dicts, arena.as_slice());
        let mut got_count = vec![0u64; CANON_SLOTS];
        let mut got_sum = vec![0i64; CANON_SLOTS];
        for (si, key) in keys.iter().enumerate() {
            let c = decode_canon(&store, key.str);
            let base = si * aggs.len();
            let count = accs[base].lo;
            let sum = i64::from_ne_bytes(accs[base + 1].lo.to_ne_bytes());
            let AccSlot {
                lo: avg_sum_bits,
                hi: avg_count,
            } = accs[base + 2];
            assert_eq!(got_count[c], 0, "canonical group {c} stored exactly once");
            got_count[c] = count;
            got_sum[c] = sum;
            assert_eq!(avg_count, count, "AVG count matches COUNT(*)");
            assert_eq!(
                f64::from_bits(avg_sum_bits),
                sum as f64,
                "AVG sum matches SUM"
            );
        }
        assert_eq!(got_count, ref_count);
        assert_eq!(got_sum, ref_sum);

        // HAVING COUNT(*) >= threshold and Top-K by (SUM desc, group asc).
        let having = |counts: &[u64]| -> BTreeSet<usize> {
            (0..CANON_SLOTS).filter(|&c| counts[c] >= 200_000).collect()
        };
        assert_eq!(having(&got_count), having(&ref_count));
        assert!(!having(&ref_count).is_empty(), "skew yields heavy hitters");
        let top_k = |counts: &[u64], sums: &[i64]| -> Vec<usize> {
            let mut ids: Vec<usize> = (0..CANON_SLOTS).filter(|&c| counts[c] > 0).collect();
            ids.sort_by(|&a, &b| sums[b].cmp(&sums[a]).then(a.cmp(&b)));
            ids.truncate(10);
            ids
        };
        assert_eq!(top_k(&got_count, &got_sum), top_k(&ref_count, &ref_sum));

        drop(worker);
        drop(rows);
        drop(dicts);
        drop(reg);
        assert_eq!(
            pool.reserved(),
            0,
            "success path releases every reservation"
        );
    }

    /// Forces L2 overflow so the tail bypasses L2 into partition scatter buffers
    /// carrying the evaluated hash, then merges every flushed and scattered
    /// partition through [`MergeTable`], asserting `generic_replay_rows() == 0`,
    /// exact merged COUNT/SUM/AVG parity, and zero leaked reservations.
    fn overflow_tail_and_fixed_layout_exact_merge() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let reg = SharedBorrowedDictRegistry::new(&pool, false);
        let host_strs: Vec<String> = (0..HOSTS).map(|h| format!("host-{h}")).collect();
        let path_strs: Vec<String> = (0..PATHS).map(|p| format!("path-{p}")).collect();
        let hosts = [
            register_dict(&reg, &host_strs),
            register_dict(&reg, &host_strs),
        ];
        let paths = [
            register_dict(&reg, &path_strs),
            register_dict(&reg, &path_strs),
        ];
        let dicts = reg.snapshot();
        let aggs = [
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 0,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 0,
                input_type: DataType::Int64,
                input_nullable: false,
            },
        ];
        let spec = ScatterSpec::build(&aggs);
        let plan = FixedIngestPlan::select(&aggs);
        let cap = 1_000usize;
        let mut worker =
            WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&pool))
                .with_l2_max_entries(cap);
        let layout = CompositeLayout {
            fixed_class: 1,
            fixed_bytes: 8,
            valid_bytes: 1,
            num_strs: 2,
        };
        let n = 20_000usize;
        let mut rows = CompositeRows {
            len: n,
            cols: vec![Vec::with_capacity(n), Vec::with_capacity(n)],
            pred_buf: Vec::new(),
            case_scratch: CasePredScratch::default(),
            reservation: None,
        };
        let mut fixed_keys = Vec::with_capacity(n);
        let mut ref_count = vec![0u64; CANON_SLOTS];
        let mut ref_sum = vec![0i64; CANON_SLOTS];
        for i in 0..n {
            let g = (i / 2) % GROUPS;
            let fixed = g % FIXED;
            let host = g % HOSTS;
            let path = g / HOSTS;
            fixed_keys.push(fixed as u128);
            rows.cols[0].push(hosts[(i / 2) % 2].row(host));
            rows.cols[1].push(paths[(i / 4) % 2].row(path));
            let c = canon(fixed, host, Some(path));
            ref_count[c] += 1;
            ref_sum[c] += i64::try_from(i).expect("i fits i64");
        }
        let cols = [ResolvedScatterCol::I64 {
            vals: (0..i64::try_from(n).expect("n fits i64")).collect(),
            valid: Vec::new(),
            has_nulls: false,
        }];
        let resolved = ResolvedSegment {
            cols: &cols,
            agg_to_col: &spec.agg_to_col,
        };
        let mut arena = StrArena::new();
        let mut work = SegmentWorkBufs::default();
        let mut tail = Vec::new();
        let mut stats = CompositeIngestStats::default();
        worker.ingest_composite_segment(
            &rows,
            layout,
            &plan,
            &fixed_keys,
            resolved,
            &aggs,
            &dicts,
            &mut arena,
            &mut work,
            &mut tail,
            &mut stats,
        );
        drop(work);
        assert!(worker.is_scattered(), "cap {cap} overflows into scatter");
        let (keys, _) = worker.l2_keys_and_accs();
        assert!(
            keys.is_empty(),
            "enter_scatter_mode flushes L2 into partition chunks"
        );
        for &(key, hash) in &tail {
            assert_eq!(key.hash, hash, "scatter key carries its evaluated hash");
        }
        assert!(stats.hashes < n, "adjacent duplicate rows reuse hashes");

        // Merge all flushed and scattered partitions through fixed-layout MergeTable.
        let finished = worker.finish(0, &aggs).expect("finish");
        let flushed_groups: usize = finished
            .flushed
            .iter()
            .flat_map(|v| v.iter())
            .map(|c| c.keys.len())
            .sum();
        assert_eq!(
            flushed_groups, cap,
            "L2 flushed exactly cap distinct groups"
        );
        let flushed_rows: u64 = finished
            .flushed
            .iter()
            .flat_map(|v| v.iter())
            .flat_map(|c| c.accs.chunks_exact(aggs.len()).map(|s| s[0].lo))
            .sum();
        let scattered_rows: u64 = finished
            .scattered
            .iter()
            .flat_map(|v| v.iter())
            .map(|p| p.keys.len() as u64)
            .sum();
        assert_eq!(
            flushed_rows + scattered_rows,
            n as u64,
            "every row is either L2-aggregated or scattered"
        );
        let store = StrStore::single(&dicts, arena.as_slice());
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let out_schema: SchemaRef = Arc::new(Schema::empty());
        let ingest_res = IngestReservationPool::default();
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 3,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &out_schema,
            ingest_res: &ingest_res,
        };
        let mut tracked = TrackedReservation::new("composite_merge_test", &pool);
        let mut table = MergeTable::<HashedGermanStr>::new(&aggs);
        for (flushed_vec, scattered_vec) in finished.flushed.into_iter().zip(finished.scattered) {
            table
                .merge_chunks(flushed_vec, scattered_vec, &ctx, &mut tracked, 0, false)
                .expect("fixed-layout merge");
        }
        assert_eq!(
            table.generic_replay_rows(),
            0,
            "admitted fixed-layout merge must perform 0 generic raw aggregate-column replay rows"
        );

        let mut unpacked = Vec::with_capacity(table.keys.len() * aggs.len());
        let mut row_scratch = Vec::with_capacity(aggs.len());
        let stride = table.word_layout.stride;
        for gi in 0..table.keys.len() {
            let gw = if stride > 0 {
                &table.acc_words[gi * stride..(gi + 1) * stride]
            } else {
                &[]
            };
            table.word_layout.unpack_group(gw, &aggs, &mut row_scratch);
            unpacked.extend_from_slice(&row_scratch);
        }
        let mut got_count = vec![0u64; CANON_SLOTS];
        let mut got_sum = vec![0i64; CANON_SLOTS];
        for (si, key) in table.keys.iter().enumerate() {
            let c = decode_canon(&store, key.str);
            let base = si * aggs.len();
            let count = unpacked[base].lo;
            let sum = unpacked[base + 1].lo.cast_signed();
            let avg = unpacked[base + 2];
            assert_eq!(got_count[c], 0, "group {c} merged exactly once");
            got_count[c] = count;
            got_sum[c] = sum;
            assert_eq!(avg.hi, count);
            assert_eq!(f64::from_bits(avg.lo), sum as f64);
        }
        assert_eq!(got_count, ref_count);
        assert_eq!(got_sum, ref_sum);

        drop(table);
        drop(tracked);
        drop(ingest_res);
        drop(rows);
        drop(dicts);
        drop(reg);
        assert_eq!(pool.reserved(), 0);
    }

    /// Forces two distinct composite keys to share an identical 64-bit hash and
    /// verifies both survive L2 probing with exact separate aggregates and zero
    /// arena-record allocations on subsequent hits.
    fn forced_hash_collision_preserves_distinct_groups() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let reg = SharedBorrowedDictRegistry::new(&pool, false);
        let d = register_dict(
            &reg,
            &[
                "host-0".to_owned(),
                "host-1".to_owned(),
                "path-0".to_owned(),
            ],
        );
        let dicts = reg.snapshot();
        let aggs = [
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 0,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: false,
            },
        ];
        let spec = ScatterSpec::build(&aggs);
        let plan = FixedIngestPlan::select(&aggs);
        let mut worker =
            WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&pool))
                .with_l2_max_entries(CANON_SLOTS + 1);
        let layout = CompositeLayout {
            fixed_class: 1,
            fixed_bytes: 8,
            valid_bytes: 1,
            num_strs: 2,
        };
        // Force identical hash for both distinct host strings!
        let mut h_a = d.row(0);
        let mut h_b = d.row(1);
        h_a.hash = 0xDEAD_BEEF_CAFE_BABEu64;
        h_b.hash = 0xDEAD_BEEF_CAFE_BABEu64;
        let p0 = d.row(2);
        let rows = CompositeRows {
            len: 4,
            cols: vec![vec![h_a, h_b, h_a, h_b], vec![p0, p0, p0, p0]],
            pred_buf: Vec::new(),
            case_scratch: CasePredScratch::default(),
            reservation: None,
        };
        let fixed_keys = vec![7u128; 4];
        let cols = [ResolvedScatterCol::I64 {
            vals: vec![10, 100, 20, 200],
            valid: Vec::new(),
            has_nulls: false,
        }];
        let resolved = ResolvedSegment {
            cols: &cols,
            agg_to_col: &spec.agg_to_col,
        };
        let mut arena = StrArena::new();
        let mut work = SegmentWorkBufs::default();
        let mut tail = Vec::new();
        let mut stats = CompositeIngestStats::default();
        worker.ingest_composite_segment(
            &rows,
            layout,
            &plan,
            &fixed_keys,
            resolved,
            &aggs,
            &dicts,
            &mut arena,
            &mut work,
            &mut tail,
            &mut stats,
        );
        assert_eq!(stats.probes, 4);
        assert_eq!(
            stats.arena_records, 2,
            "forced hash collision inserts 2 distinct groups and allocates 0 records on hits"
        );
        let (keys, accs) = worker.l2_keys_and_accs();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].hash, keys[1].hash, "forced hash collision active");
        let store = StrStore::single(&dicts, arena.as_slice());
        let mut by_canon = std::collections::BTreeMap::new();
        for (si, k) in keys.iter().enumerate() {
            let c = decode_canon(&store, k.str);
            by_canon.insert(c, (accs[si * 2].lo, accs[si * 2 + 1].lo.cast_signed()));
        }
        assert_eq!(by_canon[&canon(7, 0, Some(0))], (2, 30));
        assert_eq!(by_canon[&canon(7, 1, Some(0))], (2, 300));
        drop(worker);
        drop(dicts);
        drop(reg);
        assert_eq!(pool.reserved(), 0);
    }

    /// End-to-end SQL composite GROUP BY over two string columns plus a fixed
    /// key: parity with DataFusion for COUNT/SUM/AVG/HAVING/Top-K, actual hash
    /// evaluations below row count, and a tight pool failing cleanly.
    async fn sql_composite_parity_and_tight_pool() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Int32, false),
            Field::new("s1", DataType::Utf8, true),
            Field::new("s2", DataType::Utf8, true),
            Field::new("v", DataType::Int64, false),
        ]));
        let n = 8_192i64 * 7;
        let run_len = 8i64;
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int32Array::from_iter_values(
                    (0..n).map(|i| i32::try_from((i / run_len) % 7).expect("k")),
                )),
                Arc::new(StringArray::from_iter((0..n).map(|i| {
                    let g = (i / run_len) % 211;
                    (g % 23 != 0).then(|| format!("https://s1.example.com/{}/path-segment", g % 31))
                }))),
                Arc::new(StringArray::from_iter_values((0..n).map(|i| {
                    format!(
                        "https://s2.example.com/{}/path-segment",
                        ((i / run_len) * 7) % 53
                    )
                }))),
                Arc::new(Int64Array::from_iter_values((0..n).map(|i| i % 1000 - 500))),
            ],
        )
        .expect("batch");
        let sql = "SELECT k, s1, s2, COUNT(*) AS c, SUM(v) AS s, AVG(v) AS a FROM t \
                   GROUP BY k, s1, s2 HAVING COUNT(*) > 20 ORDER BY s DESC, c DESC, k, s1, s2 \
                   LIMIT 15";
        let n_usize = usize::try_from(n).expect("n");
        let expected_run_heads = n_usize / usize::try_from(run_len).expect("run_len");

        // Power-of-two run length (8) aligns with every Vortex segment/partition
        // boundary, yielding exact equality for `hashes_computed`.
        let ctx_single =
            setup_vortex_table(std::slice::from_ref(&batch), 1, Some(64 * 1024 * 1024)).await;
        let hashes_single = super::super::tests::assert_fused_parity(
            &ctx_single,
            sql,
            "layout=RowBytes(CompositeDict)",
        )
        .await
        .expect("hashes_computed metric");
        assert_eq!(
            hashes_single, expected_run_heads,
            "1-partition hashes_computed must equal exact run-head count"
        );

        let ctx = setup_vortex_table(std::slice::from_ref(&batch), 2, Some(64 * 1024 * 1024)).await;
        let hashes =
            super::super::tests::assert_fused_parity(&ctx, sql, "layout=RowBytes(CompositeDict)")
                .await
                .expect("hashes_computed metric");
        assert_eq!(
            hashes, expected_run_heads,
            "2-partition hashes_computed must equal exact run-head count"
        );

        // Tight-pool OOM during ingest.
        let oom_ctx = setup_vortex_table(&[batch], 2, Some(8 * 1024)).await;
        let pool = Arc::clone(&oom_ctx.runtime_env().memory_pool);
        let plan = fuse_vortex_plans(
            oom_ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan"),
        );
        let res = collect(plan, oom_ctx.task_ctx()).await;
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "tight pool must fail with ResourcesExhausted: {res:?}"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "tight-pool OOM releases every reservation"
        );
    }

    /// Exercises tight-pool OOM specifically inside `MergeTable` fixed-layout
    /// merge admission, asserting `ResourcesExhausted` and `pool.reserved() == 0`.
    fn merge_table_fixed_layout_tight_pool_oom() {
        let ingest_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let reg = SharedBorrowedDictRegistry::new(&ingest_pool, false);
        let host_strs: Vec<String> = (0..HOSTS).map(|h| format!("host-{h}")).collect();
        let path_strs: Vec<String> = (0..PATHS).map(|p| format!("path-{p}")).collect();
        let h_dict = register_dict(&reg, &host_strs);
        let p_dict = register_dict(&reg, &path_strs);
        let dicts = reg.snapshot();
        let aggs = [
            AggKind::CountStar,
            AggKind::Sum {
                proj_col: 0,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            AggKind::Avg {
                proj_col: 0,
                input_type: DataType::Int64,
                input_nullable: false,
            },
        ];
        let spec = ScatterSpec::build(&aggs);
        let plan = FixedIngestPlan::select(&aggs);
        let mut worker =
            WorkerKeyState::<HashedGermanStr>::new_with_pool(&aggs, &spec, Some(&ingest_pool))
                .with_l2_max_entries(256);
        let layout = CompositeLayout {
            fixed_class: 1,
            fixed_bytes: 8,
            valid_bytes: 1,
            num_strs: 2,
        };
        let n = 4_096usize;
        let mut rows = CompositeRows {
            len: n,
            cols: vec![Vec::with_capacity(n), Vec::with_capacity(n)],
            pred_buf: Vec::new(),
            case_scratch: CasePredScratch::default(),
            reservation: None,
        };
        let mut fixed_keys = Vec::with_capacity(n);
        for i in 0..n {
            let g = i % GROUPS;
            fixed_keys.push((g % FIXED) as u128);
            rows.cols[0].push(h_dict.row(g % HOSTS));
            rows.cols[1].push(p_dict.row(g / HOSTS));
        }
        let cols = [ResolvedScatterCol::I64 {
            vals: (0..i64::try_from(n).expect("n fits i64")).collect(),
            valid: Vec::new(),
            has_nulls: false,
        }];
        let resolved = ResolvedSegment {
            cols: &cols,
            agg_to_col: &spec.agg_to_col,
        };
        let mut arena = StrArena::new();
        let mut work = SegmentWorkBufs::default();
        let mut tail = Vec::new();
        let mut stats = CompositeIngestStats::default();
        worker.ingest_composite_segment(
            &rows,
            layout,
            &plan,
            &fixed_keys,
            resolved,
            &aggs,
            &dicts,
            &mut arena,
            &mut work,
            &mut tail,
            &mut stats,
        );
        drop(work);
        let finished = worker.finish(0, &aggs).expect("finish");
        let store = StrStore::single(&dicts, arena.as_slice());
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let out_schema: SchemaRef = Arc::new(Schema::empty());
        let ingest_res = IngestReservationPool::default();
        let ctx = MergeContext {
            aggs: &aggs,
            scatter_spec: &spec,
            mode: AggregateOutputMode::Final,
            having: &[],
            top_k: None,
            num_key_cols: 3,
            arrow_rows: false,
            store: &store,
            hasher: &hasher,
            output_schema: &out_schema,
            ingest_res: &ingest_res,
        };

        // 4 KiB merge pool admits initial entries then exhausts during fixed-layout merge growth.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
        let mut tracked = TrackedReservation::new("composite_merge_oom", &tight_pool);
        let mut table = MergeTable::<HashedGermanStr>::new(&aggs);
        let mut saw_oom = false;
        for (flushed_vec, scattered_vec) in finished.flushed.into_iter().zip(finished.scattered) {
            match table.merge_chunks(flushed_vec, scattered_vec, &ctx, &mut tracked, 0, false) {
                Ok(()) => {}
                Err(DataFusionError::ResourcesExhausted(_)) => {
                    saw_oom = true;
                    break;
                }
                Err(other) => panic!("expected ResourcesExhausted, got {other:?}"),
            }
        }
        assert!(
            saw_oom,
            "4 KiB merge pool must trigger ResourcesExhausted during fixed-layout merge"
        );
        assert_eq!(table.generic_replay_rows(), 0);
        drop(table);
        drop(tracked);
        assert_eq!(
            tight_pool.reserved(),
            0,
            "MergeTable OOM must release every reservation"
        );
        drop(ingest_res);
        drop(rows);
        drop(dicts);
        drop(reg);
        assert_eq!(ingest_pool.reserved(), 0);
    }

    /// Verifies that a 5-deep right-nested `AND`/`OR` `CASE` predicate tree
    /// pre-admits all 5 `rhs_stack` slots up front via `max_rhs_depth` so
    /// unwinding never reallocates `rhs_stack` and releases every reservation.
    fn right_nested_case_pred_pre_admits_rhs_stack_without_unwind_realloc() {
        use super::super::super::key_layout::{CaseIntPred, IntCmpOp};
        use super::{max_rhs_depth, pre_admit_vec_reserve};

        let leaf = |rhs: i64| CaseIntPred::ColCmpI64 {
            proj_col: 0,
            op: IntCmpOp::Gt,
            rhs,
        };
        let pred = CaseIntPred::And(
            Box::new(leaf(0)),
            Box::new(CaseIntPred::Or(
                Box::new(leaf(1)),
                Box::new(CaseIntPred::And(
                    Box::new(leaf(2)),
                    Box::new(CaseIntPred::Or(
                        Box::new(leaf(3)),
                        Box::new(CaseIntPred::And(Box::new(leaf(4)), Box::new(leaf(5)))),
                    )),
                )),
            )),
        );
        let depth = max_rhs_depth(&pred);
        assert_eq!(depth, 5, "5-deep right-nested AND/OR needs 5 RHS buffers");

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let mut res = TrackedReservation::new("case_rhs_depth_test", &pool);
        let mut scratch = CasePredScratch::default();
        pre_admit_vec_reserve(&mut scratch.rhs_stack, depth, &mut res, 0)
            .expect("pre-admit 5 RHS slots");
        let ptr_before = scratch.rhs_stack.as_ptr();
        let cap_before = scratch.rhs_stack.capacity();
        assert!(cap_before >= depth);
        // Simulate 5-deep right recursion popping and unwinding without realloc.
        let mut live = Vec::with_capacity(depth);
        for _ in 0..depth {
            live.push(scratch.rhs_stack.pop().unwrap_or_default());
        }
        for buf in live.into_iter().rev() {
            scratch.rhs_stack.push(buf);
        }
        assert_eq!(scratch.rhs_stack.len(), depth);
        assert_eq!(
            scratch.rhs_stack.as_ptr(),
            ptr_before,
            "unwind must not reallocate rhs_stack"
        );
        assert_eq!(scratch.rhs_stack.capacity(), cap_before);
        drop(scratch);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Composite multi-aggregate ingest probes each selected row once (adjacent
    /// identical rows reuse the probe), allocates arena records only on L2
    /// misses, counts only actual hash evaluations, and keeps exact
    /// COUNT/SUM/AVG/HAVING/Top-K parity across dictionaries with differing code
    /// assignments, at 100M streamed rows, under overflow, and end to end.
    #[tokio::test]
    async fn composite_multiagg_100m_rows_single_probe_exact_merge() {
        stream_single_probe_exact_merge();
        overflow_tail_and_fixed_layout_exact_merge();
        forced_hash_collision_preserves_distinct_groups();
        merge_table_fixed_layout_tight_pool_oom();
        right_nested_case_pred_pre_admits_rhs_stack_without_unwind_realloc();
        sql_composite_parity_and_tight_pool().await;
    }
}
