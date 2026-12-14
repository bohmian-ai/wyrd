//! Pass-2 live-code countwalk transforms, deferred `MIN`/`MAX`, and cross-file
//! group merging for `oracle/fused/dictionary/`.
//!
//! After [`super::front_light::SliceCodeCounter`] counts selected codes in Pass
//! 1, [`DictGroupAccumulator::consume_live_codes`] walks **only** live codes
//! (`count > 0`):
//! - Evaluates any eligible typed `PhysicalExpr` (`LOWER`, `UPPER`, `CAST`,
//!   etc.) on a compact 1-column Arrow `RecordBatch` containing ONLY live code
//!   strings, so unselected fallible values never trigger errors while selected
//!   fallible values preserve exact DataFusion errors.
//! - Tracks `MIN(col)` / `MAX(col)` as a deferred `(dict_slot, code)` locator
//!   backed by [`DictRegistry`] (`O(1)` integer code comparison within a sorted
//!   [`FlatDict`]; exact byte comparison across slices without copying bytes
//!   until final output emission).
//! - Merges cross-file groups by 64-bit hash plus exact byte equality via
//!   [`GroupKeyTable`], never treating slice-local codes as global identities.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BinaryViewBuilder, BooleanArray,
    Date32Array, Date64Array, Float32Array, Float64Array, Float64Builder, Int8Array, Int16Array,
    Int32Array, Int32Builder, Int64Array, Int64Builder, LargeBinaryArray, LargeBinaryBuilder,
    LargeStringArray, LargeStringBuilder, NullBufferBuilder, StringArray, StringBuilder,
    StringViewArray, StringViewBuilder, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt32Builder, UInt64Array, UInt64Builder, new_null_array,
};
use arrow::buffer::{Buffer, OffsetBuffer};
use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef, TimeUnit};
use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
use datafusion::physical_expr_common::binary_view_map::{FlatTagTable, prefetch_slice_element};
use datafusion::scalar::ScalarValue;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::VarBinViewArray;
use vortex::mask::Mask;

use super::DictWorkDiagnosticCounts;
use super::front_light::SliceCodeCounter;
use crate::oracle::fused::keys::strings::{
    BYTE_HASHER_SEED, INLINE_STR_MAX, STRING_ARENA_SLAB_BYTES, StringArena,
};
use crate::oracle::fused::keys::{GroupKey, GroupKeyTable};
use crate::oracle::fused::memory::{FusedReservation, estimate_flat_tag_table_bytes};
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::oracle::hash_partition::table_hash;
use crate::oracle::memory::{RegionDepot, oracle_region_depot};
use crate::oracle::vortex_engine::dict_eval::{
    NativeKernel, PrefixDelimPattern, detect_native_kernel, extract_prefix_delim_bytes,
    utf8_char_len,
};
use crate::storage::file_cache::RetainedFlatDict;

/// Length metric computed over the grouped string/binary column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LengthMetric {
    /// Unicode scalar value count (`LENGTH` / `CHAR_LENGTH` / `CHARACTER_LENGTH`).
    CharLength,
    /// Raw byte length (`OCTET_LENGTH` / `BYTE_LENGTH`).
    ByteLength,
}

/// Supported aggregate operations in [`crate::oracle::fused::FusedDictGroupExec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DictGroupAggKind {
    /// `COUNT(*)` or `COUNT(<non-null literal>)`.
    CountStar,
    /// `COUNT(source_col)` counting non-null values of the grouped string column.
    CountSameCol,
    /// `MIN(source_col)` deferred over dictionary codes when dictionary-encoded.
    MinSameCol {
        /// Exact Arrow output type (`Utf8`, `Utf8View`, `LargeUtf8`, `Binary`, etc.).
        data_type: DataType,
    },
    /// `MAX(source_col)` deferred over dictionary codes when dictionary-encoded.
    MaxSameCol {
        /// Exact Arrow output type (`Utf8`, `Utf8View`, `LargeUtf8`, `Binary`, etc.).
        data_type: DataType,
    },
    /// `AVG(length(source_col))` or `AVG(octet_length(source_col))` folded once
    /// per live dictionary code as `(sum_len += len * freq, cnt += freq)`.
    AvgLengthSameCol {
        /// Whether to measure Unicode character count or raw byte length.
        metric: LengthMetric,
    },
    /// `SUM(length(source_col))` or `SUM(octet_length(source_col))` folded once
    /// per live dictionary code as `sum_len += len * freq`.
    SumLengthSameCol {
        /// Whether to measure Unicode character count or raw byte length.
        metric: LengthMetric,
        /// Exact Arrow output type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
    },
    /// `MIN(length(source_col))` or `MIN(octet_length(source_col))` folded once
    /// per live dictionary code.
    MinLengthSameCol {
        /// Whether to measure Unicode character count or raw byte length.
        metric: LengthMetric,
        /// Exact Arrow output type (`Int32`, `Int64`, `UInt32`, `UInt64`, or `Float64`).
        output_type: DataType,
    },
    /// `MAX(length(source_col))` or `MAX(octet_length(source_col))` folded once
    /// per live dictionary code.
    MaxLengthSameCol {
        /// Whether to measure Unicode character count or raw byte length.
        metric: LengthMetric,
        /// Exact Arrow output type (`Int32`, `Int64`, `UInt32`, `UInt64`, or `Float64`).
        output_type: DataType,
    },
}

/// Emission parameters for [`DictGroupAccumulator::emit_batch_with_reservation`].
pub(crate) struct EmitBatchOpts<'a> {
    /// Exact Arrow output schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// Exact Arrow output [`DataType`] of the group key column.
    pub(crate) key_output_type: &'a DataType,
    /// Aggregate output mode (`Single`, `Partial`, or `Final`).
    pub(crate) output_mode: AggregateOutputMode,
    /// Optional count-descending Top-K contract.
    pub(crate) top_k: Option<DictTopKSpec>,
    /// Optional `HAVING COUNT(*) >= min_count` lower bound applied before
    /// materializing output key strings and deferred `MIN`/`MAX` extrema.
    pub(crate) having_count_floor: Option<DictHavingCountFloor>,
    /// Optional REQ-011 work-diagnostic counters.
    pub(crate) work_diag: Option<&'a DictWorkDiagnosticCounts>,
}

/// Typed `HAVING COUNT(*) >= min_count` (or `> N`, encoded as `>= N + 1`)
/// predicate pushed from an enclosing `FilterExec` above
/// [`crate::oracle::fused::FusedDictGroupExec`].
///
/// Filters out non-qualifying groups after final cross-worker count merging
/// and before materializing output key strings, deferred `MIN`/`MAX`
/// dictionary locators, or Top-K heaps. Never applied in
/// [`AggregateOutputMode::Partial`], where partial counts can still increase
/// across workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DictHavingCountFloor {
    /// Index into `FusedDictGroupSpec::aggs` of the `COUNT(*)` / `COUNT(col)`
    /// aggregate checked against [`Self::min_count`].
    pub(crate) count_agg_idx: usize,
    /// Inclusive lower bound (`count >= min_count`). A strict SQL predicate
    /// `COUNT(*) > N` is encoded as `min_count = N.saturating_add(1)`.
    pub(crate) min_count: u64,
}

/// Typed count-descending Top-K contract pushed from an enclosing
/// `SortExec(ORDER BY count DESC [, key ASC|DESC [NULLS FIRST|LAST]], fetch = limit + offset)`.
///
/// Selects at most `limit` winning groups in exact `(count DESC, key_tie_break)`
/// order BEFORE materializing output Arrow strings. Never applied in
/// [`AggregateOutputMode::Partial`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DictTopKSpec {
    /// Maximum number of groups to retain (`limit + offset`).
    pub(crate) limit: usize,
    /// Index into `FusedDictGroupSpec::aggs` of the `COUNT(*)` / `COUNT(col)`
    /// aggregate driving the primary descending sort.
    pub(crate) count_agg_idx: usize,
    /// Optional secondary key tie-break `(descending, nulls_first)`.
    /// `None` uses deterministic `(false, false)` (`key ASC NULLS LAST`).
    pub(crate) key_tie_break: Option<(bool, bool)>,
}

impl DictGroupAggKind {
    /// Returns the number of Arrow output columns emitted by this aggregate in
    /// `mode` (`AvgLengthSameCol` emits `[count: UInt64, sum: Float64]` in
    /// [`AggregateOutputMode::Partial`]; all others emit 1 column).
    #[inline]
    #[must_use]
    pub(crate) const fn output_col_count(&self, mode: AggregateOutputMode) -> usize {
        match (self, mode) {
            (Self::AvgLengthSameCol { .. }, AggregateOutputMode::Partial) => 2,
            _ => 1,
        }
    }

    /// Returns the exact Arrow [`DataType`]s emitted by this aggregate in
    /// `mode`.
    #[must_use]
    pub(crate) fn output_types(&self, mode: AggregateOutputMode) -> Vec<DataType> {
        match (self, mode) {
            (Self::CountStar | Self::CountSameCol, _) => vec![DataType::Int64],
            (Self::MinSameCol { data_type } | Self::MaxSameCol { data_type }, _) => {
                vec![data_type.clone()]
            }
            (Self::AvgLengthSameCol { .. }, AggregateOutputMode::Partial) => {
                vec![DataType::UInt64, DataType::Float64]
            }
            (Self::AvgLengthSameCol { .. }, _) => vec![DataType::Float64],
            (
                Self::SumLengthSameCol { output_type, .. }
                | Self::MinLengthSameCol { output_type, .. }
                | Self::MaxLengthSameCol { output_type, .. },
                _,
            ) => vec![output_type.clone()],
        }
    }
}

/// Pinned dictionary value storage for one Vortex `Dict` slice, supporting
/// zero-copy [`RetainedFlatDict`] (all-valid), nullable [`VarBinViewArray`]
/// dictionaries, and 16-byte-per-code front-coded fingerprint tables
/// ([`crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry`]).
#[derive(Clone)]
pub(crate) enum DictValuesSlice {
    /// Zero-copy all-valid [`RetainedFlatDict`] (supports O(1) sorted code
    /// comparison for deferred `MIN`/`MAX`).
    Flat(RetainedFlatDict),
    /// Decoded Vortex [`VarBinViewArray`] dictionary with pre-evaluated entry
    /// validity mask.
    VarBinView {
        /// Underlying dictionary values array.
        values: VarBinViewArray,
        /// Per-code validity mask (`false` entries denote SQL `NULL`).
        validity: Mask,
    },
    /// Governed 16-byte-per-code front-coded fingerprint table retaining the
    /// raw encoded source handle and its [`MemoryReservation`] for deferred
    /// single-block exact-byte resolution without expanding full string
    /// payloads or allocating dummy `VarBinView` views.
    FrontCodedFingerprints(Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>),
}

