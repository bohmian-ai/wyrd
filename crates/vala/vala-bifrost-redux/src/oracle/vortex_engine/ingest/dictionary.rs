//! Cross-segment L1 dictionary pre-aggregation and compressed-dictionary
//! reconciliation for string-keyed ingest workers.

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use vortex::array::arrays::PrimitiveArray;
use vortex::dtype::PType;
use vortex::mask::Mask;
use vortex_onpair::OnPair;

use super::super::agg_state::{AccSlot, AggKind, PreResolvedDictAgg, TypedScatterCol};
use super::super::dict_eval::{COMPACT_NULL_ID, CompactedDict};
use super::super::german_str::{
    BorrowedDict, CompressedOnPairDict, GermanStr, HashedGermanStr, INLINE_STR_MAX, StrArena,
    StrOutputDecoder, StrStore, hash_opt_bytes,
};
use super::super::key_layout::GroupKey;
use super::super::partitions::PartitionScatter;
use super::super::vector::{
    DecodedSegment, DictCodes, VortexColumn, WorkerScratch, visit_dict_codes,
};
use super::worker::WorkerKeyState;
use crate::oracle::hash_partition::PartitionPlan;
use crate::storage::file_cache::{
    RetainedFlatDict, extract_retained_flat_dict, extract_retained_flat_dict_any,
};

/// Returns the canonical heap address of the underlying
/// [`crate::storage::file_cache::FlatDict`] when `arr` wraps a
/// [`RetainedFlatDict`], allowing pointer-identity matching across distinct
/// outer `ArrayRef` wrappers sharing the same flat dictionary.
#[inline]
fn extract_flat_dict_ptr(arr: &vortex::array::ArrayRef) -> Option<usize> {
    extract_retained_flat_dict_any(arr).map(|r| std::ptr::from_ref(r.flat()) as usize)
}

/// Returns `true` when `candidate` shares the exact same underlying dictionary
/// values as `expected` (by `ArrayRef::ptr_eq`, or by canonical `FlatDict`
/// address when both wrap the same [`RetainedFlatDict`]).
#[inline]
fn same_dict_values(
    expected: &vortex::array::ArrayRef,
    expected_flat_ptr: Option<usize>,
    candidate: &vortex::array::ArrayRef,
) -> bool {
    if vortex::array::ArrayRef::ptr_eq(expected, candidate) {
        return true;
    }
    if let Some(exp_ptr) = expected_flat_ptr
        && let Some(cand_ptr) = extract_flat_dict_ptr(candidate)
    {
        return exp_ptr == cand_ptr;
    }
    false
}

/// Registers `values_arr` in `scratch.shared_dicts` and returns
/// `(dict_slot, BorrowedDict, Mask)` without triggering lazy `VarBinViewArray`
/// materialization when `values_arr` is backed by a [`RetainedFlatDict`].
fn resolve_str_dict_for_flush(
    scratch: &mut WorkerScratch<'_>,
    values_arr: &vortex::array::ArrayRef,
) -> DataFusionResult<(u32, BorrowedDict, Mask)> {
    if scratch.shared_dicts.allow_compressed()
        && let Some((dict_slot, comp)) = scratch
            .shared_dicts
            .get_or_try_build_compressed(values_arr, scratch.ctx)?
    {
        scratch.dict_cache.mark_saw_compressed();
        if (dict_slot as usize) >= scratch.local_dicts.len() {
            *scratch.local_dicts = scratch.shared_dicts.snapshot();
        }
        let validity = comp.validity().clone();
        return Ok((dict_slot, BorrowedDict::Compressed(comp), validity));
    }
    let (dict_slot, values) = scratch
        .shared_dicts
        .get_or_decode_varbinview(values_arr, scratch.ctx)?;
    if (dict_slot as usize) >= scratch.local_dicts.len() {
        *scratch.local_dicts = scratch.shared_dicts.snapshot();
    }
    let validity = values.validity_mask(scratch.ctx)?;
    Ok((dict_slot, BorrowedDict::Decoded(values), validity))
}

/// Per-aggregate streaming reader used when [`PendingDictPreAgg`] accumulates
/// directly into `compacted.unique_values.len()`-sized slots without allocating
/// raw-dictionary-sized arrays.
enum DirectAggSource {
    /// `COUNT(*)` / `COUNT(1)`.
    CountStar,
    /// `COUNT(col)` over a primitive or all-valid `FlatDict` dictionary.
    Count {
        /// Optional validity mask (`None` when all dictionary entries are valid).
        validity: Option<Mask>,
    },
    /// `AVG(col)` over a primitive dictionary.
    Avg {
        /// Decoded primitive dictionary values.
        values: PrimitiveArray,
        /// Optional validity mask (`None` when all dictionary entries are valid).
        validity: Option<Mask>,
    },
    /// `SUM(col)` over a primitive dictionary.
    Sum {
        /// Decoded primitive dictionary values.
        values: PrimitiveArray,
        /// Optional validity mask (`None` when all dictionary entries are valid).
        validity: Option<Mask>,
        /// Target sum output type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
    },
    /// `MIN(col)` / `MAX(col)` over a sorted [`RetainedFlatDict`] tracking only
    /// the winning `raw_code: u32` per compacted group.
    SortedFlatBytes {
        /// `true` for `MIN`, `false` for `MAX`.
        is_min: bool,
        /// Slot index in `direct_best_codes` for this bytes aggregate.
        bytes_agg_idx: usize,
    },
}