impl DictValuesSlice {
    /// Returns the number of entries in this dictionary slice.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Flat(retained) => retained.flat().len(),
            Self::VarBinView { values, .. } => values.len(),
            Self::FrontCodedFingerprints(entry) => entry.table.len(),
        }
    }

    /// Returns the heap bytes owned by a decoded non-`FlatDict`
    /// [`Self::VarBinView`] dictionary (`0` for shared file-cache
    /// [`Self::Flat`] dictionaries and [`Self::FrontCodedFingerprints`]
    /// entries, which retain their own governed `MemoryReservation`).
    #[inline]
    #[must_use]
    pub(crate) fn owned_heap_bytes(&self) -> usize {
        match self {
            Self::Flat(_) | Self::FrontCodedFingerprints(_) => 0,
            Self::VarBinView { values, validity } => {
                let data_bytes: usize = values
                    .data_buffers()
                    .iter()
                    .map(vortex::array::buffer::BufferHandle::len)
                    .sum();
                let views_bytes = values.len().saturating_mul(16);
                let validity_bytes = match validity {
                    Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
                    Mask::Values(_) => values.len().div_ceil(8),
                };
                data_bytes
                    .saturating_add(views_bytes)
                    .saturating_add(validity_bytes)
            }
        }
    }

    /// Returns `true` when dictionary codes are strictly lexicographically
    /// sorted (`code_a < code_b` implies `val_a < val_b`).
    #[inline]
    #[must_use]
    pub(crate) fn is_sorted(&self) -> bool {
        match self {
            Self::Flat(retained) => retained.flat().is_sorted,
            Self::VarBinView { .. } | Self::FrontCodedFingerprints(_) => false,
        }
    }

    /// Returns the lazily cached per-entry 64-bit hashes when this slice is
    /// backed by a non-null cache-resident [`FlatDict`], avoiding per-query
    /// re-hashing of dictionary payloads.
    ///
    /// Returns `None` when the dictionary contains `NULL` entries so callers
    /// take the validity-checked path and route `NULL` dictionary codes to the
    /// `NULL` group.
    #[inline]
    #[must_use]
    pub(crate) fn entry_hashes(&self) -> Option<&[u64]> {
        match self {
            Self::Flat(retained) if !retained.has_nulls() => retained.entry_hashes(),
            Self::Flat(_) | Self::VarBinView { .. } | Self::FrontCodedFingerprints(_) => None,
        }
    }

    /// Returns a tagged pointer/length identity triple for deduplicating
    /// identical dictionary slices inside [`DictRegistry`] and across
    /// consecutive spans in worker-retained code counters.
    #[inline]
    #[must_use]
    pub(crate) fn identity_key(&self) -> (u8, usize, usize) {
        match self {
            Self::Flat(retained) => {
                let f = retained.flat();
                (0, std::ptr::from_ref(f) as usize, f.len())
            }
            Self::VarBinView { values, .. } => (1, values.views().as_ptr() as usize, values.len()),
            Self::FrontCodedFingerprints(entry) => {
                (2, Arc::as_ptr(entry) as usize, entry.table.len())
            }
        }
    }

    /// Returns `Ok(true)` when `code` refers to a valid (non-null) dictionary
    /// entry, `Ok(false)` when it refers to a SQL `NULL` entry, or `Err` if
    /// `code` is out of bounds.
    ///
    /// Checks only the validity bitmap for nullable `VarBinView` and
    /// fingerprint dictionaries without reading or copying string bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds.
    #[inline]
    pub(crate) fn is_valid(&self, code: u32) -> DataFusionResult<bool> {
        let idx = code as usize;
        match self {
            Self::Flat(retained) => {
                let len = retained.flat().len();
                if idx >= len {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={len}"
                    )));
                }
                Ok(retained.is_valid(code))
            }
            Self::VarBinView { values, validity } => {
                if idx >= values.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        values.len()
                    )));
                }
                Ok(validity.value(idx))
            }
            Self::FrontCodedFingerprints(entry) => {
                let len = entry.table.len();
                if idx >= len {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={len}"
                    )));
                }
                Ok(entry.table.is_valid(code))
            }
        }
    }

    /// Prefetches the metadata offset/view/fingerprint entry for `code` into
    /// L1 cache to hide dictionary lookup latency during software-pipelined
    /// loops.
    #[inline]
    pub(crate) fn prefetch_code(&self, code: u32) {
        let idx = code as usize;
        match self {
            Self::Flat(retained) => {
                let offsets = &retained.flat().offsets;
                if idx < offsets.len() {
                    prefetch_slice_element(offsets, idx);
                }
            }
            Self::VarBinView { values, .. } => {
                let views = values.views();
                if idx < views.len() {
                    prefetch_slice_element(views, idx);
                }
            }
            Self::FrontCodedFingerprints(entry) => {
                let fps = entry.table.fingerprints();
                if idx < fps.len() {
                    prefetch_slice_element(fps, idx);
                }
            }
        }
    }

    /// Returns `Ok(Some(bytes))` for a valid entry at `code`, `Ok(None)` when
    /// `code` refers to a `NULL` dictionary entry, or `Err` if `code` is out
    /// of bounds or requires scratch-based front-coded resolution.
    ///
    /// Borrows zero-copy bytes for both [`Self::Flat`] and [`Self::VarBinView`]
    /// without allocating or copying string payloads.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds or
    /// called on [`Self::FrontCodedFingerprints`].
    #[inline]
    pub(crate) fn get_opt_bytes(&self, code: u32) -> DataFusionResult<Option<&[u8]>> {
        match self {
            Self::Flat(retained) => {
                let flat = retained.flat();
                let bytes = flat.get_bytes(code).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        flat.len()
                    ))
                })?;
                if !retained.is_valid(code) {
                    return Ok(None);
                }
                Ok(Some(bytes))
            }
            Self::VarBinView { values, validity } => {
                let idx = code as usize;
                if idx >= values.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        values.len()
                    )));
                }
                if !validity.value(idx) {
                    return Ok(None);
                }
                Ok(Some(
                    crate::oracle::vortex_engine::german_str::varbinview_bytes_at(values, idx),
                ))
            }
            Self::FrontCodedFingerprints(_) => Err(DataFusionError::Internal(
                "front-coded fingerprint dictionary requires scratch-based byte resolution".into(),
            )),
        }
    }

    /// Returns the raw byte length (`octet_length`) of dictionary entry `code`
    /// in `O(1)` without reading string payload bytes (`Ok(None)` when `code`
    /// refers to a `NULL` dictionary entry).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds or
    /// called on [`Self::FrontCodedFingerprints`].
    #[inline]
    pub(crate) fn byte_len(&self, code: u32) -> DataFusionResult<Option<u64>> {
        match self {
            Self::Flat(retained) => {
                let flat = retained.flat();
                let len = flat.byte_len(code).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        flat.len()
                    ))
                })?;
                if !retained.is_valid(code) {
                    return Ok(None);
                }
                Ok(Some(u64::try_from(len).unwrap_or(u64::MAX)))
            }
            Self::VarBinView { values, validity } => {
                let idx = code as usize;
                if idx >= values.len() {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        values.len()
                    )));
                }
                if !validity.value(idx) {
                    return Ok(None);
                }
                Ok(Some(u64::from(values.views()[idx].len())))
            }
            Self::FrontCodedFingerprints(entry) => {
                let idx = code as usize;
                let len = entry.table.len();
                if idx >= len {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={len}"
                    )));
                }
                Ok(entry
                    .byte_len(idx)
                    .map(|l| u64::try_from(l).unwrap_or(u64::MAX)))
            }
        }
    }

    /// Returns the Unicode scalar value count (`char_length`) of dictionary
    /// entry `code`, using an `O(1)` ASCII fast path (`bytes.len()`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds.
    #[inline]
    pub(crate) fn char_len(&self, code: u32) -> DataFusionResult<Option<u64>> {
        let Some(bytes) = self.get_opt_bytes(code)? else {
            return Ok(None);
        };
        let char_count = crate::oracle::vortex_engine::dict_eval::utf8_char_len(bytes);
        Ok(Some(u64::try_from(char_count).unwrap_or(u64::MAX)))
    }
}

/// Reusable flat generation-stamped dictionary-slot remap scratch shared across
/// radix partition merges on one worker.
///
/// Maps `(src_idx, src_slot) -> dst_slot` (and tracks participating source
/// dictionaries during partition footprint sizing) in `O(1)` without allocating
/// per-partition `Vec`s or clearing untouched slots between partitions. Each
/// partition advances [`Self::generation`]; an entry `(gen, dst_slot)` is live
/// iff `gen == self.generation`.
#[derive(Default)]
pub(crate) struct MergeSlotRemapScratch {
    /// Per-source starting offset into [`Self::slots`] (`sources.len()` entries).
    source_offsets: Vec<usize>,
    /// Flat `(generation, dst_slot)` remap table sized to the sum of
    /// `src.registry.dicts().len()` across all `sources`.
    slots: Vec<(u32, u32)>,
    /// Active partition generation (`0` is reserved for "unset").
    generation: u32,
}

impl MergeSlotRemapScratch {
    /// Returns the exact heap byte footprint required to prepare this scratch
    /// table for `sources` (`0` when no source holds any pinned dictionary).
    #[must_use]
    pub(crate) fn required_bytes(sources: &[DictGroupAccumulator]) -> usize {
        let total_dicts: usize = sources.iter().map(|s| s.registry.dicts().len()).sum();
        if total_dicts == 0 {
            return 0;
        }
        sources
            .len()
            .saturating_mul(size_of::<usize>())
            .saturating_add(total_dicts.saturating_mul(size_of::<(u32, u32)>()))
    }

    /// Returns whether this scratch table has no prepared slot storage yet.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Allocates and indexes flat `(src_idx, src_slot)` storage for `sources`
    /// once per merge worker.
    pub(crate) fn prepare(&mut self, sources: &[DictGroupAccumulator]) {
        let total_dicts: usize = sources.iter().map(|s| s.registry.dicts().len()).sum();
        self.source_offsets.clear();
        self.slots.clear();
        self.generation = 0;
        if total_dicts == 0 {
            return;
        }
        self.source_offsets.reserve_exact(sources.len());
        let mut offset = 0_usize;
        for src in sources {
            self.source_offsets.push(offset);
            offset = offset.saturating_add(src.registry.dicts().len());
        }
        self.slots.resize(total_dicts, (0, 0));
    }

    /// Advances the active partition generation in `O(1)` without clearing
    /// untouched slots (falling back to a full clear only on `u32` wraparound).
    #[inline]
    pub(crate) fn begin_partition(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.slots.fill((0, 0));
            self.generation = 1;
        }
    }

    /// Marks `(src_idx, src_slot)` as seen in the current partition generation,
    /// returning `true` on the first visit and `false` on duplicates.
    #[inline]
    pub(crate) fn mark_seen(&mut self, src_idx: usize, src_slot: u32) -> bool {
        let flat_idx = self.source_offsets[src_idx] + src_slot as usize;
        let entry = &mut self.slots[flat_idx];
        if entry.0 == self.generation {
            false
        } else {
            entry.0 = self.generation;
            true
        }
    }

    /// Returns the remapped destination slot for `(src_idx, src_slot)` in the
    /// current partition generation, invoking `init` on the first visit.
    #[inline]
    pub(crate) fn get_or_insert(
        &mut self,
        src_idx: usize,
        src_slot: u32,
        init: impl FnOnce() -> u32,
    ) -> u32 {
        let flat_idx = self.source_offsets[src_idx] + src_slot as usize;
        let entry = &mut self.slots[flat_idx];
        if entry.0 == self.generation {
            return entry.1;
        }
        let dst_slot = init();
        *entry = (self.generation, dst_slot);
        dst_slot
    }

    /// Returns total heap bytes currently allocated by this scratch table.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.source_offsets
            .capacity()
            .saturating_mul(size_of::<usize>())
            .saturating_add(
                self.slots
                    .capacity()
                    .saturating_mul(size_of::<(u32, u32)>()),
            )
    }
}

/// Execution-local registry pinning [`DictValuesSlice`] entries referenced by
/// zero-copy [`crate::oracle::fused::keys::strings::DictStringKey`] group keys
/// and deferred `(dict_slot, code)` extremum locators.
#[derive(Default)]
pub(crate) struct DictRegistry {
    /// Pinned dictionary slices indexed by `dict_slot`.
    dicts: Vec<DictValuesSlice>,
    /// O(1) `(tag, ptr, len) -> dict_slot` index preventing quadratic scans
    /// when registering many file dictionaries.
    index: HashMap<(u8, usize, usize), u32>,
    /// Incremental heap byte total for decoded non-`FlatDict`
    /// [`DictValuesSlice::VarBinView`] payloads pinned in [`Self::dicts`],
    /// keeping [`Self::allocated_bytes`] `O(1)`.
    varbinview_bytes: usize,
    /// Number of execution-owned dictionaries counted by `DictLifecycleScope`.
    #[cfg(any(test, feature = "test-support"))]
    observed_dicts: usize,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for DictRegistry {
    fn drop(&mut self) {
        crate::oracle::vortex_engine::german_str::record_execution_dict_destroyed(
            self.observed_dicts,
        );
    }
}

impl DictRegistry {
    /// Conservative per-bucket byte cost for [`Self::index`] (`HashMap` entry
    /// plus 1-byte SIMD control tag).
    const INDEX_ENTRY_BYTES: usize = size_of::<((u8, usize, usize), u32)>() + 1;

    /// Conservative physical SwissTable bucket allocation for [`Self::index`]
    /// at logical capacity `cap` (`max(16, ceil(8 * cap / 7)).next_power_of_two()
    /// * (entry_size + 1) + 16`, or `0` when `cap == 0`).
    #[inline]
    #[must_use]
    fn estimate_index_bytes(cap: usize) -> usize {
        if cap == 0 {
            return 0;
        }
        let buckets = cap
            .saturating_mul(8)
            .div_ceil(7)
            .max(16)
            .next_power_of_two();
        buckets
            .saturating_mul(Self::INDEX_ENTRY_BYTES)
            .saturating_add(16)
    }

    /// Estimates total heap bytes (`dicts` + `index`) for a [`DictRegistry`]
    /// holding up to `num_dicts` distinct pinned slices.
    #[inline]
    #[must_use]
    pub(crate) fn estimate_bytes(num_dicts: usize) -> usize {
        if num_dicts == 0 {
            return 0;
        }
        let vec_cap = num_dicts.max(4).next_power_of_two();
        vec_cap
            .saturating_mul(size_of::<DictValuesSlice>())
            .saturating_add(Self::estimate_index_bytes(num_dicts))
    }

    /// Returns `true` if a [`DictValuesSlice`] with the same identity key is
    /// already pinned in this registry.
    #[inline]
    #[must_use]
    pub(crate) fn contains(&self, dict: &DictValuesSlice) -> bool {
        self.index.contains_key(&dict.identity_key())
    }

    /// Returns the existing `dict_slot` if a [`DictValuesSlice`] with the same
    /// identity key is already pinned in this registry, avoiding a handle clone
    /// on repeated flushes of the same dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn slot_of(&self, dict: &DictValuesSlice) -> Option<u32> {
        self.index.get(&dict.identity_key()).copied()
    }

    /// Registers `dict` and returns its stable `dict_slot` in `O(1)` amortized
    /// time, reusing an existing slot if the identical dictionary buffer
    /// identity is already pinned.
    ///
    /// # Panics
    ///
    /// Panics if more than `u32::MAX` distinct dictionaries are registered in
    /// one query execution.
    pub(crate) fn register(&mut self, dict: DictValuesSlice) -> u32 {
        let id = dict.identity_key();
        if let Some(&existing) = self.index.get(&id) {
            return existing;
        }
        let slot = u32::try_from(self.dicts.len()).expect("dict slot fits in u32");
        self.varbinview_bytes = self
            .varbinview_bytes
            .saturating_add(dict.owned_heap_bytes());
        self.dicts.push(dict);
        #[cfg(any(test, feature = "test-support"))]
        {
            self.observed_dicts = self.observed_dicts.saturating_add(
                crate::oracle::vortex_engine::german_str::record_execution_dict_acquired(),
            );
        }
        self.index.insert(id, slot);
        slot
    }

    /// Borrows the [`DictValuesSlice`] at `dict_slot`.
    #[inline]
    #[must_use]
    pub(crate) fn get(&self, dict_slot: u32) -> &DictValuesSlice {
        &self.dicts[dict_slot as usize]
    }

    /// Resolves a previously validated non-null `(dict_slot, code)` locator to
    /// its zero-copy borrowed byte slice.
    #[inline]
    #[must_use]
    pub(crate) fn bytes_of(&self, dict_slot: u32, code: u32) -> &[u8] {
        self.get(dict_slot)
            .get_opt_bytes(code)
            .ok()
            .flatten()
            .unwrap_or(&[])
    }

    /// Returns `true` when no dictionaries are currently pinned in this registry.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.dicts.is_empty()
    }

    /// Clears all pinned dictionary handles while retaining the `dicts` vector
    /// and `index` hash-map allocations for cache-resident reuse across bounded
    /// merge partitions.
    #[inline]
    pub(crate) fn clear_retain_capacity(&mut self) {
        self.dicts.clear();
        #[cfg(any(test, feature = "test-support"))]
        {
            let count = std::mem::take(&mut self.observed_dicts);
            crate::oracle::vortex_engine::german_str::record_execution_dict_destroyed(count);
        }
        self.index.clear();
        self.varbinview_bytes = 0;
    }

    /// Computes a conservative upper bound on additional heap bytes required by
    /// this registry (`dicts` + `index`) when registering up to
    /// `additional_dicts` new slices, covering coexisting old + new buffers on
    /// reallocation and rehash.
    #[must_use]
    pub(crate) fn worst_case_growth_bytes(&self, additional_dicts: usize) -> usize {
        if additional_dicts == 0 {
            return 0;
        }
        let new_len = self.dicts.len().saturating_add(additional_dicts);
        let vec_growth = if new_len > self.dicts.capacity() {
            let next_cap = new_len
                .next_power_of_two()
                .max(self.dicts.capacity().saturating_mul(2))
                .max(4);
            // Cover coexisting old + new Vec buffers during reallocation.
            next_cap.saturating_mul(size_of::<DictValuesSlice>())
        } else {
            0
        };
        let map_growth = if new_len > self.index.capacity() {
            // During HashMap rehash both old and new tables briefly coexist.
            let next_map_cap = new_len
                .saturating_mul(2)
                .next_power_of_two()
                .max(self.index.capacity().saturating_mul(2))
                .max(8);
            Self::estimate_index_bytes(next_map_cap)
        } else {
            0
        };
        vec_growth.saturating_add(map_growth)
    }

    /// Returns the slice of pinned dictionaries.
    #[inline]
    #[must_use]
    pub(crate) fn dicts(&self) -> &[DictValuesSlice] {
        &self.dicts
    }

    /// Returns total heap bytes owned by decoded non-`FlatDict`
    /// [`DictValuesSlice::VarBinView`] slices pinned in this registry.
    #[inline]
    #[must_use]
    pub(crate) const fn varbinview_bytes(&self) -> usize {
        self.varbinview_bytes
    }

    /// Estimates heap bytes of the registry's `dicts` vector, `index` map, and
    /// any pinned decoded non-`FlatDict` [`DictValuesSlice::VarBinView`]
    /// payloads.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.dicts
            .capacity()
            .saturating_mul(size_of::<DictValuesSlice>())
            .saturating_add(Self::estimate_index_bytes(self.index.capacity()))
            .saturating_add(self.varbinview_bytes)
    }
}

/// Deferred string extremum state (`MIN` or `MAX`) avoiding per-row string
/// copying while scanning dictionary slices.
#[derive(Clone, Debug)]
pub(crate) enum DeferredStringExtremum {
    /// No non-null value observed yet.
    Empty,
    /// Deferred locator into [`DictRegistry`]; string bytes are materialized
    /// only once at final output emission.
    DictRef {
        /// Slot index in [`DictRegistry`].
        dict_slot: u32,
        /// Local dictionary code within `registry.get(dict_slot)`.
        code: u32,
    },
    /// Owned bytes accumulated from a non-dictionary fallback span.
    Owned(Vec<u8>),
}

impl DeferredStringExtremum {
    /// Updates this extremum with non-null dictionary entry `(dict_slot, code)`.
    ///
    /// Uses an `O(1)` integer code comparison when the current extremum is in
    /// the same sorted [`DictValuesSlice`]; otherwise compares exact byte slices
    /// without copying bytes.
    pub(crate) fn update_dict_code(
        &mut self,
        dict_slot: u32,
        code: u32,
        dict: &DictValuesSlice,
        registry: &DictRegistry,
        is_min: bool,
    ) -> DataFusionResult<()> {
        match self {
            Self::Empty => {
                *self = Self::DictRef { dict_slot, code };
                Ok(())
            }
            Self::DictRef {
                dict_slot: cur_slot,
                code: cur_code,
            } => {
                if *cur_slot == dict_slot && dict.is_sorted() {
                    let better = if is_min {
                        code < *cur_code
                    } else {
                        code > *cur_code
                    };
                    if better {
                        *cur_code = code;
                    }
                    return Ok(());
                }
                let Some(cand_bytes) = dict.get_opt_bytes(code)? else {
                    return Ok(());
                };
                let cur_dict = registry.get(*cur_slot);
                let Some(cur_bytes) = cur_dict.get_opt_bytes(*cur_code)? else {
                    *cur_slot = dict_slot;
                    *cur_code = code;
                    return Ok(());
                };
                let better = if is_min {
                    cand_bytes < cur_bytes
                } else {
                    cand_bytes > cur_bytes
                };
                if better {
                    *cur_slot = dict_slot;
                    *cur_code = code;
                }
                Ok(())
            }
            Self::Owned(cur_bytes) => {
                let Some(cand_bytes) = dict.get_opt_bytes(code)? else {
                    return Ok(());
                };
                let better = if is_min {
                    cand_bytes < cur_bytes.as_slice()
                } else {
                    cand_bytes > cur_bytes.as_slice()
                };
                if better {
                    *self = Self::DictRef { dict_slot, code };
                }
                Ok(())
            }
        }
    }

    /// Updates this extremum with raw bytes from a non-dictionary fallback span.
    pub(crate) fn update_owned_bytes(
        &mut self,
        bytes: &[u8],
        registry: &DictRegistry,
        is_min: bool,
    ) -> DataFusionResult<()> {
        match self {
            Self::Empty => {
                *self = Self::Owned(bytes.to_vec());
                Ok(())
            }
            Self::DictRef { dict_slot, code } => {
                let cur_dict = registry.get(*dict_slot);
                let Some(cur_bytes) = cur_dict.get_opt_bytes(*code)? else {
                    *self = Self::Owned(bytes.to_vec());
                    return Ok(());
                };
                let better = if is_min {
                    bytes < cur_bytes
                } else {
                    bytes > cur_bytes
                };
                if better {
                    *self = Self::Owned(bytes.to_vec());
                }
                Ok(())
            }
            Self::Owned(cur_bytes) => {
                let better = if is_min {
                    bytes < cur_bytes.as_slice()
                } else {
                    bytes > cur_bytes.as_slice()
                };
                if better {
                    cur_bytes.clear();
                    cur_bytes.extend_from_slice(bytes);
                }
                Ok(())
            }
        }
    }