/// Borrowed per-segment typed reader for direct-compacted streaming
/// aggregation, hoisting `PrimitiveArray` slice extraction and validity checks
/// out of the per-row inner loop.
enum DirectAggReader<'a> {
    /// `COUNT(*)` / `COUNT(1)` or all-valid `COUNT(col)`.
    CountAllValid,
    /// `COUNT(col)` with a non-trivial validity mask.
    CountMasked(&'a Mask),
    /// All-valid `AVG` over an `i32` dictionary slice.
    AvgI32(&'a [i32]),
    /// All-valid `AVG` over a `u32` dictionary slice.
    AvgU32(&'a [u32]),
    /// All-valid `AVG` over an `i64` dictionary slice.
    AvgI64(&'a [i64]),
    /// All-valid `AVG` over a `u64` dictionary slice.
    AvgU64(&'a [u64]),
    /// All-valid `AVG` over an `f64` dictionary slice.
    AvgF64(&'a [f64]),
    /// Fallback `AVG` for masked or narrower primitive dictionaries.
    AvgGeneric(&'a PrimitiveArray, Option<&'a Mask>),
    /// All-valid float `SUM` over an `i32` dictionary slice.
    SumF64I32(&'a [i32]),
    /// All-valid float `SUM` over a `u32` dictionary slice.
    SumF64U32(&'a [u32]),
    /// All-valid float `SUM` over an `f64` dictionary slice.
    SumF64F64(&'a [f64]),
    /// All-valid signed-int `SUM` over an `i32` dictionary slice.
    SumI64I32(&'a [i32]),
    /// All-valid signed-int `SUM` over a `u32` dictionary slice.
    SumI64U32(&'a [u32]),
    /// All-valid signed-int `SUM` over an `i64` dictionary slice.
    SumI64I64(&'a [i64]),
    /// All-valid unsigned-int `SUM` over a `u32` dictionary slice.
    SumU64U32(&'a [u32]),
    /// All-valid unsigned-int `SUM` over a `u64` dictionary slice.
    SumU64U64(&'a [u64]),
    /// Fallback `SUM` for masked or narrower primitive dictionaries.
    SumGeneric(&'a PrimitiveArray, Option<&'a Mask>, &'a DataType),
    /// `MIN(col)` over a sorted [`RetainedFlatDict`], storing `bytes_agg_idx`.
    SortedFlatMin(usize),
    /// `MAX(col)` over a sorted [`RetainedFlatDict`], storing `bytes_agg_idx`.
    SortedFlatMax(usize),
}

impl DirectAggSource {
    /// Borrows a per-segment typed [`DirectAggReader`] sliced to `remap_len`
    /// when all-valid so LLVM can elide per-row slice bounds checks alongside
    /// `remap[raw_code]`.
    fn as_reader(&self, remap_len: usize) -> DirectAggReader<'_> {
        match self {
            Self::CountStar | Self::Count { validity: None } => DirectAggReader::CountAllValid,
            Self::Count {
                validity: Some(mask),
            } => DirectAggReader::CountMasked(mask),
            Self::Avg { values, validity } => {
                if validity.is_none() && values.len() >= remap_len {
                    match values.ptype() {
                        PType::I32 => {
                            DirectAggReader::AvgI32(&values.as_slice::<i32>()[..remap_len])
                        }
                        PType::U32 => {
                            DirectAggReader::AvgU32(&values.as_slice::<u32>()[..remap_len])
                        }
                        PType::I64 => {
                            DirectAggReader::AvgI64(&values.as_slice::<i64>()[..remap_len])
                        }
                        PType::U64 => {
                            DirectAggReader::AvgU64(&values.as_slice::<u64>()[..remap_len])
                        }
                        PType::F64 => {
                            DirectAggReader::AvgF64(&values.as_slice::<f64>()[..remap_len])
                        }
                        _ => DirectAggReader::AvgGeneric(values, None),
                    }
                } else {
                    DirectAggReader::AvgGeneric(values, validity.as_ref())
                }
            }
            Self::Sum {
                values,
                validity,
                output_type,
            } => {
                if validity.is_none() && values.len() >= remap_len {
                    match output_type {
                        DataType::Float32 | DataType::Float64 => match values.ptype() {
                            PType::I32 => {
                                DirectAggReader::SumF64I32(&values.as_slice::<i32>()[..remap_len])
                            }
                            PType::U32 => {
                                DirectAggReader::SumF64U32(&values.as_slice::<u32>()[..remap_len])
                            }
                            PType::F64 => {
                                DirectAggReader::SumF64F64(&values.as_slice::<f64>()[..remap_len])
                            }
                            _ => DirectAggReader::SumGeneric(values, None, output_type),
                        },
                        DataType::UInt64 => match values.ptype() {
                            PType::U32 => {
                                DirectAggReader::SumU64U32(&values.as_slice::<u32>()[..remap_len])
                            }
                            PType::U64 => {
                                DirectAggReader::SumU64U64(&values.as_slice::<u64>()[..remap_len])
                            }
                            _ => DirectAggReader::SumGeneric(values, None, output_type),
                        },
                        _ => match values.ptype() {
                            PType::I32 => {
                                DirectAggReader::SumI64I32(&values.as_slice::<i32>()[..remap_len])
                            }
                            PType::U32 => {
                                DirectAggReader::SumI64U32(&values.as_slice::<u32>()[..remap_len])
                            }
                            PType::I64 => {
                                DirectAggReader::SumI64I64(&values.as_slice::<i64>()[..remap_len])
                            }
                            _ => DirectAggReader::SumGeneric(values, None, output_type),
                        },
                    }
                } else {
                    DirectAggReader::SumGeneric(values, validity.as_ref(), output_type)
                }
            }
            Self::SortedFlatBytes {
                is_min: true,
                bytes_agg_idx,
            } => DirectAggReader::SortedFlatMin(*bytes_agg_idx),
            Self::SortedFlatBytes {
                is_min: false,
                bytes_agg_idx,
            } => DirectAggReader::SortedFlatMax(*bytes_agg_idx),
        }
    }
}

/// Cold first-touch initializer for a compacted group slot in direct-compacted
/// streaming mode.
#[cold]
#[inline(never)]
fn init_direct_slot(
    cid_opt: Option<u32>,
    aggs: &[AggKind],
    active_cids: &mut Vec<u32>,
    row_accs: &mut [AccSlot],
    row_best: &mut [u32],
) {
    if let Some(cid) = cid_opt {
        active_cids.push(cid);
    }
    for (acc, kind) in row_accs.iter_mut().zip(aggs.iter()) {
        *acc = AccSlot::init(kind);
    }
    row_best.fill(u32::MAX);
}

/// Reads element `idx` of a supported primitive dictionary as `f64`.
#[inline]
fn read_prim_dict_f64(values: &PrimitiveArray, idx: usize) -> f64 {
    match values.ptype() {
        PType::I8 => f64::from(values.as_slice::<i8>()[idx]),
        PType::I16 => f64::from(values.as_slice::<i16>()[idx]),
        PType::I32 => f64::from(values.as_slice::<i32>()[idx]),
        PType::I64 => values.as_slice::<i64>()[idx] as f64,
        PType::U8 => f64::from(values.as_slice::<u8>()[idx]),
        PType::U16 => f64::from(values.as_slice::<u16>()[idx]),
        PType::U32 => f64::from(values.as_slice::<u32>()[idx]),
        PType::U64 => values.as_slice::<u64>()[idx] as f64,
        PType::F32 => f64::from(values.as_slice::<f32>()[idx]),
        PType::F64 => values.as_slice::<f64>()[idx],
        PType::F16 => 0.0,
    }
}

/// Reads element `idx` of a supported primitive dictionary as `i64`.
#[inline]
fn read_prim_dict_i64(values: &PrimitiveArray, idx: usize) -> i64 {
    match values.ptype() {
        PType::I8 => i64::from(values.as_slice::<i8>()[idx]),
        PType::I16 => i64::from(values.as_slice::<i16>()[idx]),
        PType::I32 => i64::from(values.as_slice::<i32>()[idx]),
        PType::I64 => values.as_slice::<i64>()[idx],
        PType::U8 => i64::from(values.as_slice::<u8>()[idx]),
        PType::U16 => i64::from(values.as_slice::<u16>()[idx]),
        PType::U32 => i64::from(values.as_slice::<u32>()[idx]),
        _ => 0,
    }
}

/// Reads element `idx` of a supported primitive dictionary as `u64`.
#[inline]
fn read_prim_dict_u64(values: &PrimitiveArray, idx: usize) -> u64 {
    match values.ptype() {
        PType::U8 => u64::from(values.as_slice::<u8>()[idx]),
        PType::U16 => u64::from(values.as_slice::<u16>()[idx]),
        PType::U32 => u64::from(values.as_slice::<u32>()[idx]),
        PType::U64 => values.as_slice::<u64>()[idx],
        _ => 0,
    }
}

/// Attempts to prepare direct-compacted streaming aggregate readers for `aggs`
/// over `seg`. Returns `Ok(Some((sources, num_bytes_aggs)))` when every
/// aggregate can accumulate directly into `compacted.unique_values.len()`-sized
/// arrays without allocating raw-dictionary-sized scratch.
fn prepare_direct_compacted_sources(
    aggs: &[AggKind],
    seg: &DecodedSegment,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<Option<(Vec<DirectAggSource>, usize)>> {
    let mut sources = Vec::with_capacity(aggs.len());
    let mut num_bytes_aggs = 0usize;
    for agg in aggs {
        match agg {
            AggKind::CountStar => sources.push(DirectAggSource::CountStar),
            AggKind::Count { proj_col, .. } => {
                let VortexColumn::Dict { values, .. } = &seg.columns[*proj_col] else {
                    return Ok(None);
                };
                if let Some(retained) = extract_retained_flat_dict_any(values) {
                    let validity = retained.has_nulls().then(|| retained.validity_mask());
                    sources.push(DirectAggSource::Count { validity });
                } else if values.dtype().is_primitive() {
                    let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                    let validity = (!cached.validity.all_true()).then(|| cached.validity.clone());
                    sources.push(DirectAggSource::Count { validity });
                } else {
                    return Ok(None);
                }
            }
            AggKind::Avg { proj_col, .. } => {
                let VortexColumn::Dict { values, .. } = &seg.columns[*proj_col] else {
                    return Ok(None);
                };
                if !values.dtype().is_primitive() {
                    return Ok(None);
                }
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                if matches!(cached.values.ptype(), PType::F16) {
                    return Ok(None);
                }
                let validity = (!cached.validity.all_true()).then(|| cached.validity.clone());
                sources.push(DirectAggSource::Avg {
                    values: cached.values.clone(),
                    validity,
                });
            }
            AggKind::Sum {
                proj_col,
                output_type,
                ..
            } => {
                let VortexColumn::Dict { values, .. } = &seg.columns[*proj_col] else {
                    return Ok(None);
                };
                if !values.dtype().is_primitive() {
                    return Ok(None);
                }
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                let supported = match output_type {
                    DataType::Float32 | DataType::Float64 => {
                        !matches!(cached.values.ptype(), PType::F16)
                    }
                    DataType::UInt64 => matches!(
                        cached.values.ptype(),
                        PType::U8 | PType::U16 | PType::U32 | PType::U64
                    ),
                    _ => matches!(
                        cached.values.ptype(),
                        PType::I8
                            | PType::I16
                            | PType::I32
                            | PType::I64
                            | PType::U8
                            | PType::U16
                            | PType::U32
                    ),
                };
                if !supported {
                    return Ok(None);
                }
                let validity = (!cached.validity.all_true()).then(|| cached.validity.clone());
                sources.push(DirectAggSource::Sum {
                    values: cached.values.clone(),
                    validity,
                    output_type: output_type.clone(),
                });
            }
            AggKind::MinBytes { proj_col, .. } | AggKind::MaxBytes { proj_col, .. } => {
                let VortexColumn::Dict { values, .. } = &seg.columns[*proj_col] else {
                    return Ok(None);
                };
                let Some(retained) = extract_retained_flat_dict(values) else {
                    return Ok(None);
                };
                if !retained.flat().is_sorted {
                    return Ok(None);
                }
                let bytes_agg_idx = num_bytes_aggs;
                num_bytes_aggs += 1;
                sources.push(DirectAggSource::SortedFlatBytes {
                    is_min: matches!(agg, AggKind::MinBytes { .. }),
                    bytes_agg_idx,
                });
            }
            AggKind::Min { .. } | AggKind::Max { .. } => return Ok(None),
        }
    }
    Ok(Some((sources, num_bytes_aggs)))
}

/// Target dictionary set for cross-segment L1 same-dict pre-aggregation.
///
/// While consecutive segments share the exact same `(key_values, agg_values...)`
/// dictionaries (by [`vortex::array::ArrayRef::ptr_eq`] or canonical
/// [`crate::storage::file_cache::FlatDict`] identity), counts or direct
/// compacted accumulators accumulate across segments and flush into
/// `WorkerKeyState<HashedGermanStr>` **once per dictionary** instead of once
/// per segment.
struct PendingDictTarget {
    /// Group-key dictionary values array.
    key_values: vortex::array::ArrayRef,
    /// Canonical `FlatDict` pointer for `key_values`, if backed by a [`RetainedFlatDict`].
    key_flat_ptr: Option<usize>,
    /// Optional compacted deduplication `(remap, unique_values)` for low-cardinality
    /// GROUP BY key expressions (`unique_len * 2 <= raw_dict_len`).
    key_compacted: Option<CompactedDict>,
    /// Canonical `FlatDict` pointer for `key_compacted.unique_values`, if any.
    key_compacted_unique_flat_ptr: Option<usize>,
    /// Per-aggregate dictionary values (`Some(values)` for Dict-backed aggs,
    /// `None` for `CountStar`).
    agg_values: Vec<Option<vortex::array::ArrayRef>>,
    /// Per-aggregate canonical `FlatDict` pointers aligned with `agg_values`.
    agg_flat_ptrs: Vec<Option<usize>>,
    /// Whether all aggregates are `CountStar`.
    is_count_star_only: bool,
    /// Whether this target streams directly into `unique_len`-sized compacted
    /// accumulators (`direct_accs`, `direct_best_codes`) instead of raw-code
    /// `dict_counts`.
    direct_compacted: bool,
    /// Number of `SortedFlatBytes` aggregates tracked in `direct_best_codes`.
    num_direct_bytes_aggs: usize,
    /// Cumulative null-code row count across consecutive segments of this dict.
    null_count: u64,
}

impl PendingDictTarget {
    /// Returns `true` when `seg`'s key and aggregate dictionary values match
    /// this pending target by pointer or canonical `FlatDict` identity.
    fn matches(
        &self,
        key_values: &vortex::array::ArrayRef,
        key_compacted: Option<&CompactedDict>,
        is_count_star_only: bool,
        aggs: &[AggKind],
        seg: &DecodedSegment,
    ) -> bool {
        if self.is_count_star_only != is_count_star_only
            || !same_dict_values(&self.key_values, self.key_flat_ptr, key_values)
        {
            return false;
        }
        match (&self.key_compacted, key_compacted) {
            (None, None) => {}
            (Some(exp), Some(cand)) => {
                if exp.remap.len() != cand.remap.len()
                    || exp.remap.as_ptr() != cand.remap.as_ptr()
                    || !same_dict_values(
                        &exp.unique_values,
                        self.key_compacted_unique_flat_ptr,
                        &cand.unique_values,
                    )
                {
                    return false;
                }
            }
            _ => return false,
        }
        if is_count_star_only {
            return true;
        }
        for ((agg, expected), exp_flat_ptr) in aggs
            .iter()
            .zip(self.agg_values.iter())
            .zip(self.agg_flat_ptrs.iter())
        {
            let Some(proj_col) = agg.proj_col() else {
                continue;
            };
            let Some(exp_vals) = expected else {
                return false;
            };
            let VortexColumn::Dict { values, .. } = &seg.columns[proj_col] else {
                return false;
            };
            if !same_dict_values(exp_vals, *exp_flat_ptr, values) {
                return false;
            }
        }
        true
    }

    /// Captures the dictionary value handles for a new pending target.
    fn from_segment(
        key_values: &vortex::array::ArrayRef,
        key_compacted: Option<&CompactedDict>,
        is_count_star_only: bool,
        direct_bytes_aggs: Option<usize>,
        aggs: &[AggKind],
        seg: &DecodedSegment,
    ) -> Self {
        let mut agg_values = Vec::new();
        let mut agg_flat_ptrs = Vec::new();
        if !is_count_star_only {
            agg_values.reserve(aggs.len());
            agg_flat_ptrs.reserve(aggs.len());
            for agg in aggs {
                let val_opt = agg.proj_col().and_then(|proj_col| {
                    if let VortexColumn::Dict { values, .. } = &seg.columns[proj_col] {
                        Some(values.clone())
                    } else {
                        None
                    }
                });
                let flat_ptr = val_opt.as_ref().and_then(extract_flat_dict_ptr);
                agg_values.push(val_opt);
                agg_flat_ptrs.push(flat_ptr);
            }
        }
        let (direct_compacted, num_direct_bytes_aggs) = match direct_bytes_aggs {
            Some(num_bytes) => (true, num_bytes),
            None => (false, 0),
        };
        Self {
            key_values: key_values.clone(),
            key_flat_ptr: extract_flat_dict_ptr(key_values),
            key_compacted: key_compacted.cloned(),
            key_compacted_unique_flat_ptr: key_compacted
                .and_then(|c| extract_flat_dict_ptr(&c.unique_values)),
            agg_values,
            agg_flat_ptrs,
            is_count_star_only,
            direct_compacted,
            num_direct_bytes_aggs,
            null_count: 0,
        }
    }
}

/// Worst-case byte delta for a geometric `Vec::reserve` growth from `cur_bytes`
/// to at least `needed_bytes` (including `RawVec::MIN_NON_ZERO_CAP` floor for
/// 1-byte and 16-byte element vectors), later reconciled back to exact capacity
/// via `PendingDictPreAgg::sync_reservation`.
#[inline]
fn geometric_growth_delta(cur_bytes: usize, needed_bytes: usize) -> usize {
    if needed_bytes <= cur_bytes {
        return 0;
    }
    cur_bytes
        .saturating_mul(2)
        .max(needed_bytes)
        .max(64)
        .saturating_sub(cur_bytes)
}

/// Per-active-code heap byte size allocated by [`PreResolvedDictAgg::refill_for_values`]
/// for aggregate `kind`.
#[inline]
const fn pre_resolved_agg_entry_bytes(kind: &AggKind) -> usize {
    match kind {
        AggKind::CountStar => 0,
        AggKind::Count { .. } => size_of::<u8>(),
        AggKind::Sum { .. } | AggKind::Avg { .. } | AggKind::Min { .. } | AggKind::Max { .. } => {
            size_of::<Option<u64>>()
        }
        AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => size_of::<GermanStr>(),
    }
}

/// String-worker-owned cross-segment L1 dictionary pre-aggregation state.
///
/// Only `WorkerState::GermanStr` owns a [`PendingDictPreAgg`], making it
/// structurally impossible for a non-string worker to hold pending dictionary
/// runs. All internal scratch buffers are pre-reserved against the query
/// [`MemoryPool`] before allocation.
#[derive(Default)]
pub(crate) struct PendingDictPreAgg {
    /// Active cross-segment dictionary target, flushed on dict switch or end-of-worker.
    target: Option<PendingDictTarget>,
    /// Per-dictionary-code (or per-compacted-id for `CountStar`) accumulated row counts.
    dict_counts: Vec<u64>,
    /// Active dictionary codes (or compacted IDs for `CountStar`) touched in the current run.
    active_codes: Vec<u32>,
    /// Reusable resolved same-dict runs `(key, active_idx_opt, count)` for flushing.
    resolved_runs: Vec<(HashedGermanStr, Option<usize>, u64)>,
    /// Reusable pre-resolved per-aggregate dictionary values for co-pre-agg.
    pre_resolved_aggs: Vec<PreResolvedDictAgg>,
    /// Reusable dense map `compacted_id -> slot` (`u32::MAX` = unseen) for compacted folding.
    cid_to_slot: Vec<u32>,
    /// Reusable list of active compacted IDs in slot order for compacted folding.
    active_cids: Vec<u32>,
    /// Reusable `(raw_code, count, compacted_slot_or_null)` tuples for compacted folding.
    raw_entries: Vec<(u32, u64, u32)>,
    /// Reusable per-compacted-group folded [`AccSlot`] matrix (`active_cids.len() * aggs.len()`).
    compacted_accs: Vec<AccSlot>,
    /// Reusable NULL-group folded [`AccSlot`] row (`aggs.len()`) for compacted folding.
    null_key_accs: Vec<AccSlot>,
    /// Reusable per-compacted-group winning raw dictionary code for lazy `OnPair` `MIN`/`MAX`.
    best_codes: Vec<u32>,
    /// Per-compacted-slot active flag (`0` = untouched, `1` = touched) for direct-compacted mode.
    direct_active_flags: Vec<u8>,
    /// Per-compacted-slot [`AccSlot`] matrix (`(unique_len + 1) * aggs.len()`) for direct-compacted mode.
    direct_accs: Vec<AccSlot>,
    /// Per-compacted-slot winning raw dictionary code (`(unique_len + 1) * num_bytes_aggs`) for
    /// sorted `FlatDict` `MIN`/`MAX` in direct-compacted mode.
    direct_best_codes: Vec<u32>,
    /// Live query-pool reservation governing every scratch buffer owned by this
    /// pre-aggregator. Declared LAST so Rust drops all governed vectors before
    /// releasing the reservation.
    reservation: Option<MemoryReservation>,
}

impl PendingDictPreAgg {
    /// Returns heap bytes currently retained by all internal scratch buffers.
    #[must_use]
    fn scratch_bytes(&self) -> usize {
        let pre_resolved_bytes: usize = self
            .pre_resolved_aggs
            .capacity()
            .saturating_mul(size_of::<PreResolvedDictAgg>())
            .saturating_add(
                self.pre_resolved_aggs
                    .iter()
                    .map(PreResolvedDictAgg::allocated_bytes)
                    .sum::<usize>(),
            );
        (self.dict_counts.capacity() * size_of::<u64>())
            .saturating_add(self.active_codes.capacity() * size_of::<u32>())
            .saturating_add(
                self.resolved_runs.capacity() * size_of::<(HashedGermanStr, Option<usize>, u64)>(),
            )
            .saturating_add(pre_resolved_bytes)
            .saturating_add(self.cid_to_slot.capacity() * size_of::<u32>())
            .saturating_add(self.active_cids.capacity() * size_of::<u32>())
            .saturating_add(self.raw_entries.capacity() * size_of::<(u32, u64, u32)>())
            .saturating_add(self.compacted_accs.capacity() * size_of::<AccSlot>())
            .saturating_add(self.null_key_accs.capacity() * size_of::<AccSlot>())
            .saturating_add(self.best_codes.capacity() * size_of::<u32>())
            .saturating_add(self.direct_active_flags.capacity())
            .saturating_add(self.direct_accs.capacity() * size_of::<AccSlot>())
            .saturating_add(self.direct_best_codes.capacity() * size_of::<u32>())
    }

    /// Returns uncharged heap bytes for `WorkerState::allocated_bytes()`.
    ///
    /// Always `0` because every internal scratch buffer is pre-reserved and
    /// governed directly by [`Self::reservation`] against the query
    /// [`MemoryPool`], preventing double-charging.
    #[must_use]
    pub(crate) const fn allocated_bytes(&self) -> usize {
        0
    }

    /// Pre-reserves `additional_bytes` against `pool` before growing internal
    /// scratch buffers so oversized allocations fail cleanly before touching
    /// the heap.
    fn pre_reserve(
        &mut self,
        pool: &Arc<dyn MemoryPool>,
        additional_bytes: usize,
    ) -> DataFusionResult<()> {
        if additional_bytes == 0 {
            return Ok(());
        }
        let target = self.scratch_bytes().saturating_add(additional_bytes);
        let res = self.reservation.get_or_insert_with(|| {
            MemoryConsumer::new("VortexAggregateExec::pending_dict_pre_agg").register(pool)
        });
        if target > res.size() {
            res.try_grow(target - res.size())?;
        }
        Ok(())
    }

    /// Synchronizes [`Self::reservation`] with actual post-allocation buffer
    /// capacity so exact heap usage stays accounted.
    fn sync_reservation(&mut self, pool: &Arc<dyn MemoryPool>) -> DataFusionResult<()> {
        let actual = self.scratch_bytes();
        if actual == 0 {
            if let Some(res) = self.reservation.as_mut() {
                res.free();
            }
            return Ok(());
        }
        let res = self.reservation.get_or_insert_with(|| {
            MemoryConsumer::new("VortexAggregateExec::pending_dict_pre_agg").register(pool)
        });
        match actual.cmp(&res.size()) {
            Ordering::Greater => res.try_grow(actual - res.size())?,
            Ordering::Less => res.shrink(res.size() - actual),
            Ordering::Equal => {}
        }
        Ok(())
    }

    /// Attempts to absorb `seg` into cross-segment L1 dictionary pre-aggregation
    /// for `key_proj_col`.
    ///
    /// When the group key carries a [`CompactedDict`] and every aggregate can
    /// stream directly into `unique_values.len()`-sized slots (`COUNT(*)`,
    /// `COUNT`, `AVG`/`SUM` on primitive dictionaries, and `MIN`/`MAX` on sorted
    /// [`RetainedFlatDict`]s), accumulates directly by compacted group ID
    /// without allocating raw-dictionary-sized arrays. Otherwise dynamically
    /// admits raw-dictionary pre-aggregation via the query [`MemoryPool`],
    /// pre-reserving every buffer before allocating and cleanly falling back to
    /// row-wise ingestion if the pool rejects the pre-allocation.
    ///
    /// Returns `Ok(true)` if the segment was fully absorbed, or `Ok(false)` if
    /// the caller should fall back to row-wise ingestion (after flushing any
    /// prior pending dictionary).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if flushing a previous dictionary,
    /// decoding primitive dictionary values, reserving memory for an already
    /// active target, or unpacking FastLanes dictionary codes fails.
    pub(crate) fn try_ingest_segment(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        key_proj_col: usize,
        seg: &DecodedSegment,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<bool> {
        let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } = &seg.columns[key_proj_col]
        else {
            return Ok(false);
        };
        let is_count_star_only = aggs.iter().all(|a| matches!(a, AggKind::CountStar));
        let all_same_dict =
            !is_count_star_only && aggs_share_same_dict(aggs, seg, codes, *offset, codes_validity);
        if !(is_count_star_only || all_same_dict) {
            return Ok(false);
        }

        let same_target = self
            .target
            .as_ref()
            .is_some_and(|t| t.matches(values, compacted.as_ref(), is_count_star_only, aggs, seg));
        if !same_target {
            self.flush_into(state, aggs, scratch)?;
        }

        let pool = Arc::clone(scratch.shared_dicts.memory_pool());
        let off = *offset;
        let mut seg_nulls = 0u64;

        // Direct-compacted streaming mode: accumulate directly into
        // `unique_len`-sized arrays without allocating raw-dictionary arrays.
        if !is_count_star_only
            && let Some(comp) = compacted
            && (!same_target || self.target.as_ref().is_some_and(|t| t.direct_compacted))
            && let Some((direct_sources, num_bytes_aggs)) =
                prepare_direct_compacted_sources(aggs, seg, scratch)?
        {
            if !same_target {
                debug_assert!(self.active_codes.is_empty());
                debug_assert!(self.active_cids.is_empty());
            }
            let unique_len = comp.unique_values.len();
            let total_slots = unique_len.saturating_add(1);
            let num_aggs = aggs.len();
            let needed_accs = total_slots.saturating_mul(num_aggs);
            let needed_best = total_slots.saturating_mul(num_bytes_aggs);
            let max_active_cids = self
                .active_cids
                .len()
                .saturating_add(seg.len)
                .min(unique_len);

            let add_flags = total_slots.saturating_sub(self.direct_active_flags.capacity());
            let add_accs = needed_accs
                .saturating_sub(self.direct_accs.capacity())
                .saturating_mul(size_of::<AccSlot>());
            let add_best = needed_best
                .saturating_sub(self.direct_best_codes.capacity())
                .saturating_mul(size_of::<u32>());
            let add_cids = max_active_cids
                .saturating_sub(self.active_cids.capacity())
                .saturating_mul(size_of::<u32>());
            let add_bytes = add_flags
                .saturating_add(add_accs)
                .saturating_add(add_best)
                .saturating_add(add_cids);
            if let Err(err) = self.pre_reserve(&pool, add_bytes) {
                if matches!(err, DataFusionError::ResourcesExhausted(_)) && !same_target {
                    return Ok(false);
                }
                return Err(err);
            }

            if self.direct_active_flags.len() < total_slots {
                self.direct_active_flags
                    .reserve_exact(total_slots - self.direct_active_flags.len());
                self.direct_active_flags.resize(total_slots, 0);
            }
            if self.direct_accs.len() < needed_accs {
                self.direct_accs
                    .reserve_exact(needed_accs - self.direct_accs.len());
                self.direct_accs.resize(needed_accs, AccSlot::default());
            }
            if self.direct_best_codes.len() < needed_best {
                self.direct_best_codes
                    .reserve_exact(needed_best - self.direct_best_codes.len());
                self.direct_best_codes.resize(needed_best, u32::MAX);
            }
            if self.active_cids.capacity() < max_active_cids {
                self.active_cids
                    .reserve_exact(max_active_cids - self.active_cids.len());
            }
            self.sync_reservation(&pool)?;

            if !same_target {
                self.target = Some(PendingDictTarget::from_segment(
                    values,
                    Some(comp),
                    false,
                    Some(num_bytes_aggs),
                    aggs,
                    seg,
                ));
            }

            let remap = comp.remap.as_slice();
            assert!(
                u32::try_from(remap.len()).is_ok(),
                "compacted dictionary remap length fits in u32"
            );
            let readers: Vec<DirectAggReader<'_>> = direct_sources
                .iter()
                .map(|src| src.as_reader(remap.len()))
                .collect();

            let active_flags = &mut self.direct_active_flags[..total_slots];
            let active_cids = &mut self.active_cids;
            let direct_accs = &mut self.direct_accs[..needed_accs];
            let direct_best_codes = &mut self.direct_best_codes[..needed_best];

            let mut absorb_row = |raw_code: usize| {
                let cid = remap[raw_code];
                let slot = if cid == COMPACT_NULL_ID {
                    unique_len
                } else {
                    cid as usize
                };
                let base = slot * num_aggs;
                let bbase = slot * num_bytes_aggs;
                let row_accs = &mut direct_accs[base..base + num_aggs];
                let row_best = &mut direct_best_codes[bbase..bbase + num_bytes_aggs];
                if active_flags[slot] == 0 {
                    active_flags[slot] = 1;
                    init_direct_slot(
                        (slot < unique_len).then_some(cid),
                        aggs,
                        active_cids,
                        row_accs,
                        row_best,
                    );
                }
                for (acc, reader) in row_accs.iter_mut().zip(readers.iter()) {
                    match reader {
                        DirectAggReader::CountAllValid => {
                            acc.add_count(1);
                        }
                        DirectAggReader::CountMasked(validity) => {
                            if validity.value(raw_code) {
                                acc.add_count(1);
                            }
                        }
                        DirectAggReader::AvgI32(slice) => {
                            acc.lo =
                                (f64::from_bits(acc.lo) + f64::from(slice[raw_code])).to_bits();
                            acc.hi = acc.hi.wrapping_add(1);
                        }
                        DirectAggReader::AvgU32(slice) => {
                            acc.lo =
                                (f64::from_bits(acc.lo) + f64::from(slice[raw_code])).to_bits();
                            acc.hi = acc.hi.wrapping_add(1);
                        }
                        DirectAggReader::AvgI64(slice) => {
                            acc.lo = (f64::from_bits(acc.lo) + (slice[raw_code] as f64)).to_bits();
                            acc.hi = acc.hi.wrapping_add(1);
                        }
                        DirectAggReader::AvgU64(slice) => {
                            acc.lo = (f64::from_bits(acc.lo) + (slice[raw_code] as f64)).to_bits();
                            acc.hi = acc.hi.wrapping_add(1);
                        }
                        DirectAggReader::AvgF64(slice) => {
                            acc.lo = (f64::from_bits(acc.lo) + slice[raw_code]).to_bits();
                            acc.hi = acc.hi.wrapping_add(1);
                        }
                        DirectAggReader::AvgGeneric(values, validity) => {
                            if validity.is_none_or(|v| v.value(raw_code)) {
                                let v = read_prim_dict_f64(values, raw_code);
                                acc.lo = (f64::from_bits(acc.lo) + v).to_bits();
                                acc.hi = acc.hi.wrapping_add(1);
                            }
                        }
                        DirectAggReader::SumF64I32(slice) => {
                            acc.update_sum_f64(f64::from(slice[raw_code]));
                        }
                        DirectAggReader::SumF64U32(slice) => {
                            acc.update_sum_f64(f64::from(slice[raw_code]));
                        }
                        DirectAggReader::SumF64F64(slice) => {
                            acc.update_sum_f64(slice[raw_code]);
                        }
                        DirectAggReader::SumI64I32(slice) => {
                            acc.update_sum_i64(i64::from(slice[raw_code]));
                        }
                        DirectAggReader::SumI64U32(slice) => {
                            acc.update_sum_i64(i64::from(slice[raw_code]));
                        }
                        DirectAggReader::SumI64I64(slice) => {
                            acc.update_sum_i64(slice[raw_code]);
                        }
                        DirectAggReader::SumU64U32(slice) => {
                            acc.update_sum_u64(u64::from(slice[raw_code]));
                        }
                        DirectAggReader::SumU64U64(slice) => {
                            acc.update_sum_u64(slice[raw_code]);
                        }
                        DirectAggReader::SumGeneric(values, validity, output_type) => {
                            if validity.is_none_or(|v| v.value(raw_code)) {
                                match output_type {
                                    DataType::Float32 | DataType::Float64 => {
                                        acc.update_sum_f64(read_prim_dict_f64(values, raw_code));
                                    }
                                    DataType::UInt64 => {
                                        acc.update_sum_u64(read_prim_dict_u64(values, raw_code));
                                    }
                                    _ => {
                                        acc.update_sum_i64(read_prim_dict_i64(values, raw_code));
                                    }
                                }
                            }
                        }
                        DirectAggReader::SortedFlatMin(bi) => {
                            let raw_c32 = u32::try_from(raw_code).expect("dict code fits in u32");
                            let cur_best = &mut row_best[*bi];
                            if raw_c32 < *cur_best {
                                *cur_best = raw_c32;
                            }
                        }
                        DirectAggReader::SortedFlatMax(bi) => {
                            let raw_c32 = u32::try_from(raw_code).expect("dict code fits in u32");
                            let cur_best = &mut row_best[*bi];
                            if *cur_best == u32::MAX || raw_c32 > *cur_best {
                                *cur_best = raw_c32;
                            }
                        }
                    }
                }
            };

            if codes_validity.all_true() {
                visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, raw_code| {
                    absorb_row(raw_code);
                })?;
            } else {
                visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, raw_code| {
                    if codes_validity.value(off + r) {
                        absorb_row(raw_code);
                    } else {
                        seg_nulls += 1;
                    }
                })?;
            }

            if let Some(t) = self.target.as_mut() {
                t.null_count = t.null_count.saturating_add(seg_nulls);
            }
            return Ok(true);
        }

        // Standard count-array mode (compacted `CountStar`-only uses `unique_len`
        // slots; uncompacted / fallback compacted uses `raw_dict_len` slots),
        // dynamically admitted via `MemoryPool` without any hardcoded size cap.
        debug_assert!(!self.target.as_ref().is_some_and(|t| t.direct_compacted));
        if !same_target {
            debug_assert!(self.active_codes.is_empty());
            debug_assert!(self.active_cids.is_empty());
        }
        let count_len = if is_count_star_only && let Some(comp) = compacted {
            comp.unique_values.len()
        } else {
            compacted.as_ref().map_or(values.len(), |c| c.remap.len())
        };
        let max_active = self
            .active_codes
            .len()
            .saturating_add(seg.len)
            .min(count_len);
        let add_counts = count_len
            .saturating_sub(self.dict_counts.capacity())
            .saturating_mul(size_of::<u64>());
        let add_active = max_active
            .saturating_sub(self.active_codes.capacity())
            .saturating_mul(size_of::<u32>());
        if let Err(err) = self.pre_reserve(&pool, add_counts.saturating_add(add_active)) {
            if matches!(err, DataFusionError::ResourcesExhausted(_)) && !same_target {
                return Ok(false);
            }
            return Err(err);
        }

        if self.dict_counts.len() < count_len {
            self.dict_counts
                .reserve_exact(count_len - self.dict_counts.len());
            self.dict_counts.resize(count_len, 0);
        }
        if self.active_codes.capacity() < max_active {
            self.active_codes
                .reserve_exact(max_active - self.active_codes.len());
        }
        self.sync_reservation(&pool)?;

        if !same_target {
            self.target = Some(PendingDictTarget::from_segment(
                values,
                compacted.as_ref(),
                is_count_star_only,
                None,
                aggs,
                seg,
            ));
        }

        if is_count_star_only && let Some(comp) = compacted {
            let remap = comp.remap.as_slice();
            if codes_validity.all_true() {
                visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                    let cid = remap[code];
                    if cid == COMPACT_NULL_ID {
                        seg_nulls += 1;
                    } else {
                        let cu = cid as usize;
                        if self.dict_counts[cu] == 0 {
                            self.active_codes.push(cid);
                        }
                        self.dict_counts[cu] += 1;
                    }
                })?;
            } else {
                visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                    if codes_validity.value(off + r) {
                        let cid = remap[code];
                        if cid == COMPACT_NULL_ID {
                            seg_nulls += 1;
                        } else {
                            let cu = cid as usize;
                            if self.dict_counts[cu] == 0 {
                                self.active_codes.push(cid);
                            }
                            self.dict_counts[cu] += 1;
                        }
                    } else {
                        seg_nulls += 1;
                    }
                })?;
            }
        } else if codes_validity.all_true() {
            visit_dict_codes(codes, off, seg.len, scratch.ctx, |_, code| {
                if self.dict_counts[code] == 0 {
                    self.active_codes
                        .push(u32::try_from(code).expect("dict code fits in u32"));
                }
                self.dict_counts[code] += 1;
            })?;
        } else {
            visit_dict_codes(codes, off, seg.len, scratch.ctx, |r, code| {
                if codes_validity.value(off + r) {
                    if self.dict_counts[code] == 0 {
                        self.active_codes
                            .push(u32::try_from(code).expect("dict code fits in u32"));
                    }
                    self.dict_counts[code] += 1;
                } else {
                    seg_nulls += 1;
                }
            })?;
        }
        if let Some(t) = self.target.as_mut() {
            t.null_count = t.null_count.saturating_add(seg_nulls);
        }
        Ok(true)
    }

    /// Resets direct-compacted active flags and active compacted IDs so no
    /// stale compacted slots can leak into a subsequent dictionary or mode
    /// transition, even after an error during flush.
    fn reset_direct_compacted_state(&mut self, unique_len: usize) {
        for &cid in &self.active_cids {
            if let Some(flag) = self.direct_active_flags.get_mut(cid as usize) {
                *flag = 0;
            }
        }
        if let Some(flag) = self.direct_active_flags.get_mut(unique_len) {
            *flag = 0;
        }
        self.active_cids.clear();
    }

    /// Resets count-array and fallback-compacted scratch state (zeroing any
    /// remaining `dict_counts`, restoring `cid_to_slot` sentinels, and clearing
    /// all transient lists) so no stale state can survive across mode
    /// transitions or flush errors.
    fn reset_count_array_state(&mut self) {
        for &raw_c32 in &self.active_codes {
            if let Some(cnt) = self.dict_counts.get_mut(raw_c32 as usize) {
                *cnt = 0;
            }
        }
        for &cid in &self.active_cids {
            if let Some(slot) = self.cid_to_slot.get_mut(cid as usize) {
                *slot = u32::MAX;
            }
        }
        self.active_codes.clear();
        self.active_cids.clear();
        self.resolved_runs.clear();
        self.raw_entries.clear();
        self.compacted_accs.clear();
        self.null_key_accs.clear();
        self.best_codes.clear();
    }

    /// Flushes any accumulated cross-segment dictionary code counts or direct
    /// compacted accumulators into `state`, resolving each active dictionary
    /// entry **once per dictionary** instead of once per segment.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if dictionary decoding or memory
    /// reservation fails.
    pub(crate) fn flush_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        state.take_oom_err()?;
        let Some(target) = self.target.take() else {
            return Ok(());
        };
        if target.direct_compacted {
            let compacted = target
                .key_compacted
                .as_ref()
                .expect("direct_compacted target always carries key_compacted");
            let unique_len = compacted.unique_values.len();
            let res = self.flush_direct_compacted_into(state, &target, compacted, aggs, scratch);
            self.reset_direct_compacted_state(unique_len);
            return res;
        }
        if self.active_codes.is_empty() && target.null_count == 0 {
            self.reset_count_array_state();
            return Ok(());
        }
        if !target.is_count_star_only
            && let Some(compacted) = target.key_compacted.as_ref()
        {
            let res = self.flush_compacted_into(state, &target, compacted, aggs, scratch);
            if res.is_err() {
                self.reset_count_array_state();
            } else {
                self.active_codes.clear();
                self.active_cids.clear();
                self.raw_entries.clear();
                self.compacted_accs.clear();
                self.null_key_accs.clear();
                self.best_codes.clear();
            }
            return res;
        }
        let res = self.flush_raw_into(state, &target, aggs, scratch);
        if res.is_err() {
            self.reset_count_array_state();
        } else {
            self.active_codes.clear();
            self.resolved_runs.clear();
        }
        res
    }

    /// Flushes standard raw-code (or compacted `CountStar`-only) counts into
    /// `state`.
    fn flush_raw_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let key_vals_ref = match &target.key_compacted {
            Some(comp) if target.is_count_star_only => &comp.unique_values,
            _ => &target.key_values,
        };
        let dict_len = key_vals_ref.len();
        let is_dense = self.active_codes.len().saturating_mul(4) >= dict_len;
        let (dict_slot, dict, validity) = resolve_str_dict_for_flush(scratch, key_vals_ref)?;
        let hasher = scratch.hasher;
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();

        let pool = Arc::clone(scratch.shared_dicts.memory_pool());
        let needed_runs = self.active_codes.len().saturating_add(1);
        let add_runs = needed_runs
            .saturating_sub(self.resolved_runs.capacity())
            .saturating_mul(size_of::<(HashedGermanStr, Option<usize>, u64)>());
        self.pre_reserve(&pool, add_runs)?;
        self.resolved_runs.clear();
        if self.resolved_runs.capacity() < needed_runs {
            self.resolved_runs.reserve_exact(needed_runs);
        }
        self.sync_reservation(&pool)?;

        if is_dense {
            self.active_codes.clear();
            match &dict {
                BorrowedDict::Decoded(vbv) => {
                    let entry_hashes = vbv
                        .retained_flat_dict()
                        .and_then(RetainedFlatDict::entry_hashes);
                    for c in 0..dict_len {
                        let cnt = self.dict_counts[c];
                        if cnt == 0 {
                            continue;
                        }
                        self.dict_counts[c] = 0;
                        let c32 = u32::try_from(c).expect("dict code fits in u32");
                        let aidx = self.active_codes.len();
                        self.active_codes.push(c32);
                        let (gs, h) = if all_valid || validity.value(c) {
                            let bytes = vbv.bytes_at(c);
                            let hash = match entry_hashes {
                                Some(hashes) => hashes[c],
                                None => hash_opt_bytes(hasher, Some(bytes)),
                            };
                            (GermanStr::from_dict_entry(bytes, dict_slot, c32), hash)
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
                BorrowedDict::Compressed(comp) => {
                    for c in 0..dict_len {
                        let cnt = self.dict_counts[c];
                        if cnt == 0 {
                            continue;
                        }
                        self.dict_counts[c] = 0;
                        let c32 = u32::try_from(c).expect("dict code fits in u32");
                        let aidx = self.active_codes.len();
                        self.active_codes.push(c32);
                        let (gs, h) = if all_valid || validity.value(c) {
                            let tok = comp.token_bytes_at(c);
                            (
                                GermanStr::from_compressed_dict_entry(tok, dict_slot, c32),
                                hash_opt_bytes(hasher, Some(tok)),
                            )
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
                BorrowedDict::FrontCodedFingerprints(_) => {
                    unreachable!(
                        "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                    )
                }
            }
        } else {
            match &dict {
                BorrowedDict::Decoded(vbv) => {
                    let entry_hashes = vbv
                        .retained_flat_dict()
                        .and_then(RetainedFlatDict::entry_hashes);
                    for (aidx, &c32) in self.active_codes.iter().enumerate() {
                        let c = c32 as usize;
                        let cnt = self.dict_counts[c];
                        self.dict_counts[c] = 0;
                        let (gs, h) = if all_valid || validity.value(c) {
                            let bytes = vbv.bytes_at(c);
                            let hash = match entry_hashes {
                                Some(hashes) => hashes[c],
                                None => hash_opt_bytes(hasher, Some(bytes)),
                            };
                            (GermanStr::from_dict_entry(bytes, dict_slot, c32), hash)
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
                BorrowedDict::Compressed(comp) => {
                    for (aidx, &c32) in self.active_codes.iter().enumerate() {
                        let c = c32 as usize;
                        let cnt = self.dict_counts[c];
                        self.dict_counts[c] = 0;
                        let (gs, h) = if all_valid || validity.value(c) {
                            let tok = comp.token_bytes_at(c);
                            (
                                GermanStr::from_compressed_dict_entry(tok, dict_slot, c32),
                                hash_opt_bytes(hasher, Some(tok)),
                            )
                        } else {
                            (GermanStr::NULL, null_hash)
                        };
                        self.resolved_runs
                            .push((HashedGermanStr::new(gs, h), Some(aidx), cnt));
                    }
                }
                BorrowedDict::FrontCodedFingerprints(_) => {
                    unreachable!(
                        "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                    )
                }
            }
        }
        if target.null_count > 0 {
            self.resolved_runs.push((
                HashedGermanStr::new(GermanStr::NULL, null_hash),
                None,
                target.null_count,
            ));
        }
        if target.is_count_star_only {
            for &(hk, _, cnt) in &self.resolved_runs {
                state.ingest_count_run(hk, hk.hash, cnt, aggs, scratch.local_dicts, scratch.arena);
                state.take_oom_err()?;
            }
        } else {
            let add_outer = aggs
                .len()
                .saturating_sub(self.pre_resolved_aggs.capacity())
                .saturating_mul(size_of::<PreResolvedDictAgg>());
            let mut add_inner = 0usize;
            for (ai, kind) in aggs.iter().enumerate() {
                let needed = self
                    .active_codes
                    .len()
                    .saturating_mul(pre_resolved_agg_entry_bytes(kind));
                let cur = self
                    .pre_resolved_aggs
                    .get(ai)
                    .map_or(0, PreResolvedDictAgg::allocated_bytes);
                add_inner = add_inner.saturating_add(geometric_growth_delta(cur, needed));
            }
            self.pre_reserve(&pool, add_outer.saturating_add(add_inner))?;
            if self.pre_resolved_aggs.len() != aggs.len() {
                self.pre_resolved_aggs =
                    aggs.iter().map(PreResolvedDictAgg::new_for_kind).collect();
            }
            for ((pre, kind), vals_opt) in self
                .pre_resolved_aggs
                .iter_mut()
                .zip(aggs.iter())
                .zip(target.agg_values.iter())
            {
                pre.refill_for_values(kind, vals_opt.as_ref(), &self.active_codes, scratch)?;
            }
            self.sync_reservation(&pool)?;
            for &(hk, aidx_opt, cnt) in &self.resolved_runs {
                state.ingest_pre_resolved_dict_run(
                    (hk, hk.hash),
                    (aidx_opt, cnt),
                    aggs,
                    &self.pre_resolved_aggs,
                    scratch.local_dicts,
                    scratch.arena,
                );
                state.take_oom_err()?;
            }
        }
        Ok(())
    }

    /// Flushes direct-compacted streaming accumulators into `state`, resolving
    /// only the winning raw codes for sorted `FlatDict` `MIN`/`MAX` aggregates
    /// and emitting each active compacted group once per dictionary.
    fn flush_direct_compacted_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        compacted: &CompactedDict,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let unique_len = compacted.unique_values.len();
        let num_aggs = aggs.len();
        let num_bytes_aggs = target.num_direct_bytes_aggs;
        let null_slot_touched = self
            .direct_active_flags
            .get(unique_len)
            .copied()
            .unwrap_or(0)
            != 0;
        let has_null_key = null_slot_touched || target.null_count > 0;
        if self.active_cids.is_empty() && !has_null_key {
            return Ok(());
        }

        // Materialize winning `GermanStr` handles for sorted `FlatDict` MIN/MAX
        // aggregates without triggering `VarBinViewArray` canonicalization.
        if num_bytes_aggs > 0 {
            let mut bytes_agg_idx = 0usize;
            for (ai, (kind, vals_opt)) in aggs.iter().zip(target.agg_values.iter()).enumerate() {
                if !matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }) {
                    continue;
                }
                let vals = vals_opt
                    .as_ref()
                    .expect("direct sorted bytes agg carries values");
                let retained = extract_retained_flat_dict(vals)
                    .expect("direct sorted bytes agg is backed by RetainedFlatDict");
                let flat = retained.flat();
                let (dict_slot, _) = scratch
                    .shared_dicts
                    .get_or_decode_varbinview(vals, scratch.ctx)?;
                if (dict_slot as usize) >= scratch.local_dicts.len() {
                    *scratch.local_dicts = scratch.shared_dicts.snapshot();
                }
                for &cid in &self.active_cids {
                    let slot = cid as usize;
                    let winner = self.direct_best_codes[slot * num_bytes_aggs + bytes_agg_idx];
                    if winner != u32::MAX
                        && let Some(bytes) = flat.get_bytes(winner)
                    {
                        let gs = GermanStr::from_dict_entry(bytes, dict_slot, winner);
                        let (lo, hi) = gs.to_u64_pair();
                        self.direct_accs[slot * num_aggs + ai] = AccSlot { lo, hi };
                    }
                }
                if null_slot_touched {
                    let winner =
                        self.direct_best_codes[unique_len * num_bytes_aggs + bytes_agg_idx];
                    if winner != u32::MAX
                        && let Some(bytes) = flat.get_bytes(winner)
                    {
                        let gs = GermanStr::from_dict_entry(bytes, dict_slot, winner);
                        let (lo, hi) = gs.to_u64_pair();
                        self.direct_accs[unique_len * num_aggs + ai] = AccSlot { lo, hi };
                    }
                }
                bytes_agg_idx += 1;
            }
        }

        if target.null_count > 0 {
            let base = unique_len * num_aggs;
            if !null_slot_touched {
                for (ai, kind) in aggs.iter().enumerate() {
                    self.direct_accs[base + ai] = AccSlot::init(kind);
                }
            }
            for (ai, kind) in aggs.iter().enumerate() {
                if matches!(kind, AggKind::CountStar) {
                    self.direct_accs[base + ai].add_count(target.null_count);
                }
            }
        }

        let (dict_slot, dict, validity) =
            resolve_str_dict_for_flush(scratch, &compacted.unique_values)?;
        let hasher = scratch.hasher;
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();

        match &dict {
            BorrowedDict::Decoded(vbv) => {
                let entry_hashes = vbv
                    .retained_flat_dict()
                    .and_then(RetainedFlatDict::entry_hashes);
                for &cid in &self.active_cids {
                    let c = cid as usize;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let bytes = vbv.bytes_at(c);
                        let hash = match entry_hashes {
                            Some(hashes) => hashes[c],
                            None => hash_opt_bytes(hasher, Some(bytes)),
                        };
                        (GermanStr::from_dict_entry(bytes, dict_slot, cid), hash)
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    let base = c * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &self.direct_accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                    state.take_oom_err()?;
                }
            }
            BorrowedDict::Compressed(comp) => {
                for &cid in &self.active_cids {
                    let c = cid as usize;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let tok = comp.token_bytes_at(c);
                        (
                            GermanStr::from_compressed_dict_entry(tok, dict_slot, cid),
                            hash_opt_bytes(hasher, Some(tok)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    let base = c * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &self.direct_accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                    state.take_oom_err()?;
                }
            }
            BorrowedDict::FrontCodedFingerprints(_) => {
                unreachable!(
                    "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                )
            }
        }

        if has_null_key {
            let base = unique_len * num_aggs;
            state.ingest_pre_folded_accs(
                HashedGermanStr::new(GermanStr::NULL, null_hash),
                null_hash,
                &self.direct_accs[base..base + num_aggs],
                aggs,
                scratch.local_dicts,
                scratch.arena,
            );
            state.take_oom_err()?;
        }
        Ok(())
    }

    /// Folds raw dictionary code counts and co-located aggregates by
    /// `compacted_id = compacted.remap[raw_code]`, using zero-allocation lazy
    /// `OnPairCompressedView::cmp_rows_lazy` for `OnPair`-backed `MIN`/`MAX`
    /// byte aggregates and decoding only the single winning string per
    /// compacted group before probing L2.
    fn flush_compacted_into(
        &mut self,
        state: &mut WorkerKeyState<HashedGermanStr>,
        target: &PendingDictTarget,
        compacted: &CompactedDict,
        aggs: &[AggKind],
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<()> {
        let pool = Arc::clone(scratch.shared_dicts.memory_pool());
        let num_aggs = aggs.len();
        let unique_len = compacted.unique_values.len();
        let remap = compacted.remap.as_slice();
        let active_len = self.active_codes.len();

        let add_cid_map = unique_len
            .saturating_sub(self.cid_to_slot.capacity())
            .saturating_mul(size_of::<u32>());
        let add_active_cids = active_len
            .min(unique_len)
            .saturating_sub(self.active_cids.capacity())
            .saturating_mul(size_of::<u32>());
        let add_raw = active_len
            .saturating_sub(self.raw_entries.capacity())
            .saturating_mul(size_of::<(u32, u64, u32)>());
        self.pre_reserve(
            &pool,
            add_cid_map
                .saturating_add(add_active_cids)
                .saturating_add(add_raw),
        )?;

        if self.cid_to_slot.len() < unique_len {
            self.cid_to_slot
                .reserve_exact(unique_len - self.cid_to_slot.len());
            self.cid_to_slot.resize(unique_len, u32::MAX);
        }
        self.active_cids.clear();
        if self.active_cids.capacity() < active_len.min(unique_len) {
            self.active_cids.reserve_exact(active_len.min(unique_len));
        }
        self.raw_entries.clear();
        if self.raw_entries.capacity() < active_len {
            self.raw_entries.reserve_exact(active_len);
        }

        let mut has_null_key = target.null_count > 0;
        for &raw_c32 in &self.active_codes {
            let raw_c = raw_c32 as usize;
            let cnt = self.dict_counts[raw_c];
            self.dict_counts[raw_c] = 0;
            let cid = remap[raw_c];
            if cid == COMPACT_NULL_ID {
                has_null_key = true;
                self.raw_entries.push((raw_c32, cnt, COMPACT_NULL_ID));
            } else {
                let cu = cid as usize;
                let slot = if self.cid_to_slot[cu] == u32::MAX {
                    let s = u32::try_from(self.active_cids.len())
                        .expect("compacted group count fits in u32");
                    self.cid_to_slot[cu] = s;
                    self.active_cids.push(cid);
                    s
                } else {
                    self.cid_to_slot[cu]
                };
                self.raw_entries.push((raw_c32, cnt, slot));
            }
        }
        for &cid in &self.active_cids {
            self.cid_to_slot[cid as usize] = u32::MAX;
        }

        let num_groups = self.active_cids.len();
        let needed_compacted_accs = num_groups.saturating_mul(num_aggs);
        let add_compacted_accs = needed_compacted_accs
            .saturating_sub(self.compacted_accs.capacity())
            .saturating_mul(size_of::<AccSlot>());
        let add_null_key_accs = if has_null_key {
            num_aggs
                .saturating_sub(self.null_key_accs.capacity())
                .saturating_mul(size_of::<AccSlot>())
        } else {
            0
        };
        let add_best_codes = num_groups
            .saturating_sub(self.best_codes.capacity())
            .saturating_mul(size_of::<u32>());
        let add_pre_outer = num_aggs
            .saturating_sub(self.pre_resolved_aggs.capacity())
            .saturating_mul(size_of::<PreResolvedDictAgg>());
        self.pre_reserve(
            &pool,
            add_compacted_accs
                .saturating_add(add_null_key_accs)
                .saturating_add(add_best_codes)
                .saturating_add(add_pre_outer),
        )?;
        self.compacted_accs.clear();
        if self.compacted_accs.capacity() < needed_compacted_accs {
            self.compacted_accs.reserve_exact(needed_compacted_accs);
        }
        for _ in 0..num_groups {
            for kind in aggs {
                self.compacted_accs.push(AccSlot::init(kind));
            }
        }
        self.null_key_accs.clear();
        if has_null_key {
            if self.null_key_accs.capacity() < num_aggs {
                self.null_key_accs.reserve_exact(num_aggs);
            }
            for kind in aggs {
                self.null_key_accs.push(AccSlot::init(kind));
            }
            if target.null_count > 0 {
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::CountStar) {
                        self.null_key_accs[ai].add_count(target.null_count);
                    }
                }
            }
        }

        if self.pre_resolved_aggs.len() != num_aggs {
            self.pre_resolved_aggs = aggs.iter().map(PreResolvedDictAgg::new_for_kind).collect();
        }
        self.sync_reservation(&pool)?;
        for (ai, (kind, vals_opt)) in aggs.iter().zip(target.agg_values.iter()).enumerate() {
            if matches!(kind, AggKind::CountStar) {
                for &(_, cnt, slot) in &self.raw_entries {
                    if slot == COMPACT_NULL_ID {
                        self.null_key_accs[ai].add_count(cnt);
                    } else {
                        self.compacted_accs[(slot as usize) * num_aggs + ai].add_count(cnt);
                    }
                }
                continue;
            }
            if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. })
                && let Some(vals) = vals_opt.as_ref()
                && let Some(retained) = extract_retained_flat_dict(vals)
            {
                let flat = retained.flat();
                let is_min = matches!(kind, AggKind::MinBytes { .. });
                self.best_codes.clear();
                if self.best_codes.capacity() < num_groups {
                    self.best_codes.reserve_exact(num_groups);
                }
                self.best_codes.resize(num_groups, u32::MAX);
                let mut null_best_code = u32::MAX;
                if flat.is_sorted {
                    // Sorted FlatDict: lexicographical order equals code order,
                    // so min/max per compacted group requires zero byte reads.
                    if is_min {
                        for &(raw_c32, _, slot) in &self.raw_entries {
                            let cur_best = if slot == COMPACT_NULL_ID {
                                &mut null_best_code
                            } else {
                                &mut self.best_codes[slot as usize]
                            };
                            if raw_c32 < *cur_best {
                                *cur_best = raw_c32;
                            }
                        }
                    } else {
                        for &(raw_c32, _, slot) in &self.raw_entries {
                            let cur_best = if slot == COMPACT_NULL_ID {
                                &mut null_best_code
                            } else {
                                &mut self.best_codes[slot as usize]
                            };
                            if *cur_best == u32::MAX || raw_c32 > *cur_best {
                                *cur_best = raw_c32;
                            }
                        }
                    }
                } else {
                    for &(raw_c32, _, slot) in &self.raw_entries {
                        let cur_best = if slot == COMPACT_NULL_ID {
                            &mut null_best_code
                        } else {
                            &mut self.best_codes[slot as usize]
                        };
                        if *cur_best == u32::MAX {
                            *cur_best = raw_c32;
                        } else if let (Some(cand), Some(best)) =
                            (flat.get_bytes(raw_c32), flat.get_bytes(*cur_best))
                        {
                            let better = if is_min { cand < best } else { cand > best };
                            if better {
                                *cur_best = raw_c32;
                            }
                        }
                    }
                }
                let any_winner =
                    null_best_code != u32::MAX || self.best_codes.iter().any(|&w| w != u32::MAX);
                if any_winner {
                    let (dict_slot, _) = scratch
                        .shared_dicts
                        .get_or_decode_varbinview(vals, scratch.ctx)?;
                    if (dict_slot as usize) >= scratch.local_dicts.len() {
                        *scratch.local_dicts = scratch.shared_dicts.snapshot();
                    }
                    for (slot, &winner) in self.best_codes.iter().enumerate() {
                        if winner != u32::MAX
                            && let Some(bytes) = flat.get_bytes(winner)
                        {
                            let gs = GermanStr::from_dict_entry(bytes, dict_slot, winner);
                            let (lo, hi) = gs.to_u64_pair();
                            self.compacted_accs[slot * num_aggs + ai] = AccSlot { lo, hi };
                        }
                    }
                    if null_best_code != u32::MAX
                        && let Some(bytes) = flat.get_bytes(null_best_code)
                    {
                        let gs = GermanStr::from_dict_entry(bytes, dict_slot, null_best_code);
                        let (lo, hi) = gs.to_u64_pair();
                        self.null_key_accs[ai] = AccSlot { lo, hi };
                    }
                }
                continue;
            }
            if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. })
                && let Some(vals) = vals_opt.as_ref()
                && vals.as_opt::<OnPair>().is_some()
            {
                let view_opt = if let Some(seval) = scratch.shared_eval {
                    seval.get_or_build_onpair_view(vals, scratch.ctx)?
                } else if let Some(cache) = scratch.shared_dicts.onpair_cache() {
                    cache.get_or_try_build(vals, scratch.ctx)?
                } else {
                    CompressedOnPairDict::try_new(vals, scratch.ctx)?.map(Arc::new)
                };
                if let Some(view) = view_opt {
                    let is_min = matches!(kind, AggKind::MinBytes { .. });
                    let all_valid = view.all_valid();
                    self.best_codes.clear();
                    if self.best_codes.capacity() < num_groups {
                        self.best_codes.reserve_exact(num_groups);
                    }
                    self.best_codes.resize(num_groups, u32::MAX);
                    let mut null_best_code = u32::MAX;
                    for &(raw_c32, _, slot) in &self.raw_entries {
                        let raw_c = raw_c32 as usize;
                        if !all_valid && !view.is_valid(raw_c) {
                            continue;
                        }
                        let cur_best = if slot == COMPACT_NULL_ID {
                            &mut null_best_code
                        } else {
                            &mut self.best_codes[slot as usize]
                        };
                        if *cur_best == u32::MAX {
                            *cur_best = raw_c32;
                        } else {
                            let ord = view.cmp_rows_lazy(raw_c, *cur_best as usize);
                            let better = if is_min {
                                ord == Ordering::Less
                            } else {
                                ord == Ordering::Greater
                            };
                            if better {
                                *cur_best = raw_c32;
                            }
                        }
                    }
                    let mut reserve_bytes = 0usize;
                    let mut has_inline = false;
                    for &winner in &self.best_codes {
                        if winner != u32::MAX {
                            let len = view.decoded_row_len(winner as usize);
                            if len > INLINE_STR_MAX {
                                reserve_bytes = reserve_bytes.saturating_add(len);
                            } else if len > 0 {
                                has_inline = true;
                            }
                        }
                    }
                    if null_best_code != u32::MAX {
                        let len = view.decoded_row_len(null_best_code as usize);
                        if len > INLINE_STR_MAX {
                            reserve_bytes = reserve_bytes.saturating_add(len);
                        } else if len > 0 {
                            has_inline = true;
                        }
                    }
                    if has_inline {
                        reserve_bytes = reserve_bytes.saturating_add(INLINE_STR_MAX);
                    }
                    scratch.arena.reserve(reserve_bytes);
                    for (slot, &winner) in self.best_codes.iter().enumerate() {
                        if winner != u32::MAX {
                            let gs = view.decode_row_into_arena(winner as usize, scratch.arena);
                            let (lo, hi) = gs.to_u64_pair();
                            self.compacted_accs[slot * num_aggs + ai] = AccSlot { lo, hi };
                        }
                    }
                    if null_best_code != u32::MAX {
                        let gs = view.decode_row_into_arena(null_best_code as usize, scratch.arena);
                        let (lo, hi) = gs.to_u64_pair();
                        self.null_key_accs[ai] = AccSlot { lo, hi };
                    }
                    continue;
                }
            }
            if let Some(vals) = vals_opt.as_ref()
                && try_fold_compacted_prim_agg(
                    kind,
                    vals,
                    &self.raw_entries,
                    &mut self.compacted_accs,
                    &mut self.null_key_accs,
                    (num_aggs, ai),
                    scratch,
                )?
            {
                continue;
            }
            let needed_pre = self
                .active_codes
                .len()
                .saturating_mul(pre_resolved_agg_entry_bytes(kind));
            let cur_pre = self.pre_resolved_aggs[ai].allocated_bytes();
            self.pre_reserve(&pool, geometric_growth_delta(cur_pre, needed_pre))?;
            self.pre_resolved_aggs[ai].refill_for_values(
                kind,
                vals_opt.as_ref(),
                &self.active_codes,
                scratch,
            )?;
            self.sync_reservation(&pool)?;
            let pre = &self.pre_resolved_aggs[ai];
            let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
            for (aidx, &(_, cnt, slot)) in self.raw_entries.iter().enumerate() {
                if slot == COMPACT_NULL_ID {
                    self.null_key_accs[ai].update_from_pre_resolved_dict(pre, aidx, cnt, &store);
                } else {
                    self.compacted_accs[(slot as usize) * num_aggs + ai]
                        .update_from_pre_resolved_dict(pre, aidx, cnt, &store);
                }
            }
        }
        self.sync_reservation(&pool)?;

        let (dict_slot, dict, validity) =
            resolve_str_dict_for_flush(scratch, &compacted.unique_values)?;
        let hasher = scratch.hasher;
        let null_hash = hash_opt_bytes(hasher, None);
        let all_valid = validity.all_true();
        match &dict {
            BorrowedDict::Decoded(vbv) => {
                let entry_hashes = vbv
                    .retained_flat_dict()
                    .and_then(RetainedFlatDict::entry_hashes);
                for (slot, &cid) in self.active_cids.iter().enumerate() {
                    let c = cid as usize;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let bytes = vbv.bytes_at(c);
                        let hash = match entry_hashes {
                            Some(hashes) => hashes[c],
                            None => hash_opt_bytes(hasher, Some(bytes)),
                        };
                        (GermanStr::from_dict_entry(bytes, dict_slot, cid), hash)
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    let base = slot * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &self.compacted_accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                    state.take_oom_err()?;
                }
            }
            BorrowedDict::Compressed(comp) => {
                for (slot, &cid) in self.active_cids.iter().enumerate() {
                    let c = cid as usize;
                    let (gs, h) = if all_valid || validity.value(c) {
                        let tok = comp.token_bytes_at(c);
                        (
                            GermanStr::from_compressed_dict_entry(tok, dict_slot, cid),
                            hash_opt_bytes(hasher, Some(tok)),
                        )
                    } else {
                        (GermanStr::NULL, null_hash)
                    };
                    let base = slot * num_aggs;
                    state.ingest_pre_folded_accs(
                        HashedGermanStr::new(gs, h),
                        h,
                        &self.compacted_accs[base..base + num_aggs],
                        aggs,
                        scratch.local_dicts,
                        scratch.arena,
                    );
                    state.take_oom_err()?;
                }
            }
            BorrowedDict::FrontCodedFingerprints(_) => {
                unreachable!(
                    "FrontCodedFingerprints is only registered for FixedPlusStr key columns"
                )
            }
        }
        if has_null_key {
            state.ingest_pre_folded_accs(
                HashedGermanStr::new(GermanStr::NULL, null_hash),
                null_hash,
                &self.null_key_accs,
                aggs,
                scratch.local_dicts,
                scratch.arena,
            );
            state.take_oom_err()?;
        }
        self.active_codes.clear();
        self.active_cids.clear();
        Ok(())
    }
}

/// Folds `AVG` or `SUM` over a primitive dictionary values array directly from
/// its typed slice into `compacted_accs` (and `null_key_accs`), avoiding the
/// intermediate `PreResolvedDictAgg` vector copy.
///
/// Returns `Ok(true)` when handled directly, or `Ok(false)` to fall back to
/// [`PreResolvedDictAgg::refill_for_values`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if decoding the primitive dictionary values
/// fails.
fn try_fold_compacted_prim_agg(
    kind: &AggKind,
    vals: &vortex::array::ArrayRef,
    raw_entries: &[(u32, u64, u32)],
    compacted_accs: &mut [AccSlot],
    null_key_accs: &mut [AccSlot],
    (num_aggs, ai): (usize, usize),
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    let is_avg = matches!(kind, AggKind::Avg { .. });
    let sum_output_type = match kind {
        AggKind::Sum { output_type, .. } => Some(output_type),
        _ => None,
    };
    if !is_avg && sum_output_type.is_none() {
        return Ok(false);
    }
    let cached = scratch.dict_cache.get_or_decode_prim(vals, scratch.ctx)?;
    let all_valid = cached.validity.all_true();
    let validity = &cached.validity;

    if is_avg {
        macro_rules! fold_avg {
            ($slice:expr, $to_f64:expr) => {{
                let slice = $slice;
                if all_valid {
                    for &(raw_c32, cnt, slot) in raw_entries {
                        let v = ($to_f64)(slice[raw_c32 as usize]);
                        let acc = if slot == COMPACT_NULL_ID {
                            &mut null_key_accs[ai]
                        } else {
                            &mut compacted_accs[(slot as usize) * num_aggs + ai]
                        };
                        let prev = if acc.hi == 0 {
                            0.0
                        } else {
                            f64::from_bits(acc.lo)
                        };
                        acc.lo = (prev + v * (cnt as f64)).to_bits();
                        acc.hi = acc.hi.wrapping_add(cnt);
                    }
                } else {
                    for &(raw_c32, cnt, slot) in raw_entries {
                        let raw_c = raw_c32 as usize;
                        if !validity.value(raw_c) {
                            continue;
                        }
                        let v = ($to_f64)(slice[raw_c]);
                        let acc = if slot == COMPACT_NULL_ID {
                            &mut null_key_accs[ai]
                        } else {
                            &mut compacted_accs[(slot as usize) * num_aggs + ai]
                        };
                        let prev = if acc.hi == 0 {
                            0.0
                        } else {
                            f64::from_bits(acc.lo)
                        };
                        acc.lo = (prev + v * (cnt as f64)).to_bits();
                        acc.hi = acc.hi.wrapping_add(cnt);
                    }
                }
                return Ok(true);
            }};
        }
        match cached.values.ptype() {
            PType::I32 => fold_avg!(cached.values.as_slice::<i32>(), f64::from),
            PType::U32 => fold_avg!(cached.values.as_slice::<u32>(), f64::from),
            PType::I64 => fold_avg!(cached.values.as_slice::<i64>(), |v: i64| v as f64),
            PType::U64 => fold_avg!(cached.values.as_slice::<u64>(), |v: u64| v as f64),
            PType::F64 => fold_avg!(cached.values.as_slice::<f64>(), |v: f64| v),
            _ => return Ok(false),
        }
    }

    let Some(output_type) = sum_output_type else {
        return Ok(false);
    };
    match output_type {
        DataType::Float32 | DataType::Float64 => {
            macro_rules! fold_sum_f64 {
                ($slice:expr, $to_f64:expr) => {{
                    let slice = $slice;
                    if all_valid {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let v = ($to_f64)(slice[raw_c32 as usize]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_f64(v * (cnt as f64));
                        }
                    } else {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let raw_c = raw_c32 as usize;
                            if !validity.value(raw_c) {
                                continue;
                            }
                            let v = ($to_f64)(slice[raw_c]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_f64(v * (cnt as f64));
                        }
                    }
                    Ok(true)
                }};
            }
            match cached.values.ptype() {
                PType::I32 => fold_sum_f64!(cached.values.as_slice::<i32>(), f64::from),
                PType::U32 => fold_sum_f64!(cached.values.as_slice::<u32>(), f64::from),
                PType::I64 => fold_sum_f64!(cached.values.as_slice::<i64>(), |v: i64| v as f64),
                PType::U64 => fold_sum_f64!(cached.values.as_slice::<u64>(), |v: u64| v as f64),
                PType::F64 => fold_sum_f64!(cached.values.as_slice::<f64>(), |v: f64| v),
                _ => Ok(false),
            }
        }
        DataType::UInt64 => {
            macro_rules! fold_sum_u64 {
                ($slice:expr, $to_u64:expr) => {{
                    let slice = $slice;
                    if all_valid {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let v = ($to_u64)(slice[raw_c32 as usize]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_u64(v.wrapping_mul(cnt));
                        }
                    } else {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let raw_c = raw_c32 as usize;
                            if !validity.value(raw_c) {
                                continue;
                            }
                            let v = ($to_u64)(slice[raw_c]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_u64(v.wrapping_mul(cnt));
                        }
                    }
                    Ok(true)
                }};
            }
            match cached.values.ptype() {
                PType::U32 => fold_sum_u64!(cached.values.as_slice::<u32>(), u64::from),
                PType::U64 => fold_sum_u64!(cached.values.as_slice::<u64>(), |v: u64| v),
                _ => Ok(false),
            }
        }
        _ => {
            macro_rules! fold_sum_i64 {
                ($slice:expr, $to_i64:expr) => {{
                    let slice = $slice;
                    if all_valid {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let v = ($to_i64)(slice[raw_c32 as usize]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_i64(v.wrapping_mul(cnt.cast_signed()));
                        }
                    } else {
                        for &(raw_c32, cnt, slot) in raw_entries {
                            let raw_c = raw_c32 as usize;
                            if !validity.value(raw_c) {
                                continue;
                            }
                            let v = ($to_i64)(slice[raw_c]);
                            let acc = if slot == COMPACT_NULL_ID {
                                &mut null_key_accs[ai]
                            } else {
                                &mut compacted_accs[(slot as usize) * num_aggs + ai]
                            };
                            acc.update_sum_i64(v.wrapping_mul(cnt.cast_signed()));
                        }
                    }
                    Ok(true)
                }};
            }
            match cached.values.ptype() {
                PType::I32 => fold_sum_i64!(cached.values.as_slice::<i32>(), i64::from),
                PType::U32 => fold_sum_i64!(cached.values.as_slice::<u32>(), i64::from),
                PType::I64 => fold_sum_i64!(cached.values.as_slice::<i64>(), |v: i64| v),
                _ => Ok(false),
            }
        }
    }
}

/// Returns `true` when every non-`CountStar` aggregate in `aggs` reads from a
/// [`VortexColumn::Dict`] sharing the exact same `codes` buffer, `offset`, and
/// `codes_validity` as the group key's dictionary column.
fn aggs_share_same_dict(
    aggs: &[AggKind],
    seg: &DecodedSegment,
    key_codes: &DictCodes,
    key_offset: usize,
    key_validity: &vortex::mask::Mask,
) -> bool {
    for agg in aggs {
        let proj_col = match agg {
            AggKind::CountStar => continue,
            AggKind::Count { proj_col, .. }
            | AggKind::Sum { proj_col, .. }
            | AggKind::Avg { proj_col, .. }
            | AggKind::Min { proj_col, .. }
            | AggKind::Max { proj_col, .. }
            | AggKind::MinBytes { proj_col, .. }
            | AggKind::MaxBytes { proj_col, .. } => *proj_col,
        };
        let VortexColumn::Dict {
            codes,
            codes_validity,
            compacted: None,
            offset,
            ..
        } = &seg.columns[proj_col]
        else {
            return false;
        };
        if !codes.same_source(key_codes) || *offset != key_offset || codes_validity != key_validity
        {
            return false;
        }
    }
    true
}

/// Borrowed reconciliation lifetime context for decoding mixed compressed
/// `OnPair` [`GermanStr`] entries back into canonical UTF-8 in a worker's arena.
pub(crate) struct RedecodeCtx<'a, 'b> {
    /// Frozen shared dictionary store and arenas.
    pub(crate) store: &'b StrStore<'a>,
    /// Reusable `OnPair` single-entry output decoder.
    pub(crate) decoder: &'b mut StrOutputDecoder,
    /// Destination worker string arena receiving decoded UTF-8 bytes.
    pub(crate) arena: &'b mut StrArena,
    /// Arena identifier tagged onto decoded [`GermanStr`] values.
    pub(crate) arena_id: u16,
    /// Shared byte hasher for recomputing canonical UTF-8 hashes.
    pub(crate) hasher: &'b LocalByteHasher,
}

impl RedecodeCtx<'_, '_> {
    /// Re-decodes compressed `OnPair` keys inside one [`PartitionScatter`] block
    /// belonging to partition `p`, staging only rows that change partition.
    ///
    /// # Errors
    ///
    /// Propagates decompression errors and destination backing refusals.
    pub(super) fn redecode_scatter_block<K: GroupKey>(
        &mut self,
        p: usize,
        plan: PartitionPlan,
        sp: &mut PartitionScatter<K>,
        stage: &mut super::worker::RedecodeStage<PartitionScatter<K>>,
        tracked: &mut super::super::memory::TrackedReservation,
    ) -> DataFusionResult<()> {
        let mut any_moved = false;
        let mut kept_keys = Vec::new();
        let mut kept_run_lens = Vec::new();
        let mut kept_cols: Vec<TypedScatterCol> = Vec::new();
        let has_rle = !sp.run_lens.is_empty();
        for i in 0..sp.keys.len() {
            let k = sp.keys[i];
            let (new_k, new_h, changed) = k.redecode_compressed(
                self.store,
                self.decoder,
                self.arena,
                self.arena_id,
                self.hasher,
            )?;
            let dst_p = if changed {
                plan.partition_for_hash(new_h)
            } else {
                p
            };
            if dst_p != p {
                if !any_moved {
                    tracked.reserve_list(&mut kept_keys, sp.keys.len())?;
                    tracked.reserve_list(&mut kept_run_lens, sp.run_lens.len())?;
                    tracked.try_grow_to(tracked.reserved() + size_of_val(sp.cols.as_slice()))?;
                    kept_keys.extend_from_slice(&sp.keys[..i]);
                    if has_rle {
                        kept_run_lens.extend_from_slice(&sp.run_lens[..i]);
                    }
                    kept_cols = sp
                        .cols
                        .iter()
                        .map(TypedScatterCol::new_empty_like)
                        .collect();
                    for col in &mut kept_cols {
                        col.reserve_redecode(sp.keys.len(), tracked)?;
                    }
                    for r in 0..i {
                        for (ci, col) in kept_cols.iter_mut().enumerate() {
                            col.push_row_from(&sp.cols[ci], r, tracked)?;
                        }
                    }
                    any_moved = true;
                }
                if stage.is_vacant(dst_p) {
                    tracked.try_grow_to(tracked.reserved() + size_of_val(sp.cols.as_slice()))?;
                }
                let dest = stage.destination(dst_p, || PartitionScatter {
                    keys: Vec::new(),
                    run_lens: Vec::new(),
                    cols: sp
                        .cols
                        .iter()
                        .map(TypedScatterCol::new_empty_like)
                        .collect(),
                    depot: sp.depot.clone(),
                });
                tracked.reserve_list(&mut dest.keys, 1)?;
                dest.keys.push(new_k);
                if has_rle {
                    tracked.reserve_list(&mut dest.run_lens, 1)?;
                    dest.run_lens.push(sp.run_lens[i]);
                }
                for (ci, col) in dest.cols.iter_mut().enumerate() {
                    col.reserve_redecode(1, tracked)?;
                    col.push_row_from(&sp.cols[ci], i, tracked)?;
                }
            } else if any_moved {
                kept_keys.push(new_k);
                if has_rle {
                    kept_run_lens.push(sp.run_lens[i]);
                }
                for (ci, col) in kept_cols.iter_mut().enumerate() {
                    col.push_row_from(&sp.cols[ci], i, tracked)?;
                }
            } else if changed {
                sp.keys[i] = new_k;
            }
        }
        if any_moved && kept_keys.is_empty() {
            // The directory still owns the column layout, but no row backing.
            sp.keys = Vec::new();
            sp.run_lens = Vec::new();
            for col in &mut sp.cols {
                *col = col.new_empty_like();
            }
        } else if any_moved {
            sp.keys = kept_keys;
            sp.run_lens = kept_run_lens;
            sp.cols = kept_cols;
        }
        Ok(())
    }
}