    /// Merges `other` (whose [`Self::DictRef`] slots have already been remapped
    /// into `registry`) into `self`.
    pub(crate) fn merge_from(
        &mut self,
        other: Self,
        registry: &DictRegistry,
        is_min: bool,
    ) -> DataFusionResult<()> {
        match other {
            Self::Empty => Ok(()),
            Self::DictRef { dict_slot, code } => {
                let dict = registry.get(dict_slot);
                self.update_dict_code(dict_slot, code, dict, registry, is_min)
            }
            Self::Owned(bytes) => self.update_owned_bytes(&bytes, registry, is_min),
        }
    }

    /// Resolves this extremum directly to its borrowed byte slice without
    /// [`Cow`] wrapping (returning `true` in the second tuple element when a
    /// deferred [`Self::DictRef`] was materialized).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds.
    #[inline]
    pub(crate) fn resolve_bytes<'a>(
        &'a self,
        registry: &'a DictRegistry,
    ) -> DataFusionResult<(Option<&'a [u8]>, bool)> {
        match self {
            Self::Empty => Ok((None, false)),
            Self::DictRef { dict_slot, code } => {
                let dict = registry.get(*dict_slot);
                let opt_bytes = dict.get_opt_bytes(*code)?;
                let was_deferred = opt_bytes.is_some();
                Ok((opt_bytes, was_deferred))
            }
            Self::Owned(bytes) => Ok((Some(bytes.as_slice()), false)),
        }
    }

    /// Estimates heap bytes owned by this extremum.
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Empty | Self::DictRef { .. } => 0,
            Self::Owned(v) => v.capacity(),
        }
    }
}

/// Cooperative cancellation check stride inside synchronous radix estimation
/// and merge loops (power-of-two mask `4096 - 1`).
const RADIX_CANCEL_POLL_MASK: usize = 4_095;

/// Software-pipelining lookahead distance (entries) for `prefetch_slice_element`
/// and `FlatTagTable::prefetch` in Pass-2 live-code and radix-merge loops.
const PREFETCH_AHEAD: usize = 16;

/// Maximum number of live dictionary codes or fallback rows evaluated in a
/// single derived-expression (`GROUP BY expr(col)`) chunk so expanding
/// transforms (such as `concat`) cannot allocate unboundedly past the query
/// memory pool ceiling before admission.
const DERIVED_EXPR_CHUNK_ROWS: usize = 256;

/// Target per-chunk derived-expression output byte budget (`512 KiB`) used to
/// dynamically bound `chunk_rows` for expanding expressions (such as
/// `concat(col, <64 KiB literal>)`) before calling `PhysicalExpr::evaluate`.
const DERIVED_EXPR_CHUNK_TARGET_BYTES: usize = 512 * 1024;

/// Returns the byte length of a string or binary [`ScalarValue`], or `0` for
/// fixed-width/null scalars covered by per-row fixed overhead.
fn scalar_byte_len(val: &ScalarValue) -> usize {
    match val {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => s.len(),
        ScalarValue::Binary(Some(b))
        | ScalarValue::LargeBinary(Some(b))
        | ScalarValue::BinaryView(Some(b))
        | ScalarValue::FixedSizeBinary(_, Some(b)) => b.len(),
        _ => 0,
    }
}

/// Extracts a positive integer literal from `expr` when present (used to bound
/// `repeat`, `lpad`, and `rpad` output expansion statically).
fn scalar_usize_literal(expr: &dyn PhysicalExpr) -> Option<usize> {
    let lit = (expr as &dyn std::any::Any).downcast_ref::<Literal>()?;
    match *lit.value() {
        ScalarValue::Int8(Some(v)) if v > 0 => usize::try_from(v).ok(),
        ScalarValue::Int16(Some(v)) if v > 0 => usize::try_from(v).ok(),
        ScalarValue::Int32(Some(v)) if v > 0 => usize::try_from(v).ok(),
        ScalarValue::Int64(Some(v)) if v > 0 => usize::try_from(v).ok(),
        ScalarValue::UInt8(Some(v)) => Some(usize::from(v)),
        ScalarValue::UInt16(Some(v)) => Some(usize::from(v)),
        ScalarValue::UInt32(Some(v)) => usize::try_from(v).ok(),
        ScalarValue::UInt64(Some(v)) => usize::try_from(v).ok(),
        _ => None,
    }
}

/// Returns the maximum UTF-8 byte width of any character in a string literal
/// `expr`, or `None` when `expr` is not a non-null string literal.
fn scalar_max_utf8_char_bytes(expr: &dyn PhysicalExpr) -> Option<usize> {
    let lit = (expr as &dyn std::any::Any).downcast_ref::<Literal>()?;
    match lit.value() {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Some(s.chars().map(char::len_utf8).max().unwrap_or(1)),
        _ => None,
    }
}

/// Walks a [`PhysicalExpr`] tree once to compute a conservative static per-row
/// `(input_payload_multiplier, const_bytes_per_row)` lower bound on expression
/// output / intermediate allocation bytes before chunk 0 evaluates.
fn expr_static_row_bound(expr: &dyn PhysicalExpr) -> (usize, usize) {
    let any = expr as &dyn std::any::Any;
    if any.downcast_ref::<Column>().is_some() {
        return (1, 0);
    }
    if let Some(lit) = any.downcast_ref::<Literal>() {
        return (0, scalar_byte_len(lit.value()));
    }
    if let Some(bin) = any.downcast_ref::<BinaryExpr>() {
        let (lm, lc) = expr_static_row_bound(bin.left().as_ref());
        let (rm, rc) = expr_static_row_bound(bin.right().as_ref());
        if *bin.op() == Operator::StringConcat {
            return (lm.saturating_add(rm), lc.saturating_add(rc));
        }
        return (lm.max(rm), lc.max(rc));
    }
    if let Some(func) = any.downcast_ref::<ScalarFunctionExpr>() {
        let args = func.args();
        let name = func.name();
        if name.eq_ignore_ascii_case("concat") {
            let mut mult = 0_usize;
            let mut const_bytes = 0_usize;
            for arg in args {
                let (m, c) = expr_static_row_bound(arg.as_ref());
                mult = mult.saturating_add(m);
                const_bytes = const_bytes.saturating_add(c);
            }
            return (mult, const_bytes);
        }
        if name.eq_ignore_ascii_case("concat_ws") {
            if args.len() < 2 {
                return (0, 0);
            }
            let (sep_m, sep_c) = expr_static_row_bound(args[0].as_ref());
            let sep_count = args.len().saturating_sub(2);
            let mut mult = sep_m.saturating_mul(sep_count);
            let mut const_bytes = sep_c.saturating_mul(sep_count);
            for arg in &args[1..] {
                let (m, c) = expr_static_row_bound(arg.as_ref());
                mult = mult.saturating_add(m);
                const_bytes = const_bytes.saturating_add(c);
            }
            return (mult, const_bytes);
        }
        if name.eq_ignore_ascii_case("repeat")
            && args.len() == 2
            && let Some(n) = scalar_usize_literal(args[1].as_ref())
        {
            let (m, c) = expr_static_row_bound(args[0].as_ref());
            return (m.saturating_mul(n), c.saturating_mul(n));
        }
        if (name.eq_ignore_ascii_case("lpad") || name.eq_ignore_ascii_case("rpad"))
            && args.len() >= 2
            && let Some(target_len) = scalar_usize_literal(args[1].as_ref())
        {
            let (m, c) = expr_static_row_bound(args[0].as_ref());
            let fill_char_bytes = if args.len() >= 3 {
                scalar_max_utf8_char_bytes(args[2].as_ref()).unwrap_or(4)
            } else {
                1
            };
            return (m, c.max(target_len.saturating_mul(fill_char_bytes)));
        }
    }
    let mut max_mult = 0_usize;
    let mut max_const = 0_usize;
    for child in expr.children() {
        let (m, c) = expr_static_row_bound(child.as_ref());
        max_mult = max_mult.max(m);
        max_const = max_const.max(c);
    }
    (max_mult, max_const)
}

/// Expression-aware derived-expression chunk estimator that inspects the
/// [`PhysicalExpr`] tree once up front and tracks observed per-chunk output
/// growth so every chunk (including chunk 0) dynamically bounds `chunk_rows`
/// and pre-admits expanding outputs (such as `concat(col, <64 KiB literal>)`)
/// BEFORE calling `PhysicalExpr::evaluate`.
struct DerivedExprChunkEstimator {
    /// Static input-column payload multiplier inferred from the expression tree.
    static_input_mult: usize,
    /// Static per-row constant byte bound inferred from string/binary literals
    /// and padding/repeat expressions in the expression tree.
    static_const_bytes_per_row: usize,
    /// Total rows evaluated across prior chunks (`0` before chunk 0).
    observed_rows: usize,
    /// Maximum observed evaluated array bytes per row across prior chunks.
    max_eval_bytes_per_row: usize,
    /// Maximum observed fixed-point (`* 256`) output-to-input expansion ratio.
    max_expansion_x256: usize,
}

impl DerivedExprChunkEstimator {
    /// Constructs an expression-aware estimator by walking `expr` once to
    /// derive static per-row expansion bounds before chunk 0 evaluates.
    #[must_use]
    fn from_expr(expr: &dyn PhysicalExpr) -> Self {
        let (static_input_mult, static_const_bytes_per_row) = expr_static_row_bound(expr);
        Self {
            static_input_mult,
            static_const_bytes_per_row,
            observed_rows: 0,
            max_eval_bytes_per_row: 0,
            max_expansion_x256: 0,
        }
    }

    /// Computes a dynamic chunk row count (`1..=DERIVED_EXPR_CHUNK_ROWS.min(remaining_rows)`)
    /// so `chunk_rows * est_row_bytes` fits within
    /// [`DERIVED_EXPR_CHUNK_TARGET_BYTES`] (or `1` when a single row exceeds
    /// the target, letting pre-admission reject before calling `evaluate`).
    #[inline]
    fn suggested_chunk_rows(&self, remaining_rows: usize, sample_input_row_bytes: usize) -> usize {
        let cap = remaining_rows.min(DERIVED_EXPR_CHUNK_ROWS);
        if cap <= 1 {
            return cap;
        }
        let (one_row_eval, one_row_payload) = self.estimate_before_eval(1, sample_input_row_bytes);
        let est_row_bytes = one_row_eval.max(one_row_payload).max(1);
        let by_budget = DERIVED_EXPR_CHUNK_TARGET_BYTES / est_row_bytes;
        by_budget.clamp(1, cap)
    }

    /// Estimates `(eval_output_bytes, est_row_payload_bytes)` for a chunk of
    /// `chunk_len` rows carrying `input_payload_bytes` BEFORE calling
    /// `PhysicalExpr::evaluate`.
    #[inline]
    fn estimate_before_eval(&self, chunk_len: usize, input_payload_bytes: usize) -> (usize, usize) {
        let len = chunk_len.max(1);
        let base_overhead = len.saturating_mul(20);
        let static_eval_est = input_payload_bytes
            .saturating_mul(self.static_input_mult.max(2))
            .saturating_add(len.saturating_mul(self.static_const_bytes_per_row))
            .saturating_add(base_overhead);
        let static_row_bytes = input_payload_bytes
            .saturating_mul(self.static_input_mult.max(1))
            .div_ceil(len)
            .saturating_add(self.static_const_bytes_per_row);
        if self.observed_rows == 0 {
            (static_eval_est, static_row_bytes)
        } else {
            let by_ratio = input_payload_bytes
                .saturating_mul(self.max_expansion_x256)
                .div_ceil(256);
            let by_row = len.saturating_mul(self.max_eval_bytes_per_row);
            let eval_est = by_ratio.max(by_row).max(static_eval_est);
            let row_est = eval_est.div_ceil(len).max(static_row_bytes);
            (eval_est, row_est)
        }
    }

    /// Updates observed expansion statistics after evaluating a chunk of
    /// `chunk_len` rows with `input_payload_bytes` input bytes and
    /// `eval_bytes` evaluated Arrow array bytes.
    #[inline]
    fn record_chunk(&mut self, chunk_len: usize, input_payload_bytes: usize, eval_bytes: usize) {
        let len = chunk_len.max(1);
        self.observed_rows = self.observed_rows.saturating_add(len);
        self.max_eval_bytes_per_row = self.max_eval_bytes_per_row.max(eval_bytes.div_ceil(len));
        let ratio_x256 = eval_bytes
            .saturating_mul(256)
            .div_ceil(input_payload_bytes.max(1));
        self.max_expansion_x256 = self.max_expansion_x256.max(ratio_x256);
    }
}

/// Computes total string/binary payload bytes across a bounded Arrow slice
/// without heap allocations, falling back to `col.get_array_memory_size()` for
/// non-string/binary column types.
fn arrow_slice_payload_bytes(col: &dyn Array) -> usize {
    fn sum_accessor<A>(arr: A) -> usize
    where
        A: arrow::array::ArrayAccessor,
        A::Item: AsRef<[u8]>,
    {
        let mut total = 0_usize;
        for i in 0..arr.len() {
            if !arr.is_null(i) {
                total = total.saturating_add(arr.value(i).as_ref().len());
            }
        }
        total
    }

    let any = col.as_any();
    if let Some(arr) = any.downcast_ref::<StringArray>() {
        sum_accessor(arr)
    } else if let Some(arr) = any.downcast_ref::<StringViewArray>() {
        sum_accessor(arr)
    } else if let Some(arr) = any.downcast_ref::<LargeStringArray>() {
        sum_accessor(arr)
    } else if let Some(arr) = any.downcast_ref::<BinaryArray>() {
        sum_accessor(arr)
    } else if let Some(arr) = any.downcast_ref::<BinaryViewArray>() {
        sum_accessor(arr)
    } else if let Some(arr) = any.downcast_ref::<LargeBinaryArray>() {
        sum_accessor(arr)
    } else {
        col.get_array_memory_size()
    }
}

/// Dense per-group accumulator for `AVG(length(col))` and `SUM(length(col))`.
///
/// Stores `sum` in `u128` so folding `len * freq` across billions of rows never
/// overflows or accumulates floating-point rounding drift.
#[derive(Clone, Copy, Debug, Default)]
struct LengthSumCount {
    /// Sum of non-null lengths folded across all rows in this group.
    sum: u128,
    /// Count of non-null rows folded into [`Self::sum`].
    count: u64,
}

/// Sentinel value stored in [`DictGroupAccumulator::len_minmax_lanes`] when no
/// non-null length has been observed for a group yet.
const LEN_MINMAX_EMPTY: u64 = u64::MAX;

/// Columnar storage lane index for one aggregate slot in
/// [`DictGroupAccumulator`].
#[derive(Clone, Copy, Debug)]
enum AggLaneSlot {
    /// Dense contiguous `u64` count lane at `count_lanes[lane_idx]`.
    Count(usize),
    /// Dense contiguous [`DeferredStringExtremum`] lane at
    /// `extremum_lanes[lane_idx]`.
    Extremum(usize),
    /// Dense contiguous [`LengthSumCount`] lane at `len_sum_lanes[lane_idx]`.
    LenSum(usize),
    /// Dense contiguous `u64` (`LEN_MINMAX_EMPTY` = empty) lane at
    /// `len_minmax_lanes[lane_idx]`.
    LenMinMax(usize),
}

/// Derived lane counts and feature flags produced by
/// [`DictGroupAccumulator::build_lane_layout`].
struct AggLaneLayout {
    /// Mapping from aggregate index `0..aggs.len()` to its dense lane slot.
    agg_slots: Vec<AggLaneSlot>,
    /// Number of dense `u64` count lanes.
    num_count: usize,
    /// Number of dense deferred string extremum lanes.
    num_ext: usize,
    /// Number of dense `(sum: u128, count: u64)` length lanes.
    num_len_sum: usize,
    /// Number of dense `u64` length `MIN`/`MAX` lanes.
    num_len_minmax: usize,
    /// Whether any aggregate is `CountSameCol`.
    has_count_same_col: bool,
    /// Whether any length aggregate requires raw byte lengths.
    has_byte_len_agg: bool,
    /// Whether any length aggregate requires Unicode character counts.
    has_char_len_agg: bool,
}

/// Maximum live codes processed per pre-admission chunk on the native
/// zero-copy derived-key fast paths (`PrefixDelimExtract` and scalar
/// length/emptiness kernels).
const NATIVE_DERIVED_CHUNK_CODES: usize = 1_024;

/// Number of coalesced derived-key runs buffered on the stack inside
/// [`DictGroupAccumulator::consume_live_codes_native_prefix_delim`] so
/// [`GroupKeyTable::prefetch`] can overlap `FlatTagTable` L3/DRAM probe
/// latency across multiple runs before interning.
const NATIVE_DERIVED_RUN_BATCH: usize = 8;

/// Coalesced run of consecutive dictionary codes sharing one derived key image
/// inside [`DictGroupAccumulator::consume_live_codes_native_prefix_delim`].
#[derive(Clone, Copy)]
struct PendingDerivedRun {
    /// Precomputed 128-bit derived key fingerprint (`[fp_lo, fp_hi]`).
    fp: [u64; 2],
    /// Representative source dictionary code for lazy derived key rendering.
    rep_code: u32,
    /// Optional pre-extracted compact representative for `rep_code`.
    compact_rep: CompactDerivedRep,
    /// Sum of code frequencies across the run.
    run_count: u64,
    /// Start index of the run in `chunk_codes`.
    run_start: usize,
    /// Exclusive end index of the run in `chunk_codes`.
    next_idx: usize,
    /// Minimum code observed in the run (used when the dictionary is sorted).
    min_code: u32,
    /// Maximum code observed in the run (used when the dictionary is sorted).
    max_code: u32,
    /// Frequency-weighted sum of original byte lengths across the run.
    byte_sum: u128,
    /// Minimum original byte length across the run.
    byte_min: u64,
    /// Maximum original byte length across the run.
    byte_max: u64,
    /// Frequency-weighted sum of original UTF-8 char lengths across the run.
    char_sum: u128,
    /// Minimum original UTF-8 char length across the run.
    char_min: u64,
    /// Maximum original UTF-8 char length across the run.
    char_max: u64,
}

impl PendingDerivedRun {
    /// Empty sentinel used to initialize fixed-size stack run batches without
    /// heap allocation.
    const EMPTY: Self = Self {
        fp: [0, 0],
        rep_code: u32::MAX,
        compact_rep: CompactDerivedRep::Unresolved,
        run_count: 0,
        run_start: 0,
        next_idx: 0,
        min_code: 0,
        max_code: 0,
        byte_sum: 0,
        byte_min: LEN_MINMAX_EMPTY,
        byte_max: 0,
        char_sum: 0,
        char_min: LEN_MINMAX_EMPTY,
        char_max: 0,
    };
}

/// Maximum derived-key byte length stored inline inside [`CompactDerivedRep`].
pub(super) const COMPACT_DERIVED_INLINE_MAX: usize = 24;

/// Leading byte prefix stored inline for out-of-line [`CompactDerivedRep`]
/// entries to reject unequal fingerprint collisions in `O(1)` before touching
/// arena or dictionary memory.
const COMPACT_DERIVED_PREFIX_LEN: usize = 20;

/// Compact exact representative cache paired with each group in
/// [`DerivedFpGroupKeys`] so cross-file / cross-worker merges and collision
/// checks avoid repeatedly resolving dictionary representatives (especially
/// front-coded restart blocks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompactDerivedRep {
    /// Representative bytes have not yet been resolved (resolved lazily on
    /// first cross-provenance fingerprint match).
    Unresolved,
    /// SQL `NULL` group.
    Null,
    /// Exact derived bytes live in [`DerivedFpGroupKeys::owned_arena`] at the
    /// parallel [`DerivedFpRep::Owned`] span.
    Owned,
    /// Exact derived bytes (`<= COMPACT_DERIVED_INLINE_MAX` bytes) stored
    /// inline with zero heap allocation.
    Inline {
        /// Exact byte length (`0..=COMPACT_DERIVED_INLINE_MAX`).
        len: u8,
        /// Inline derived bytes (zero-padded beyond `len`).
        bytes: [u8; COMPACT_DERIVED_INLINE_MAX],
    },
    /// Exact derived bytes (`> COMPACT_DERIVED_INLINE_MAX` bytes) cached once
    /// in [`DerivedFpGroupKeys::rep_arena`] with an inline prefix for fast
    /// mismatch rejection.
    Arena {
        /// Byte offset in [`DerivedFpGroupKeys::rep_arena`].
        offset: u32,
        /// Exact byte length in [`DerivedFpGroupKeys::rep_arena`].
        len: u32,
        /// Leading bytes for `O(1)` mismatch rejection.
        prefix: [u8; COMPACT_DERIVED_PREFIX_LEN],
    },
    /// Exact byte length and leading prefix recorded without arena backing
    /// when out-of-line arena growth was not admitted.
    PrefixOnly {
        /// Exact derived byte length.
        len: u32,
        /// Leading bytes for `O(1)` mismatch rejection.
        prefix: [u8; COMPACT_DERIVED_PREFIX_LEN],
    },
}

impl CompactDerivedRep {
    /// Builds an inline representative when `bytes.len() <= COMPACT_DERIVED_INLINE_MAX`,
    /// or a zero-allocation [`Self::PrefixOnly`] summary otherwise.
    #[inline]
    #[must_use]
    pub(super) fn from_bytes_no_arena(bytes: &[u8]) -> Self {
        if bytes.len() <= COMPACT_DERIVED_INLINE_MAX {
            let mut inline = [0_u8; COMPACT_DERIVED_INLINE_MAX];
            inline[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                len: u8::try_from(bytes.len()).expect("len <= COMPACT_DERIVED_INLINE_MAX"),
                bytes: inline,
            }
        } else {
            let mut prefix = [0_u8; COMPACT_DERIVED_PREFIX_LEN];
            prefix.copy_from_slice(&bytes[..COMPACT_DERIVED_PREFIX_LEN]);
            Self::PrefixOnly {
                len: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                prefix,
            }
        }
    }

    /// Returns the inline byte slice when `self` is [`Self::Inline`].
    #[inline]
    #[must_use]
    pub(super) fn inline_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Inline { len, bytes } => Some(&bytes[..usize::from(*len)]),
            _ => None,
        }
    }

    /// Returns `true` when `self` proves in `O(1)` that this representative
    /// cannot equal `target` without consulting any arena or dictionary.
    #[inline]
    #[must_use]
    fn fast_neq_bytes(self, target: &[u8]) -> bool {
        match self {
            Self::Inline { len, bytes } => &bytes[..usize::from(len)] != target,
            Self::Arena { len, prefix, .. } | Self::PrefixOnly { len, prefix } => {
                (len as usize) != target.len()
                    || target.len() < COMPACT_DERIVED_PREFIX_LEN
                    || target[..COMPACT_DERIVED_PREFIX_LEN] != prefix
            }
            Self::Null => true,
            Self::Unresolved | Self::Owned => false,
        }
    }

    /// Returns out-of-line `rep_arena` byte length cached by `self` (`0` for
    /// inline, owned, unresolved, or prefix-only entries).
    #[inline]
    #[must_use]
    pub(super) const fn exact_arena_len(self) -> usize {
        match self {
            Self::Arena { len, .. } => len as usize,
            _ => 0,
        }
    }
}

/// Borrowed incoming derived representative passed into
/// [`DerivedFpGroupKeys::intern_rep_with_hint`].
struct IncomingDerivedRep<'a> {
    /// 128-bit derived fingerprint `[fp_lo, fp_hi]`.
    fp: [u64; 2],
    /// Authoritative provenance (`DictCode`, `Owned`, or `Null`).
    rep: DerivedFpRep,
    /// Optional pre-extracted compact representative (inline or prefix summary).
    compact: CompactDerivedRep,
    /// Optional borrowed exact derived bytes already materialized by the caller.
    bytes: Option<&'a [u8]>,
}

/// Reusable front-coded decode scratch pair eliminating per-call heap
/// allocations during cross-provenance derived equality and merge checks.
#[derive(Default)]
struct DerivedRepResolveScratch {
    /// Scratch for resolving an incoming representative once outside chain loops.
    incoming: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    /// Scratch for resolving an existing candidate representative once.
    candidate: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
}

/// Resolves exact derived bytes for dictionary entry `(slot, code)` under
/// `pattern`, reusing `scratch` across front-coded lookups.
///
/// # Errors
///
/// Propagates dictionary lookup or front-coded decode errors.
fn with_dict_code_derived_bytes<R>(
    slot: u32,
    code: u32,
    pattern: PrefixDelimPattern,
    registry: &DictRegistry,
    scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    f: impl FnOnce(Option<&[u8]>) -> DataFusionResult<R>,
) -> DataFusionResult<R> {
    let slice = registry.get(slot);
    if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = slice {
        let sc = scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
        fp_entry.with_resolved_entry_bytes(code, sc, |opt| {
            let derived = opt.map(|bytes| extract_prefix_delim_bytes(bytes, pattern, true).0);
            f(derived)
        })?
    } else {
        let opt = slice.get_opt_bytes(code)?;
        let derived = opt.map(|orig| extract_prefix_delim_bytes(orig, pattern, true).0);
        f(derived)
    }
}

/// Representative provenance for one group in [`DerivedFpGroupKeys`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DerivedFpRep {
    /// SQL `NULL` group.
    Null,
    /// Representative dictionary entry `(slot, code)` resolved lazily via
    /// `extract_prefix_delim_bytes` only for surviving rows.
    DictCode {
        /// Dictionary slot index in [`DictRegistry`].
        slot: u32,
        /// Representative dictionary code within `slot`.
        code: u32,
    },
    /// Already-evaluated derived key bytes stored in
    /// [`DerivedFpGroupKeys::owned_arena`] for groups first introduced by a
    /// non-dictionary fallback Arrow batch.
    Owned {
        /// Byte offset in [`DerivedFpGroupKeys::owned_arena`].
        offset: u32,
        /// Byte length in [`DerivedFpGroupKeys::owned_arena`].
        len: u32,
    },
}

/// Lazy `16 B/code` derived `Fp128` group key table retaining representative
/// `(dict_slot, rep_code)` provenance paired with compact exact representative
/// caching ([`CompactDerivedRep`]) and a SIMD [`FlatTagTable<u32>`] index so
/// cross-file and cross-worker merges never repeatedly re-resolve dictionary
/// representatives.
struct DerivedFpGroupKeys {
    /// SIMD 1-byte H2 tag table mapping `table_hash(fp[0])` to primary group id.
    table: FlatTagTable<u32>,
    /// Collision chains for genuinely unequal derived representatives sharing
    /// the same 128-bit fingerprint (stays empty with 0 bytes allocated when no
    /// collisions occur).
    collisions: HashMap<[u64; 2], Vec<u32>>,
    /// Per-group 128-bit derived fingerprints (`[fp_lo, fp_hi]`), or `[0, 0]`
    /// for the SQL `NULL` group.
    fps: Vec<[u64; 2]>,
    /// Per-group representative provenance.
    reps: Vec<DerivedFpRep>,
    /// Per-group compact representative cache eliminating repeated dictionary
    /// resolution during merge and fingerprint collision checks.
    compact_reps: Vec<CompactDerivedRep>,
    /// Byte arena backing [`DerivedFpRep::Owned`] fallback keys (remains
    /// 0 bytes when all groups originate from dictionary batches).
    owned_arena: Vec<u8>,
    /// Admitted byte arena caching out-of-line (`> COMPACT_DERIVED_INLINE_MAX`)
    /// dictionary representatives after first cross-provenance resolution.
    rep_arena: Vec<u8>,
    /// Group index of SQL `NULL`, if observed.
    null_group: Option<usize>,
    /// Active prefix-delim extraction pattern for lazy survivor rendering.
    pattern: PrefixDelimPattern,
    /// Diagnostic count of dictionary representative byte resolutions during
    /// equality / merge checks (for bounded-resolution regression tests).
    #[cfg(test)]
    rep_resolutions: usize,
}

impl DerivedFpGroupKeys {
    /// Creates an empty derived `Fp128` group key table for `pattern`.
    #[must_use]
    fn new(pattern: PrefixDelimPattern) -> Self {
        Self {
            table: FlatTagTable::new(),
            collisions: HashMap::new(),
            fps: Vec::new(),
            reps: Vec::new(),
            compact_reps: Vec::new(),
            owned_arena: Vec::new(),
            rep_arena: Vec::new(),
            null_group: None,
            pattern,
            #[cfg(test)]
            rep_resolutions: 0,
        }
    }

    /// Creates an empty derived `Fp128` group key table pre-sized for
    /// `expected_groups` distinct entries.
    #[must_use]
    fn with_capacity(pattern: PrefixDelimPattern, expected_groups: usize) -> Self {
        if expected_groups == 0 {
            return Self::new(pattern);
        }
        Self {
            table: FlatTagTable::with_capacity(expected_groups),
            collisions: HashMap::new(),
            fps: Vec::with_capacity(expected_groups),
            reps: Vec::with_capacity(expected_groups),
            compact_reps: Vec::with_capacity(expected_groups),
            owned_arena: Vec::new(),
            rep_arena: Vec::new(),
            null_group: None,
            pattern,
            #[cfg(test)]
            rep_resolutions: 0,
        }
    }

    /// Prefetches the [`FlatTagTable`] bucket for `fp_lo` into L1 cache.
    #[inline]
    fn prefetch(&self, fp_lo: u64) {
        self.table.prefetch(table_hash(fp_lo));
    }

    /// Returns the diagnostic count of dictionary representative resolutions
    /// performed during equality and merge checks.
    #[cfg(test)]
    #[must_use]
    const fn rep_resolutions(&self) -> usize {
        self.rep_resolutions
    }

    /// Returns the number of groups currently stored (including `NULL` if present).
    #[inline]
    #[must_use]
    fn len(&self) -> usize {
        self.fps.len()
    }

    /// Clears all groups while retaining backing capacity.
    fn clear_retain_capacity(&mut self) {
        self.table.clear();
        self.collisions.clear();
        self.fps.clear();
        self.reps.clear();
        self.compact_reps.clear();
        self.owned_arena.clear();
        self.rep_arena.clear();
        self.null_group = None;
    }

    /// Ensures this currently empty table has capacity for `expected_groups`
    /// distinct entries and `arena_bytes` of out-of-line arena payload without
    /// mid-merge rehashing.
    fn reserve_for_empty_merge(&mut self, expected_groups: usize, arena_bytes: usize) {
        debug_assert!(self.fps.is_empty());
        if expected_groups > self.table.capacity() {
            self.table = FlatTagTable::with_capacity(expected_groups);
        }
        if expected_groups > self.fps.capacity() {
            self.fps.reserve_exact(expected_groups);
        }
        if expected_groups > self.reps.capacity() {
            self.reps.reserve_exact(expected_groups);
        }
        if expected_groups > self.compact_reps.capacity() {
            self.compact_reps.reserve_exact(expected_groups);
        }
        if arena_bytes > self.rep_arena.capacity() {
            self.rep_arena.reserve_exact(arena_bytes);
        }
    }

    /// Returns bytes currently allocated by this table's index, collision
    /// chains, provenance, compact representatives, and arenas.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        let map_bytes = self.table.allocation_size();
        let collision_bytes = if self.collisions.capacity() == 0 {
            0
        } else {
            let cb = self
                .collisions
                .capacity()
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two();
            let vec_bytes: usize = self
                .collisions
                .values()
                .map(|v| v.capacity().saturating_mul(size_of::<u32>()))
                .sum();
            cb.saturating_mul(size_of::<([u64; 2], Vec<u32>)>().saturating_add(1))
                .saturating_add(vec_bytes)
        };
        map_bytes
            .saturating_add(collision_bytes)
            .saturating_add(self.fps.capacity().saturating_mul(size_of::<[u64; 2]>()))
            .saturating_add(
                self.reps
                    .capacity()
                    .saturating_mul(size_of::<DerivedFpRep>()),
            )
            .saturating_add(
                self.compact_reps
                    .capacity()
                    .saturating_mul(size_of::<CompactDerivedRep>()),
            )
            .saturating_add(self.owned_arena.capacity())
            .saturating_add(self.rep_arena.capacity())
    }

    /// Conservative worst-case peak heap bytes (including collision-map
    /// buckets, chain backing, and `old + next` reallocation overlap during
    /// incremental power-of-two growth) for a fresh [`DerivedFpGroupKeys`]
    /// growing to `expected_groups` entries.
    #[inline]
    #[must_use]
    fn estimate_growth_peak_bytes(expected_groups: usize) -> usize {
        if expected_groups == 0 {
            return 0;
        }
        let next_table = estimate_flat_tag_table_bytes(expected_groups);
        let prev_table = next_table / 2;
        let next_vec_cap = expected_groups.next_power_of_two().max(4);
        let prev_vec_cap = if next_vec_cap > 4 {
            next_vec_cap / 2
        } else {
            0
        };
        let vec_peak = prev_vec_cap.saturating_add(next_vec_cap);
        let per_group_vecs = size_of::<[u64; 2]>()
            .saturating_add(size_of::<DerivedFpRep>())
            .saturating_add(size_of::<CompactDerivedRep>());
        let ordinary_peak = prev_table
            .saturating_add(next_table)
            .saturating_add(vec_peak.saturating_mul(per_group_vecs));
        let collision_peak = if expected_groups >= 2 {
            let coll_keys = expected_groups / 2;
            let next_coll_buckets = coll_keys
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
                .max(4);
            let prev_coll_buckets = if next_coll_buckets > 4 {
                next_coll_buckets / 2
            } else {
                0
            };
            let coll_stride = size_of::<([u64; 2], Vec<u32>)>().saturating_add(1);
            let coll_map_peak = prev_coll_buckets
                .saturating_add(next_coll_buckets)
                .saturating_mul(coll_stride);
            let coll_chain_peak = (expected_groups - 1)
                .saturating_mul(4)
                .saturating_mul(size_of::<u32>());
            coll_map_peak.saturating_add(coll_chain_peak)
        } else {
            0
        };
        ordinary_peak.saturating_add(collision_peak)
    }

    /// Conservative worst-case collision-map and collision-chain byte growth
    /// (including `old + next` reallocation overlap) when inserting up to
    /// `additional_groups` new derived groups.
    #[inline]
    #[must_use]
    fn worst_case_collision_growth_bytes(&self, additional_groups: usize) -> usize {
        let possible_collisions = if self.fps.is_empty() {
            additional_groups.saturating_sub(1)
        } else {
            additional_groups
        };
        if possible_collisions == 0 {
            return 0;
        }
        let mut coll_growth = 0_usize;
        let new_coll_keys = self.collisions.len().saturating_add(possible_collisions);
        if new_coll_keys > self.collisions.capacity() {
            let old_cb = if self.collisions.capacity() == 0 {
                0
            } else {
                self.collisions
                    .capacity()
                    .saturating_mul(8)
                    .div_ceil(7)
                    .next_power_of_two()
                    .max(4)
            };
            let next_cb = new_coll_keys
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
                .max(old_cb.saturating_mul(2))
                .max(4);
            let prev_cb = old_cb.max(if next_cb > 4 { next_cb / 2 } else { 0 });
            let peak_delta = prev_cb.saturating_add(next_cb).saturating_sub(old_cb);
            let coll_stride = size_of::<([u64; 2], Vec<u32>)>().saturating_add(1);
            coll_growth = coll_growth.saturating_add(peak_delta.saturating_mul(coll_stride));
        }
        let (existing_cap_sum, max_existing_cap) =
            self.collisions
                .values()
                .fold((0_usize, 0_usize), |(sum, max_cap), chain| {
                    let cap = chain.capacity();
                    (sum.saturating_add(cap), max_cap.max(cap))
                });
        let chain_peak_elems = existing_cap_sum
            .saturating_add(max_existing_cap)
            .saturating_add(possible_collisions.saturating_mul(4));
        coll_growth.saturating_add(chain_peak_elems.saturating_mul(size_of::<u32>()))
    }

    /// Conservative worst-case heap byte growth (including collision-map
    /// buckets, chain backing, compact representative lanes, and `old + next`
    /// reallocation overlap) when inserting up to `additional_groups` new
    /// derived groups.
    #[inline]
    #[must_use]
    fn worst_case_growth_bytes(&self, additional_groups: usize) -> usize {
        if additional_groups == 0 {
            return 0;
        }
        let new_len = self.fps.len().saturating_add(additional_groups);
        let mut growth = 0_usize;

        if new_len > self.table.capacity() {
            let old_bytes = self.table.allocation_size();
            let next_bytes =
                estimate_flat_tag_table_bytes(new_len).max(old_bytes.saturating_mul(2));
            let prev_bytes = old_bytes.max(next_bytes / 2);
            growth = growth.saturating_add(
                prev_bytes
                    .saturating_add(next_bytes)
                    .saturating_sub(old_bytes),
            );
        }

        let vec_growth = |old_cap: usize, elem_size: usize| -> usize {
            if new_len <= old_cap {
                return 0;
            }
            let next_cap = new_len
                .next_power_of_two()
                .max(old_cap.saturating_mul(2))
                .max(4);
            let prev_cap = old_cap.max(if next_cap > 4 { next_cap / 2 } else { 0 });
            prev_cap
                .saturating_add(next_cap)
                .saturating_sub(old_cap)
                .saturating_mul(elem_size)
        };
        growth = growth
            .saturating_add(vec_growth(self.fps.capacity(), size_of::<[u64; 2]>()))
            .saturating_add(vec_growth(self.reps.capacity(), size_of::<DerivedFpRep>()))
            .saturating_add(vec_growth(
                self.compact_reps.capacity(),
                size_of::<CompactDerivedRep>(),
            ));

        growth.saturating_add(self.worst_case_collision_growth_bytes(additional_groups))
    }

    /// Conservative worst-case byte growth (including `old + next` reallocation
    /// overlap) when appending `add_bytes` into a byte arena currently at
    /// `(cur_len, old_cap)`.
    #[inline]
    #[must_use]
    fn estimate_byte_arena_growth(cur_len: usize, old_cap: usize, add_bytes: usize) -> usize {
        if add_bytes == 0 {
            return 0;
        }
        let new_len = cur_len.saturating_add(add_bytes);
        if new_len <= old_cap {
            return 0;
        }
        let prev_cap = old_cap.max(new_len);
        let next_cap = prev_cap.saturating_mul(2).max(8);
        prev_cap.saturating_add(next_cap).saturating_sub(old_cap)
    }

    /// Conservative worst-case heap byte growth when appending owned fallback
    /// keys with byte `lengths` into [`Self::owned_arena`].
    #[inline]
    #[must_use]
    fn estimate_owned_arena_growth(&self, lengths: impl IntoIterator<Item = usize>) -> usize {
        let mut add_bytes = 0_usize;
        for len in lengths {
            add_bytes = add_bytes.saturating_add(len);
        }
        Self::estimate_byte_arena_growth(
            self.owned_arena.len(),
            self.owned_arena.capacity(),
            add_bytes,
        )
    }

    /// Conservative worst-case heap byte growth when caching `add_bytes` of
    /// out-of-line dictionary representatives in [`Self::rep_arena`].
    #[inline]
    #[must_use]
    fn estimate_rep_arena_growth(&self, add_bytes: usize) -> usize {
        Self::estimate_byte_arena_growth(self.rep_arena.len(), self.rep_arena.capacity(), add_bytes)
    }

    /// Conservative worst-case peak heap bytes (including `old + next`
    /// reallocation overlap) for a fresh byte arena growing to `total_bytes`.
    #[inline]
    #[must_use]
    fn estimate_fresh_owned_arena_peak_bytes(total_bytes: usize) -> usize {
        if total_bytes == 0 {
            return 0;
        }
        total_bytes.saturating_mul(3).max(8)
    }

    /// Returns already-materialized exact derived bytes for group `gid` if
    /// available (`Inline`, `Arena`, or `Owned`), without touching any
    /// dictionary.
    #[inline]
    #[must_use]
    fn cached_bytes_of(&self, gid: usize) -> Option<&[u8]> {
        match self.compact_reps[gid] {
            CompactDerivedRep::Inline { len, ref bytes } => Some(&bytes[..usize::from(len)]),
            CompactDerivedRep::Arena { offset, len, .. } => {
                let start = offset as usize;
                Some(&self.rep_arena[start..start + len as usize])
            }
            CompactDerivedRep::Owned => match self.reps[gid] {
                DerivedFpRep::Owned { offset, len } => Some(self.owned_slice(offset, len)),
                _ => None,
            },
            CompactDerivedRep::Unresolved
            | CompactDerivedRep::Null
            | CompactDerivedRep::PrefixOnly { .. } => None,
        }
    }

    /// Encodes `bytes` as a [`CompactDerivedRep`], storing `<= 24` bytes inline
    /// and caching longer slices in [`Self::rep_arena`] whenever spare capacity
    /// exists or `allow_rep_arena_grow` is permitted.
    fn store_compact_rep(&mut self, bytes: &[u8], allow_rep_arena_grow: bool) -> CompactDerivedRep {
        if bytes.len() <= COMPACT_DERIVED_INLINE_MAX {
            return CompactDerivedRep::from_bytes_no_arena(bytes);
        }
        let mut prefix = [0_u8; COMPACT_DERIVED_PREFIX_LEN];
        prefix.copy_from_slice(&bytes[..COMPACT_DERIVED_PREFIX_LEN]);
        let needed = self.rep_arena.len().checked_add(bytes.len());
        let fits_u32 = needed.is_some_and(|e| u32::try_from(e).is_ok());
        let can_write = fits_u32
            && needed.is_some_and(|e| e <= self.rep_arena.capacity() || allow_rep_arena_grow);
        if can_write {
            let offset = u32::try_from(self.rep_arena.len()).expect("checked <= u32::MAX");
            let len = u32::try_from(bytes.len()).expect("checked <= u32::MAX");
            self.rep_arena.extend_from_slice(bytes);
            CompactDerivedRep::Arena {
                offset,
                len,
                prefix,
            }
        } else {
            CompactDerivedRep::PrefixOnly {
                len: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
                prefix,
            }
        }
    }

    /// Tests whether candidate group `cand_idx` has exact derived bytes equal
    /// to `target`, resolving and caching `cand_idx` at most once when
    /// previously unresolved.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or front-coded decode errors.
    fn cand_matches_bytes(
        &mut self,
        cand_idx: usize,
        target: &[u8],
        registry: &DictRegistry,
        cand_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        allow_rep_arena_grow: bool,
    ) -> DataFusionResult<bool> {
        if self.compact_reps[cand_idx].fast_neq_bytes(target) {
            return Ok(false);
        }
        if let Some(cached) = self.cached_bytes_of(cand_idx) {
            return Ok(cached == target);
        }
        let DerivedFpRep::DictCode { slot, code } = self.reps[cand_idx] else {
            return Ok(false);
        };
        #[cfg(test)]
        {
            self.rep_resolutions = self.rep_resolutions.saturating_add(1);
        }
        let pattern = self.pattern;
        with_dict_code_derived_bytes(slot, code, pattern, registry, cand_scratch, |opt| {
            let Some(cand_bytes) = opt else {
                return Ok(false);
            };
            let stored = self.store_compact_rep(cand_bytes, allow_rep_arena_grow);
            self.compact_reps[cand_idx] = stored;
            Ok(cand_bytes == target)
        })
    }

    /// Finds an existing group in `[head_gid]` + `self.collisions[fp]` whose
    /// exact derived bytes equal `target`, caching any resolved candidate once.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or front-coded decode errors.
    fn find_matching_by_bytes(
        &mut self,
        fp: [u64; 2],
        head_gid: u32,
        target: &[u8],
        registry: &DictRegistry,
        cand_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        allow_rep_arena_grow: bool,
    ) -> DataFusionResult<Option<usize>> {
        if self.cand_matches_bytes(
            head_gid as usize,
            target,
            registry,
            cand_scratch,
            allow_rep_arena_grow,
        )? {
            return Ok(Some(head_gid as usize));
        }
        let chain_len = self.collisions.get(&fp).map_or(0, Vec::len);
        for i in 0..chain_len {
            let cand_idx = self.collisions[&fp][i] as usize;
            if self.cand_matches_bytes(
                cand_idx,
                target,
                registry,
                cand_scratch,
                allow_rep_arena_grow,
            )? {
                return Ok(Some(cand_idx));
            }
        }
        Ok(None)
    }

    /// Returns an existing group id sharing `fp` whose provenance equals `rep`
    /// with zero dictionary byte reads.
    #[inline]
    fn find_matching_provenance(
        &self,
        fp: [u64; 2],
        head_gid: u32,
        rep: DerivedFpRep,
    ) -> Option<usize> {
        if self.reps[head_gid as usize] == rep {
            return Some(head_gid as usize);
        }
        if let Some(chain) = self.collisions.get(&fp) {
            for &cand in chain {
                if self.reps[cand as usize] == rep {
                    return Some(cand as usize);
                }
            }
        }
        None
    }

    /// Appends a new non-null group with `fp`, `rep`, and `compact` to this
    /// table and indexes it in `self.table` or `self.collisions`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if group count exceeds
    /// `u32::MAX`.
    fn push_derived_group(
        &mut self,
        fp: [u64; 2],
        rep: DerivedFpRep,
        compact: CompactDerivedRep,
        is_collision: bool,
    ) -> DataFusionResult<(usize, bool)> {
        let next_gid = u32::try_from(self.fps.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "derived fingerprint group count exceeded u32::MAX".to_owned(),
            )
        })?;
        self.fps.push(fp);
        self.reps.push(rep);
        self.compact_reps.push(compact);
        if is_collision {
            self.collisions.entry(fp).or_default().push(next_gid);
        } else {
            let th = table_hash(fp[0]);
            let fps = &self.fps;
            let _ = self.table.get_or_insert_with(
                th,
                |&gid| fps[gid as usize] == fp,
                |&gid| table_hash(fps[gid as usize][0]),
                || next_gid,
            );
        }
        Ok((next_gid as usize, true))
    }

    /// Interns a derived representative using provenance equality first,
    /// compact inline/arena equality second, and at-most-once lazy dictionary
    /// resolution only on cross-provenance fingerprint matches.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if group count exceeds
    /// `u32::MAX`, or propagates dictionary resolution errors.
    fn intern_rep_with_hint(
        &mut self,
        incoming: IncomingDerivedRep<'_>,
        registry: &DictRegistry,
        scratch: &mut DerivedRepResolveScratch,
        allow_rep_arena_grow: bool,
    ) -> DataFusionResult<(usize, bool)> {
        if incoming.rep == DerivedFpRep::Null {
            return Ok(self.intern_null());
        }
        let th = table_hash(incoming.fp[0]);
        let existing_head = self
            .table
            .find(th, |&gid| self.fps[gid as usize] == incoming.fp)
            .copied();
        let Some(head_gid) = existing_head else {
            let stored = if let Some(bytes) = incoming.bytes {
                self.store_compact_rep(bytes, allow_rep_arena_grow)
            } else if matches!(
                incoming.compact,
                CompactDerivedRep::Inline { .. } | CompactDerivedRep::PrefixOnly { .. }
            ) {
                incoming.compact
            } else {
                CompactDerivedRep::Unresolved
            };
            return self.push_derived_group(incoming.fp, incoming.rep, stored, false);
        };
        if let Some(matched) = self.find_matching_provenance(incoming.fp, head_gid, incoming.rep) {
            return Ok((matched, false));
        }
        let direct_bytes = incoming.bytes.or_else(|| incoming.compact.inline_bytes());
        if let Some(inc_bytes) = direct_bytes {
            if let Some(matched) = self.find_matching_by_bytes(
                incoming.fp,
                head_gid,
                inc_bytes,
                registry,
                &mut scratch.candidate,
                allow_rep_arena_grow,
            )? {
                return Ok((matched, false));
            }
            let stored = self.store_compact_rep(inc_bytes, allow_rep_arena_grow);
            return self.push_derived_group(incoming.fp, incoming.rep, stored, true);
        }
        let DerivedFpRep::DictCode { slot, code } = incoming.rep else {
            return self.push_derived_group(
                incoming.fp,
                incoming.rep,
                CompactDerivedRep::Unresolved,
                true,
            );
        };
        #[cfg(test)]
        {
            self.rep_resolutions = self.rep_resolutions.saturating_add(1);
        }
        let pattern = self.pattern;
        with_dict_code_derived_bytes(
            slot,
            code,
            pattern,
            registry,
            &mut scratch.incoming,
            |opt| {
                let Some(lhs_bytes) = opt else {
                    return self.push_derived_group(
                        incoming.fp,
                        incoming.rep,
                        CompactDerivedRep::Unresolved,
                        true,
                    );
                };
                if let Some(matched) = self.find_matching_by_bytes(
                    incoming.fp,
                    head_gid,
                    lhs_bytes,
                    registry,
                    &mut scratch.candidate,
                    allow_rep_arena_grow,
                )? {
                    return Ok((matched, false));
                }
                let stored = self.store_compact_rep(lhs_bytes, allow_rep_arena_grow);
                self.push_derived_group(incoming.fp, incoming.rep, stored, true)
            },
        )
    }

    /// Shared interning operation for a derived key fingerprint `fp` and
    /// representative `rep` without caller-supplied compact hints.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if group count exceeds
    /// `u32::MAX`, or propagates dictionary resolution errors.
    #[cfg(test)]
    fn intern_rep(
        &mut self,
        fp: [u64; 2],
        rep: DerivedFpRep,
        registry: &DictRegistry,
    ) -> DataFusionResult<(usize, bool)> {
        let mut scratch = DerivedRepResolveScratch::default();
        self.intern_rep_with_hint(
            IncomingDerivedRep {
                fp,
                rep,
                compact: CompactDerivedRep::Unresolved,
                bytes: None,
            },
            registry,
            &mut scratch,
            true,
        )
    }

    /// Interns an already-evaluated non-null derived key `bytes` with
    /// fingerprint `fp`, verifying exact derived-byte equality on fingerprint
    /// matches and copying `bytes` into [`Self::owned_arena`] only when no
    /// equal group exists yet.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if group count or
    /// accumulated owned fallback arena size would exceed `u32::MAX` bytes, or
    /// propagates dictionary resolution errors.
    #[inline]
    fn intern_owned_fp(
        &mut self,
        fp: [u64; 2],
        bytes: &[u8],
        registry: &DictRegistry,
    ) -> DataFusionResult<(usize, bool)> {
        let mut scratch = DerivedRepResolveScratch::default();
        self.intern_owned_fp_with_scratch(fp, bytes, registry, &mut scratch, true)
    }

    /// Scratch-reusing variant of [`Self::intern_owned_fp`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if group count or owned
    /// arena size exceeds `u32::MAX`, or propagates dictionary resolution errors.
    fn intern_owned_fp_with_scratch(
        &mut self,
        fp: [u64; 2],
        bytes: &[u8],
        registry: &DictRegistry,
        scratch: &mut DerivedRepResolveScratch,
        allow_rep_arena_grow: bool,
    ) -> DataFusionResult<(usize, bool)> {
        let th = table_hash(fp[0]);
        let existing_head = self
            .table
            .find(th, |&gid| self.fps[gid as usize] == fp)
            .copied();
        if let Some(head_gid) = existing_head
            && let Some(matched) = self.find_matching_by_bytes(
                fp,
                head_gid,
                bytes,
                registry,
                &mut scratch.candidate,
                allow_rep_arena_grow,
            )?
        {
            return Ok((matched, false));
        }
        let end = self
            .owned_arena
            .len()
            .checked_add(bytes.len())
            .filter(|&e| u32::try_from(e).is_ok())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(
                    "derived fallback owned key arena exceeded u32::MAX bytes".to_owned(),
                )
            })?;
        let offset = u32::try_from(self.owned_arena.len()).expect("checked <= u32::MAX");
        let len = u32::try_from(end - self.owned_arena.len()).expect("checked <= u32::MAX");
        self.owned_arena.extend_from_slice(bytes);
        self.push_derived_group(
            fp,
            DerivedFpRep::Owned { offset, len },
            CompactDerivedRep::Owned,
            existing_head.is_some(),
        )
    }

    /// Returns the owned derived key byte slice for `(offset, len)`.
    #[inline]
    #[must_use]
    fn owned_slice(&self, offset: u32, len: u32) -> &[u8] {
        let start = offset as usize;
        &self.owned_arena[start..start + len as usize]
    }

    /// Interns the SQL `NULL` group, returning `(group_id, is_new)`.
    #[inline]
    fn intern_null(&mut self) -> (usize, bool) {
        if let Some(gid) = self.null_group {
            return (gid, false);
        }
        let gid = self.fps.len();
        self.fps.push([0, 0]);
        self.reps.push(DerivedFpRep::Null);
        self.compact_reps.push(CompactDerivedRep::Null);
        self.null_group = Some(gid);
        (gid, true)
    }
}

/// Cross-file dictionary-domain grouped aggregate accumulator.
///
/// Stores `COUNT(*)` / `COUNT(col)` states in dense contiguous `Vec<u64>`
/// column lanes (8 bytes/group, zero per-group heap allocations), allocates
/// [`DeferredStringExtremum`] lanes only when `MIN`/`MAX` string aggregates are
/// present, and allocates [`LengthSumCount`] / `u64` length lanes only when
/// length-derived aggregates (`AVG`/`SUM`/`MIN`/`MAX` of `char_length` /
/// `octet_length`) are present.
pub(crate) struct DictGroupAccumulator {
    /// Cross-file group key identity table (`64-bit hash + exact byte equality`).
    keys: GroupKeyTable,
    /// Dense contiguous `u64` count lanes (`count_lanes[lane][group_id]`).
    count_lanes: Vec<Vec<u64>>,
    /// Dense contiguous extremum lanes (`extremum_lanes[lane][group_id]`),
    /// empty for COUNT-only plans.
    extremum_lanes: Vec<Vec<DeferredStringExtremum>>,
    /// Dense contiguous `(sum: u128, count: u64)` length lanes for
    /// `AVG`/`SUM` of `char_length`/`octet_length`.
    len_sum_lanes: Vec<Vec<LengthSumCount>>,
    /// Dense contiguous `u64` length lanes (`LEN_MINMAX_EMPTY` = empty) for
    /// `MIN`/`MAX` of `char_length`/`octet_length`.
    len_minmax_lanes: Vec<Vec<u64>>,
    /// Mapping from aggregate index `0..aggs.len()` to its dense storage lane.
    agg_slots: Vec<AggLaneSlot>,
    /// Pinned [`RetainedFlatDict`] registry backing deferred `MIN`/`MAX` locators.
    registry: DictRegistry,
    /// Ordered aggregate descriptors.
    aggs: Vec<DictGroupAggKind>,
    /// Precomputed flag indicating whether any aggregate is `CountSameCol`.
    has_count_same_col: bool,
    /// Precomputed flag indicating whether any length aggregate needs byte length.
    has_byte_len_agg: bool,
    /// Precomputed flag indicating whether any length aggregate needs char length.
    has_char_len_agg: bool,
    /// Incremental heap byte total for [`DeferredStringExtremum::Owned`]
    /// fallback buffers, keeping [`Self::allocated_bytes`] `O(1)`.
    owned_extremum_bytes: usize,
    /// Optional query-scoped native derived-key cache shared across workers.
    derived_key_cache: Option<Arc<DerivedDictKeyCache>>,
    /// Lazy `16 B/code` derived `Fp128` group key table retaining representative
    /// `(dict_slot, rep_code)` provenance so derived grouping performs zero
    /// string arena copies during interning.
    derived_fp_keys: Option<DerivedFpGroupKeys>,
    /// Diagnostic count of Unicode character-length scans evaluated.
    #[cfg(test)]
    char_len_evals: usize,
    /// Diagnostic count of hash-table intern calls on derived `key_expr` runs
    /// (for verifying adjacent equal-derived-key run collapse in unit tests).
    #[cfg(test)]
    derived_key_interns: usize,
    /// Diagnostic count of Pass-2 flushes executed via native zero-copy
    /// derived-key evaluation (bypassing Arrow `StringViewBuilder` + regex).
    #[cfg(test)]
    native_derived_flushes: usize,
    /// Diagnostic count of Pass-2 flushes executed in dense dictionary-order
    /// scan mode (for verifying adaptive sparse vs dense walk selection).
    #[cfg(test)]
    dense_walk_flushes: usize,
    /// Diagnostic count of Pass-2 flushes executed in sparse `touched`-list
    /// mode (for verifying adaptive sparse vs dense walk selection).
    #[cfg(test)]
    sparse_walk_flushes: usize,
}

mod accumulator;
pub mod compact;
mod derived_cache;
#[cfg(test)]
mod derived_fold_tests;
mod ingest;
mod merge;
mod output;
#[cfg(test)]
mod tests;

pub(crate) use compact::*;
pub(crate) use derived_cache::DerivedDictKeyCache;
#[cfg(test)]
use derived_cache::{CachedPrefixDelimDict, PrefixDelimCacheSlot};
use derived_cache::{CachedPrefixDelimLookup, PrefixDelimChunkCursor};
