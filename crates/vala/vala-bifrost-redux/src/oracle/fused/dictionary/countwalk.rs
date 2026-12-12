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
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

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
use datafusion::physical_expr_common::binary_view_map::prefetch_slice_element;
use datafusion::scalar::ScalarValue;
use num_traits::ToPrimitive as _;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::VarBinViewArray;
use vortex::mask::Mask;

use super::DictWorkDiagnosticCounts;
use super::front_light::SliceCodeCounter;
use crate::oracle::fused::keys::strings::{
    BYTE_HASHER_SEED, INLINE_STR_MAX, STRING_ARENA_SLAB_BYTES, StringArena,
};
use crate::oracle::fused::keys::{GroupKey, GroupKeyTable};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::fused::spec::AggregateOutputMode;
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
            Self::FrontCodedFingerprints(_) => Err(DataFusionError::Internal(
                "front-coded fingerprint dictionary does not support byte_len without decoding"
                    .into(),
            )),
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
/// `(dict_slot, rep_code)` provenance so derived grouping performs **zero**
/// string arena copies during interning and resolves derived bytes lazily ONLY
/// for surviving output rows.
struct DerivedFpGroupKeys {
    /// Map from 128-bit derived fingerprint `[fp_lo, fp_hi]` to group id.
    table: HashMap<[u64; 2], u32>,
    /// Per-group 128-bit derived fingerprints (`[fp_lo, fp_hi]`), or `[0, 0]`
    /// for the SQL `NULL` group.
    fps: Vec<[u64; 2]>,
    /// Per-group representative provenance.
    reps: Vec<DerivedFpRep>,
    /// Byte arena backing [`DerivedFpRep::Owned`] fallback keys (remains
    /// 0 bytes when all groups originate from dictionary batches).
    owned_arena: Vec<u8>,
    /// Group index of SQL `NULL`, if observed.
    null_group: Option<usize>,
    /// Active prefix-delim extraction pattern for lazy survivor rendering.
    pattern: PrefixDelimPattern,
}

impl DerivedFpGroupKeys {
    /// Creates an empty derived `Fp128` group key table for `pattern`.
    #[must_use]
    fn new(pattern: PrefixDelimPattern) -> Self {
        Self {
            table: HashMap::new(),
            fps: Vec::new(),
            reps: Vec::new(),
            owned_arena: Vec::new(),
            null_group: None,
            pattern,
        }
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
        self.fps.clear();
        self.reps.clear();
        self.owned_arena.clear();
        self.null_group = None;
    }

    /// Returns bytes currently allocated by this table's index, provenance, and
    /// fallback arena lanes.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        let map_buckets = if self.table.capacity() == 0 {
            0
        } else {
            self.table
                .capacity()
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
        };
        let map_bytes = map_buckets.saturating_mul(size_of::<([u64; 2], u32)>().saturating_add(1));
        map_bytes
            .saturating_add(self.fps.capacity().saturating_mul(size_of::<[u64; 2]>()))
            .saturating_add(
                self.reps
                    .capacity()
                    .saturating_mul(size_of::<DerivedFpRep>()),
            )
            .saturating_add(self.owned_arena.capacity())
    }

    /// Conservative worst-case peak heap bytes (including `old + next`
    /// reallocation overlap during incremental power-of-two growth) for a
    /// fresh [`DerivedFpGroupKeys`] growing to `expected_groups` entries.
    #[inline]
    #[must_use]
    fn estimate_growth_peak_bytes(expected_groups: usize) -> usize {
        if expected_groups == 0 {
            return 0;
        }
        let next_buckets = expected_groups
            .saturating_mul(8)
            .div_ceil(7)
            .next_power_of_two();
        let prev_buckets = next_buckets / 2;
        let entry_stride = size_of::<([u64; 2], u32)>().saturating_add(1);
        let next_vec_cap = expected_groups.next_power_of_two().max(4);
        let prev_vec_cap = if next_vec_cap > 4 {
            next_vec_cap / 2
        } else {
            0
        };
        prev_buckets
            .saturating_add(next_buckets)
            .saturating_mul(entry_stride)
            .saturating_add(
                prev_vec_cap
                    .saturating_add(next_vec_cap)
                    .saturating_mul(size_of::<[u64; 2]>()),
            )
            .saturating_add(
                prev_vec_cap
                    .saturating_add(next_vec_cap)
                    .saturating_mul(size_of::<DerivedFpRep>()),
            )
    }

    /// Conservative worst-case heap byte growth (including `old + next`
    /// reallocation overlap across one or more power-of-two doublings) when
    /// inserting up to `additional_groups` new derived groups.
    #[inline]
    #[must_use]
    fn worst_case_growth_bytes(&self, additional_groups: usize) -> usize {
        if additional_groups == 0 {
            return 0;
        }
        let new_len = self.fps.len().saturating_add(additional_groups);
        let mut growth = 0_usize;

        if new_len > self.table.capacity() {
            let old_buckets = if self.table.capacity() == 0 {
                0
            } else {
                self.table
                    .capacity()
                    .saturating_mul(8)
                    .div_ceil(7)
                    .next_power_of_two()
            };
            let next_buckets = new_len
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
                .max(old_buckets.saturating_mul(2));
            let prev_buckets = old_buckets.max(next_buckets / 2);
            let entry_stride = size_of::<([u64; 2], u32)>().saturating_add(1);
            let peak_delta = prev_buckets
                .saturating_add(next_buckets)
                .saturating_sub(old_buckets);
            growth = growth.saturating_add(peak_delta.saturating_mul(entry_stride));
        }

        if new_len > self.fps.capacity() {
            let old_cap = self.fps.capacity();
            let next_cap = new_len
                .next_power_of_two()
                .max(old_cap.saturating_mul(2))
                .max(4);
            let prev_cap = old_cap.max(if next_cap > 4 { next_cap / 2 } else { 0 });
            let peak_delta = prev_cap.saturating_add(next_cap).saturating_sub(old_cap);
            growth = growth.saturating_add(peak_delta.saturating_mul(size_of::<[u64; 2]>()));
        }

        if new_len > self.reps.capacity() {
            let old_cap = self.reps.capacity();
            let next_cap = new_len
                .next_power_of_two()
                .max(old_cap.saturating_mul(2))
                .max(4);
            let prev_cap = old_cap.max(if next_cap > 4 { next_cap / 2 } else { 0 });
            let peak_delta = prev_cap.saturating_add(next_cap).saturating_sub(old_cap);
            growth = growth.saturating_add(peak_delta.saturating_mul(size_of::<DerivedFpRep>()));
        }

        growth
    }

    /// Conservative worst-case heap byte growth (including `old + next`
    /// reallocation overlap for arbitrary non-power-of-two `Vec::extend_from_slice`
    /// growth) when appending owned fallback keys with byte `lengths` into
    /// [`Self::owned_arena`].
    #[inline]
    #[must_use]
    fn estimate_owned_arena_growth(&self, lengths: impl IntoIterator<Item = usize>) -> usize {
        let mut add_bytes = 0_usize;
        for len in lengths {
            add_bytes = add_bytes.saturating_add(len);
        }
        if add_bytes == 0 {
            return 0;
        }
        let new_len = self.owned_arena.len().saturating_add(add_bytes);
        let old_cap = self.owned_arena.capacity();
        if new_len <= old_cap {
            return 0;
        }
        // `Vec::extend_from_slice` may grow to an exact non-power-of-two size
        // `prev_cap < new_len`, then double to `2 * prev_cap` on the next
        // byte; worst-case live overlap is `prev_cap + 2 * prev_cap = 3 * new_len`.
        let prev_cap = old_cap.max(new_len);
        let next_cap = prev_cap.saturating_mul(2).max(8);
        prev_cap.saturating_add(next_cap).saturating_sub(old_cap)
    }

    /// Conservative worst-case peak heap bytes (including `old + next`
    /// reallocation overlap for non-power-of-two `Vec::extend_from_slice`
    /// growth) for a fresh [`Self::owned_arena`] growing to `total_bytes`.
    #[inline]
    #[must_use]
    fn estimate_fresh_owned_arena_peak_bytes(total_bytes: usize) -> usize {
        if total_bytes == 0 {
            return 0;
        }
        total_bytes.saturating_mul(3).max(8)
    }

    /// Interns a non-null derived `fp` with representative `(dict_slot, rep_code)`
    /// provenance without copying any string bytes into an arena.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct derived groups exceeds `u32::MAX`
    /// (unreachable in memory).
    #[inline]
    fn intern_fp(&mut self, fp: [u64; 2], dict_slot: u32, rep_code: u32) -> (usize, bool) {
        if let Some(&gid) = self.table.get(&fp) {
            return (gid as usize, false);
        }
        let next_gid = u32::try_from(self.fps.len()).expect("derived group count fits in u32");
        self.fps.push(fp);
        self.reps.push(DerivedFpRep::DictCode {
            slot: dict_slot,
            code: rep_code,
        });
        self.table.insert(fp, next_gid);
        (next_gid as usize, true)
    }

    /// Interns an already-evaluated non-null derived key `bytes` with
    /// fingerprint `fp`, copying `bytes` into [`Self::owned_arena`] only when
    /// `fp` is not already present in [`Self::table`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if group count or
    /// accumulated owned fallback arena size would exceed `u32::MAX` bytes.
    #[inline]
    fn intern_owned_fp(&mut self, fp: [u64; 2], bytes: &[u8]) -> DataFusionResult<(usize, bool)> {
        if let Some(&gid) = self.table.get(&fp) {
            return Ok((gid as usize, false));
        }
        let next_gid = u32::try_from(self.fps.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "derived fingerprint group count exceeded u32::MAX".to_owned(),
            )
        })?;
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
        self.fps.push(fp);
        self.reps.push(DerivedFpRep::Owned { offset, len });
        self.table.insert(fp, next_gid);
        Ok((next_gid as usize, true))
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
        self.null_group = Some(gid);
        (gid, true)
    }
}

/// Cached per-dictionary [`PrefixDelimPattern`] `16 B/code` derived `Fp128`
/// key-image table built in a single sweep with adjacent-value fingerprint
/// reuse and representative code provenance (zero intermediary canonicalization
/// hash tables).
///
/// Pins `_pin` so the underlying dictionary address cannot suffer ABA reuse
/// while cached, and holds `_reservation` so every allocated byte is
/// continuously accounted for against the query [`MemoryPool`].
pub(crate) struct CachedPrefixDelimDict {
    /// Per-code 128-bit derived key fingerprints (`[fp_lo, fp_hi]`, 16 B/code)
    /// where `fp_lo` matches `LocalByteHasher::with_seed(BYTE_HASHER_SEED)`.
    fingerprints: Vec<[u64; 2]>,
    /// Optional per-code validity bitmap (`None` when all dictionary codes are
    /// valid), distinguishing SQL `NULL` codes from valid derived entries.
    validity: Option<vortex::buffer::BitBuffer>,
    /// Pinned dictionary backing storage preventing pointer ABA reuse.
    _pin: DictValuesSlice,
    /// Continuous memory reservation covering [`Self::fingerprints`],
    /// [`Self::validity`], and pinned `dict_slice.owned_heap_bytes()`.
    _reservation: FusedReservation,
    /// Diagnostic count of adjacent-value fingerprint reuses during the
    /// single-pass build.
    #[cfg(test)]
    adjacent_reuses: usize,
    /// Diagnostic count of dictionary entries visited during the single-pass
    /// build (proving `entries_visited == dict_len`).
    #[cfg(test)]
    entries_visited: usize,
}

impl CachedPrefixDelimDict {
    /// Returns the 128-bit derived key fingerprint `[fp_lo, fp_hi]` for `code`,
    /// or `None` when `code` is out of bounds or SQL `NULL`.
    #[inline]
    #[must_use]
    fn fp128(&self, code: u32) -> Option<[u64; 2]> {
        let idx = usize::try_from(code).ok()?;
        let fp = *self.fingerprints.get(idx)?;
        if self.validity.as_ref().is_some_and(|bits| !bits.value(idx)) {
            return None;
        }
        Some(fp)
    }

    /// Returns the number of dictionary codes covered by this key-image table.
    #[cfg(test)]
    #[must_use]
    fn len(&self) -> usize {
        self.fingerprints.len()
    }

    /// Returns the number of adjacent-value fingerprint reuses recorded during
    /// the single-pass build.
    #[cfg(test)]
    #[must_use]
    fn adjacent_reuses(&self) -> usize {
        self.adjacent_reuses
    }

    /// Returns the number of dictionary entries visited during the single-pass
    /// build.
    #[cfg(test)]
    #[must_use]
    fn entries_visited(&self) -> usize {
        self.entries_visited
    }
}

/// Per-dictionary single-flight slot inside [`DerivedDictKeyCache`].
///
/// Concurrent misses for the same dictionary identity serialize on
/// [`Self::build_gate`] so only one worker builds and hashes the derived table,
/// while subsequent reads hit [`Self::ready`] lock-free without touching the
/// build gate.
struct PrefixDelimCacheSlot {
    /// Published cached dictionary once built (lock-free read on hits).
    ready: OnceLock<Arc<CachedPrefixDelimDict>>,
    /// Single-flight gate ensuring at most one concurrent builder per key.
    build_gate: Mutex<()>,
}

impl PrefixDelimCacheSlot {
    /// Creates an empty single-flight cache slot.
    #[must_use]
    const fn new() -> Self {
        Self {
            ready: OnceLock::new(),
            build_gate: Mutex::new(()),
        }
    }
}

/// Map of single-flight slots paired with its continuous cache-level
/// [`FusedReservation`].
struct DerivedDictKeyCacheMap {
    /// Map from `DictValuesSlice::identity_key()` to its single-flight slot.
    slots: HashMap<(u8, usize, usize), Arc<PrefixDelimCacheSlot>>,
    /// Continuous memory reservation covering [`Self::slots`] capacity and all
    /// inserted [`PrefixDelimCacheSlot`] allocations.
    map_res: FusedReservation,
}

impl DerivedDictKeyCacheMap {
    /// Estimates bytes required for `self.slots` plus `extra_slots` new
    /// [`PrefixDelimCacheSlot`] entries, conservatively accounting for
    /// `HashMap` capacity doubling and power-of-two bucket/control-byte
    /// overhead when `self.slots.len() + extra_slots > self.slots.capacity()`.
    #[inline]
    #[must_use]
    fn estimated_bytes(&self, extra_slots: usize) -> usize {
        let next_len = self.slots.len().saturating_add(extra_slots);
        let cur_cap = self.slots.capacity();
        let next_cap = if extra_slots > 0 && next_len > cur_cap {
            cur_cap.max(4).saturating_mul(2).max(next_len)
        } else {
            cur_cap.max(next_len)
        };
        let table_buckets = if next_cap == 0 {
            0
        } else {
            next_cap.saturating_mul(8).div_ceil(7).next_power_of_two()
        };
        let entry_stride =
            size_of::<((u8, usize, usize), Arc<PrefixDelimCacheSlot>)>().saturating_add(1);
        table_buckets
            .saturating_mul(entry_stride)
            .saturating_add(next_len.saturating_mul(size_of::<PrefixDelimCacheSlot>()))
    }
}

/// Query-scoped shared cache of native [`PrefixDelimPattern`] dictionary
/// evaluations keyed by [`DictValuesSlice::identity_key`].
///
/// Ensures each shared dictionary's URL host extraction and 64-bit hashing is
/// computed at most once across all worker flushes in the query (even under
/// concurrent misses via per-key single-flight coordination), while
/// pre-admitting map/slot storage, cache entries, and pinned `DictValuesSlice`
/// heap bytes against `pool` and gracefully skipping caching (falling back to
/// zero-copy uncached extraction) when `pool` headroom is tight.
pub(crate) struct DerivedDictKeyCache {
    /// Query memory pool governing cache entry pre-admission.
    pool: Arc<dyn MemoryPool>,
    /// RwLock-protected map of single-flight slots and its cache-level
    /// reservation.
    entries: RwLock<DerivedDictKeyCacheMap>,
    /// Diagnostic count of cross-flush / cross-worker cache hits.
    #[cfg(test)]
    hits: AtomicUsize,
    /// Diagnostic count of cache misses that populated a new dictionary entry.
    #[cfg(test)]
    misses: AtomicUsize,
}

impl DerivedDictKeyCache {
    /// Creates an empty query-scoped [`DerivedDictKeyCache`] backed by `pool`.
    #[must_use]
    pub(crate) fn new(pool: Arc<dyn MemoryPool>) -> Self {
        let map_res = FusedReservation::new("FusedDictGroupExec[derived_key_cache_map]", &pool);
        Self {
            pool,
            entries: RwLock::new(DerivedDictKeyCacheMap {
                slots: HashMap::new(),
                map_res,
            }),
            #[cfg(test)]
            hits: AtomicUsize::new(0),
            #[cfg(test)]
            misses: AtomicUsize::new(0),
        }
    }

    /// Returns `(hits, misses)` recorded by this cache (for unit tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn hit_miss_counts(&self) -> (usize, usize) {
        (
            self.hits.load(AtomicOrdering::Relaxed),
            self.misses.load(AtomicOrdering::Relaxed),
        )
    }

    /// Looks up an already-built [`CachedPrefixDelimDict`] by dictionary
    /// identity without populating on miss.
    fn get_if_cached(&self, key: (u8, usize, usize)) -> Option<Arc<CachedPrefixDelimDict>> {
        let guard = self.entries.read().ok()?;
        let slot = guard.slots.get(&key)?;
        let found = slot.ready.get().map(Arc::clone);
        #[cfg(test)]
        if found.is_some() {
            self.hits.fetch_add(1, AtomicOrdering::Relaxed);
        }
        found
    }

    /// Returns the cached [`CachedPrefixDelimDict`] for `dict_slice`,
    /// coordinating concurrent misses per `identity_key()` via a single-flight
    /// slot so only one worker builds and hashes the table.
    ///
    /// Pre-admits map/slot storage on the cache-level `map_res` BEFORE
    /// inserting a new slot, and charges `entries` capacity plus pinned
    /// `dict_slice.owned_heap_bytes()` on `CachedPrefixDelimDict._reservation`
    /// for the full cache lifetime. Returns `Ok(None)` without error if
    /// `self.pool` cannot admit either reservation so callers fall back
    /// seamlessly to uncached zero-copy per-code extraction.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    fn get_or_build_prefix_delim(
        &self,
        dict_slice: &DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Option<Arc<CachedPrefixDelimDict>>> {
        let key = dict_slice.identity_key();
        if let Some(cached) = self.get_if_cached(key) {
            return Ok(Some(cached));
        }

        // Obtain or insert the per-key single-flight slot under a brief write
        // lock, pre-admitting map + slot storage BEFORE inserting on miss.
        let slot = {
            let Ok(mut guard) = self.entries.write() else {
                return Ok(None);
            };
            if let Some(existing_slot) = guard.slots.get(&key) {
                Arc::clone(existing_slot)
            } else {
                let target_map_bytes = guard.estimated_bytes(1);
                if guard.map_res.sync_exact(target_map_bytes).is_err() {
                    return Ok(None);
                }
                let new_slot = Arc::new(PrefixDelimCacheSlot::new());
                guard.slots.insert(key, Arc::clone(&new_slot));
                let exact_map_bytes = guard.estimated_bytes(0);
                if guard.map_res.sync_exact(exact_map_bytes).is_err() {
                    guard.slots.remove(&key);
                    let shrunk_bytes = guard.estimated_bytes(0);
                    let _ = guard.map_res.sync_exact(shrunk_bytes);
                    return Ok(None);
                }
                new_slot
            }
        };

        // Serialize concurrent misses for the same dictionary identity so only
        // one worker builds/hashes while peers wait and reuse the published Arc.
        let Ok(_build_guard) = slot.build_gate.lock() else {
            return Ok(None);
        };
        if let Some(existing) = slot.ready.get() {
            #[cfg(test)]
            self.hits.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(Some(Arc::clone(existing)));
        }

        let dict_len = dict_slice.len();
        let validity_max_bytes = dict_len.div_ceil(8);
        let alloc_bytes = dict_len
            .saturating_mul(size_of::<[u64; 2]>())
            .saturating_add(validity_max_bytes)
            .saturating_add(dict_slice.owned_heap_bytes());
        let mut reservation =
            FusedReservation::new("FusedDictGroupExec[derived_key_cache]", &self.pool);
        if reservation.sync_exact(alloc_bytes).is_err() {
            return Ok(None);
        }
        let mut fingerprints: Vec<[u64; 2]> = Vec::new();
        if fingerprints.try_reserve_exact(dict_len).is_err() {
            return Ok(None);
        }

        let check_tail_newline = match dict_slice {
            DictValuesSlice::Flat(retained) => retained.flat().bytes.contains(&b'\n'),
            DictValuesSlice::VarBinView { .. } | DictValuesSlice::FrontCodedFingerprints(_) => true,
        };
        let is_sorted = dict_slice.is_sorted();
        let mut validity_builder: Option<vortex::buffer::BitBufferMut> = None;
        #[cfg(test)]
        let mut adjacent_reuses = 0_usize;
        #[cfg(test)]
        let mut entries_visited = 0_usize;

        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
            // Stream front-coded entries in a single pass with an O(max_derived_len)
            // adjacent-value buffer and zero full FlatDict expansion.
            let mut prev_derived: Vec<u8> = Vec::new();
            let mut prev_fp: Option<[u64; 2]> = None;
            let mut prev_res =
                FusedReservation::new("FusedDictGroupExec[derived_prev_scratch]", &self.pool);
            let mut stream_oom = false;
            let stream_res =
                fp_entry.visit_entries_streamed(Some(&self.pool), cancel, |code, opt_bytes| {
                    let idx = code as usize;
                    #[cfg(test)]
                    {
                        entries_visited = entries_visited.saturating_add(1);
                    }
                    let Some(bytes) = opt_bytes else {
                        let bits = validity_builder.get_or_insert_with(|| {
                            let mut b = vortex::buffer::BitBufferMut::new_set(dict_len);
                            b.unset(idx);
                            b
                        });
                        bits.unset(idx);
                        fingerprints.push([0_u64, 0_u64]);
                        prev_fp = None;
                        prev_derived.clear();
                        return Ok(());
                    };
                    let (out_slice, _) =
                        extract_prefix_delim_bytes(bytes, pattern, check_tail_newline);
                    let fp = if let Some(pfp) = prev_fp
                        && prev_derived.as_slice() == out_slice
                    {
                        #[cfg(test)]
                        {
                            adjacent_reuses = adjacent_reuses.saturating_add(1);
                        }
                        pfp
                    } else {
                        let computed = crate::oracle::vortex_scan::fp128_bytes(out_slice);
                        if out_slice.len() > prev_derived.capacity() {
                            let old_cap = prev_derived.capacity();
                            let next_cap = out_slice.len().next_power_of_two();
                            // Admit full `old + next` reallocation overlap BEFORE growing.
                            if prev_res
                                .sync_exact(old_cap.saturating_add(next_cap))
                                .is_err()
                            {
                                stream_oom = true;
                                return Err(DataFusionError::ResourcesExhausted(
                                    "memory pool exhausted growing derived adjacent-value buffer"
                                        .to_owned(),
                                ));
                            }
                            if prev_derived
                                .try_reserve_exact(next_cap.saturating_sub(prev_derived.len()))
                                .is_err()
                            {
                                let _ = prev_res.sync_exact(old_cap);
                                stream_oom = true;
                                return Err(DataFusionError::ResourcesExhausted(
                                    "allocator refused derived adjacent-value buffer".to_owned(),
                                ));
                            }
                            let _ = prev_res.sync_exact(prev_derived.capacity());
                        }
                        prev_derived.clear();
                        prev_derived.extend_from_slice(out_slice);
                        prev_fp = Some(computed);
                        computed
                    };
                    fingerprints.push(fp);
                    Ok(())
                });
            drop(prev_derived);
            drop(prev_res);
            match stream_res {
                Ok(()) => {}
                Err(DataFusionError::ResourcesExhausted(_)) if stream_oom => return Ok(None),
                Err(DataFusionError::ResourcesExhausted(_)) => return Ok(None),
                Err(err) => return Err(err),
            }
        } else {
            let mut prev_match: Option<(&[u8], [u64; 2])> = None;
            let mut prev_out: Option<(&[u8], [u64; 2])> = None;
            for idx in 0..dict_len {
                if (idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                #[cfg(test)]
                {
                    entries_visited = entries_visited.saturating_add(1);
                }
                let code = u32::try_from(idx).expect("dictionary code fits in u32");
                let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                    let bits = validity_builder.get_or_insert_with(|| {
                        let mut b = vortex::buffer::BitBufferMut::new_set(dict_len);
                        b.unset(idx);
                        b
                    });
                    bits.unset(idx);
                    fingerprints.push([0_u64, 0_u64]);
                    prev_match = None;
                    prev_out = None;
                    continue;
                };
                if is_sorted
                    && let Some((prefix_bytes, prev_fp)) = prev_match
                    && bytes.starts_with(prefix_bytes)
                    && (!check_tail_newline || !bytes[prefix_bytes.len()..].contains(&b'\n'))
                {
                    fingerprints.push(prev_fp);
                    #[cfg(test)]
                    {
                        adjacent_reuses = adjacent_reuses.saturating_add(1);
                    }
                    continue;
                }
                let (out_slice, matched_span) =
                    extract_prefix_delim_bytes(bytes, pattern, check_tail_newline);
                let fp = if let Some((p_out, p_fp)) = prev_out
                    && p_out == out_slice
                {
                    #[cfg(test)]
                    {
                        adjacent_reuses = adjacent_reuses.saturating_add(1);
                    }
                    p_fp
                } else {
                    let computed = crate::oracle::vortex_scan::fp128_bytes(out_slice);
                    prev_out = Some((out_slice, computed));
                    computed
                };
                fingerprints.push(fp);
                prev_match = if is_sorted && let Some((_, slash_pos)) = matched_span {
                    Some((&bytes[..=slash_pos], fp))
                } else {
                    None
                };
            }
        }

        let validity = validity_builder.map(vortex::buffer::BitBufferMut::freeze);
        let actual_validity_bytes = validity.as_ref().map_or(0, |_| dict_len.div_ceil(8));
        let exact_bytes = fingerprints
            .capacity()
            .saturating_mul(size_of::<[u64; 2]>())
            .saturating_add(actual_validity_bytes)
            .saturating_add(dict_slice.owned_heap_bytes());
        if reservation.sync_exact(exact_bytes).is_err() {
            return Ok(None);
        }

        let built = Arc::new(CachedPrefixDelimDict {
            fingerprints,
            validity,
            _pin: dict_slice.clone(),
            _reservation: reservation,
            #[cfg(test)]
            adjacent_reuses,
            #[cfg(test)]
            entries_visited,
        });
        let _ = slot.ready.set(Arc::clone(&built));
        #[cfg(test)]
        self.misses.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Some(built))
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

impl DictGroupAccumulator {
    /// Builds the dense lane layout metadata for `aggs`.
    fn build_lane_layout(aggs: &[DictGroupAggKind]) -> AggLaneLayout {
        let mut agg_slots = Vec::with_capacity(aggs.len());
        let mut num_count = 0_usize;
        let mut num_ext = 0_usize;
        let mut num_len_sum = 0_usize;
        let mut num_len_minmax = 0_usize;
        let mut has_count_same_col = false;
        let mut has_byte_len_agg = false;
        let mut has_char_len_agg = false;
        for kind in aggs {
            match kind {
                DictGroupAggKind::CountStar => {
                    agg_slots.push(AggLaneSlot::Count(num_count));
                    num_count += 1;
                }
                DictGroupAggKind::CountSameCol => {
                    agg_slots.push(AggLaneSlot::Count(num_count));
                    num_count += 1;
                    has_count_same_col = true;
                }
                DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. } => {
                    agg_slots.push(AggLaneSlot::Extremum(num_ext));
                    num_ext += 1;
                }
                DictGroupAggKind::AvgLengthSameCol { metric }
                | DictGroupAggKind::SumLengthSameCol { metric, .. } => {
                    agg_slots.push(AggLaneSlot::LenSum(num_len_sum));
                    num_len_sum += 1;
                    match metric {
                        LengthMetric::ByteLength => has_byte_len_agg = true,
                        LengthMetric::CharLength => has_char_len_agg = true,
                    }
                }
                DictGroupAggKind::MinLengthSameCol { metric, .. }
                | DictGroupAggKind::MaxLengthSameCol { metric, .. } => {
                    agg_slots.push(AggLaneSlot::LenMinMax(num_len_minmax));
                    num_len_minmax += 1;
                    match metric {
                        LengthMetric::ByteLength => has_byte_len_agg = true,
                        LengthMetric::CharLength => has_char_len_agg = true,
                    }
                }
            }
        }
        AggLaneLayout {
            agg_slots,
            num_count,
            num_ext,
            num_len_sum,
            num_len_minmax,
            has_count_same_col,
            has_byte_len_agg,
            has_char_len_agg,
        }
    }

    /// Conservative worst-case heap byte growth when inserting up to
    /// `additional_groups` non-null groups plus one possible `NULL` group with
    /// candidate string key byte lengths `string_lengths`.
    ///
    /// Computes impending metadata capacity growth (`keys`, `hashes`,
    /// `buckets`, dense count/extremum lanes) separately from exact Next-Fit
    /// [`StringArena`] slab growth so existing arena payload bytes are never
    /// double-charged, fragmented mid-sized strings never under-admit, and
    /// multi-slab URL batches avoid `2 * payload` over-reservation.
    #[must_use]
    pub(crate) fn worst_case_growth_bytes_for_lengths(
        &self,
        additional_groups: usize,
        string_lengths: impl IntoIterator<Item = usize>,
    ) -> usize {
        let max_new = additional_groups.saturating_add(1);
        let new_len = self.len().saturating_add(max_new);
        let mut lane_growth = 0_usize;
        for lane in &self.count_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<u64>()),
                );
            }
        }
        for lane in &self.extremum_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<DeferredStringExtremum>()),
                );
            }
        }
        for lane in &self.len_sum_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<LengthSumCount>()),
                );
            }
        }
        for lane in &self.len_minmax_lanes {
            if new_len > lane.capacity() {
                let next_cap = new_len
                    .next_power_of_two()
                    .max(lane.capacity().saturating_mul(2))
                    .max(4);
                lane_growth = lane_growth.saturating_add(
                    next_cap
                        .saturating_sub(lane.capacity())
                        .saturating_mul(size_of::<u64>()),
                );
            }
        }
        let (keys_meta_growth, arena_growth) = if let Some(ref dfp) = self.derived_fp_keys {
            (
                dfp.worst_case_growth_bytes(max_new),
                dfp.estimate_owned_arena_growth(string_lengths),
            )
        } else {
            (
                self.keys.worst_case_meta_growth_bytes(max_new),
                self.keys
                    .arena()
                    .estimate_growth_for_lengths(string_lengths),
            )
        };
        lane_growth
            .saturating_add(keys_meta_growth)
            .saturating_add(arena_growth)
    }

    /// Creates an empty accumulator for `aggs`.
    #[must_use]
    pub(crate) fn new(aggs: &[DictGroupAggKind]) -> Self {
        let layout = Self::build_lane_layout(aggs);
        Self {
            keys: GroupKeyTable::new(),
            count_lanes: (0..layout.num_count).map(|_| Vec::new()).collect(),
            extremum_lanes: (0..layout.num_ext).map(|_| Vec::new()).collect(),
            len_sum_lanes: (0..layout.num_len_sum).map(|_| Vec::new()).collect(),
            len_minmax_lanes: (0..layout.num_len_minmax).map(|_| Vec::new()).collect(),
            agg_slots: layout.agg_slots,
            registry: DictRegistry::default(),
            aggs: aggs.to_vec(),
            has_count_same_col: layout.has_count_same_col,
            has_byte_len_agg: layout.has_byte_len_agg,
            has_char_len_agg: layout.has_char_len_agg,
            owned_extremum_bytes: 0,
            derived_key_cache: None,
            derived_fp_keys: None,
            #[cfg(test)]
            char_len_evals: 0,
            #[cfg(test)]
            derived_key_interns: 0,
            #[cfg(test)]
            native_derived_flushes: 0,
            #[cfg(test)]
            dense_walk_flushes: 0,
            #[cfg(test)]
            sparse_walk_flushes: 0,
        }
    }

    /// Creates an empty accumulator pre-sized for `expected_groups` distinct
    /// groups (test helper).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_capacity(aggs: &[DictGroupAggKind], expected_groups: usize) -> Self {
        Self::with_capacity_and_arena(aggs, expected_groups, expected_groups.saturating_mul(16))
    }

    /// Creates an empty accumulator pre-sized for `expected_groups` distinct
    /// groups and `arena_bytes` of out-of-line string key payload.
    #[must_use]
    pub(crate) fn with_capacity_and_arena(
        aggs: &[DictGroupAggKind],
        expected_groups: usize,
        arena_bytes: usize,
    ) -> Self {
        let layout = Self::build_lane_layout(aggs);
        Self {
            keys: GroupKeyTable::with_capacity_and_arena(expected_groups, arena_bytes),
            count_lanes: (0..layout.num_count)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            extremum_lanes: (0..layout.num_ext)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            len_sum_lanes: (0..layout.num_len_sum)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            len_minmax_lanes: (0..layout.num_len_minmax)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            agg_slots: layout.agg_slots,
            registry: DictRegistry::default(),
            aggs: aggs.to_vec(),
            has_count_same_col: layout.has_count_same_col,
            has_byte_len_agg: layout.has_byte_len_agg,
            has_char_len_agg: layout.has_char_len_agg,
            owned_extremum_bytes: 0,
            derived_key_cache: None,
            derived_fp_keys: None,
            #[cfg(test)]
            char_len_evals: 0,
            #[cfg(test)]
            derived_key_interns: 0,
            #[cfg(test)]
            native_derived_flushes: 0,
            #[cfg(test)]
            dense_walk_flushes: 0,
            #[cfg(test)]
            sparse_walk_flushes: 0,
        }
    }

    /// Clears all accumulated groups and pinned dictionary handles while
    /// retaining bounded table, lane, and first-slab arena capacity for
    /// cache-resident reuse across radix merge partitions.
    pub(crate) fn clear_retain_capacity(&mut self) {
        self.keys.clear_retain_capacity();
        if let Some(ref mut dfp) = self.derived_fp_keys {
            dfp.clear_retain_capacity();
        }
        for lane in &mut self.count_lanes {
            lane.clear();
        }
        for lane in &mut self.extremum_lanes {
            lane.clear();
        }
        for lane in &mut self.len_sum_lanes {
            lane.clear();
        }
        for lane in &mut self.len_minmax_lanes {
            lane.clear();
        }
        self.registry.clear_retain_capacity();
        self.owned_extremum_bytes = 0;
    }

    /// Returns `true` when this accumulator stores derived `Fp128` group keys
    /// instead of standard [`GroupKeyTable`] keys.
    #[inline]
    #[must_use]
    pub(crate) fn is_derived_fp(&self) -> bool {
        self.derived_fp_keys.is_some()
    }

    /// Ensures this currently empty accumulator has enough capacity for
    /// `expected_groups` distinct entries and `arena_bytes` of out-of-line
    /// string payload without mid-merge rehashing, returning `true` when the
    /// underlying table or lanes grew.
    ///
    /// When `is_derived_fp` is `true` (or [`Self::is_derived_fp`] is already
    /// set), skips standard [`GroupKeyTable`] allocation so derived-key merges
    /// do not allocate unused standard key storage.
    pub(crate) fn reserve_for_empty_merge(
        &mut self,
        expected_groups: usize,
        arena_bytes: usize,
        is_derived_fp: bool,
    ) -> bool {
        debug_assert!(self.is_empty());
        let before = self.allocated_bytes();
        if !is_derived_fp && self.derived_fp_keys.is_none() {
            self.keys
                .reserve_for_empty_merge(expected_groups, arena_bytes);
        }
        for lane in &mut self.count_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        for lane in &mut self.extremum_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        for lane in &mut self.len_sum_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        for lane in &mut self.len_minmax_lanes {
            if expected_groups > lane.capacity() {
                lane.reserve_exact(expected_groups);
            }
        }
        self.allocated_bytes() > before
    }

    /// Borrows the pinned [`DictRegistry`].
    #[inline]
    #[must_use]
    pub(crate) fn registry(&self) -> &DictRegistry {
        &self.registry
    }

    /// Estimates worst-case heap byte growth of [`Self::registry`] when
    /// registering up to `additional_dicts` new dictionary slices.
    #[inline]
    #[must_use]
    pub(crate) fn registry_growth_bytes(&self, additional_dicts: usize) -> usize {
        self.registry.worst_case_growth_bytes(additional_dicts)
    }

    /// Attaches a query-scoped [`DerivedDictKeyCache`] shared across workers.
    pub(crate) fn set_derived_key_cache(&mut self, cache: Option<Arc<DerivedDictKeyCache>>) {
        self.derived_key_cache = cache;
    }

    /// Drops any attached [`DerivedDictKeyCache`] reference so cache memory
    /// reservations are released immediately once worker scanning completes.
    pub(crate) fn clear_derived_key_cache(&mut self) {
        self.derived_key_cache = None;
    }

    /// Returns the diagnostic count of hash-table intern calls performed on
    /// derived `key_expr` runs (for testing adjacent-run collapse).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn derived_key_interns(&self) -> usize {
        self.derived_key_interns
    }

    /// Returns the diagnostic count of Pass-2 flushes executed through the
    /// native zero-copy derived-key fast path (for testing Q28 fast-path wiring).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn native_derived_flushes(&self) -> usize {
        self.native_derived_flushes
    }

    /// Returns `(dense_flushes, sparse_flushes)` recorded during Pass-2
    /// `consume_live_codes` (for testing adaptive sparse vs dense walks).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn walk_mode_counts(&self) -> (usize, usize) {
        (self.dense_walk_flushes, self.sparse_walk_flushes)
    }

    /// Returns the out-of-line key payload byte length for group `gid`,
    /// covering both [`Self::derived_fp_keys`] owned fallback representatives
    /// and standard [`GroupKeyTable`] out-of-line string keys.
    #[inline]
    #[must_use]
    pub(crate) fn out_of_line_key_bytes_at(&self, gid: usize) -> usize {
        if let Some(ref dfp) = self.derived_fp_keys {
            match dfp.reps[gid] {
                DerivedFpRep::Owned { len, .. } => len as usize,
                DerivedFpRep::DictCode { .. } | DerivedFpRep::Null => 0,
            }
        } else {
            self.keys.keys()[gid].out_of_line_bytes()
        }
    }

    /// Iterates per-group out-of-line key payload byte lengths across all
    /// groups in this accumulator for merge pre-admission accounting.
    #[inline]
    pub(crate) fn out_of_line_key_lengths(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.len()).map(move |g| self.out_of_line_key_bytes_at(g))
    }

    /// Returns the number of distinct groups currently stored.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.derived_fp_keys
            .as_ref()
            .map_or_else(|| self.keys.len(), DerivedFpGroupKeys::len)
    }

    /// Returns `true` if no groups have been accumulated yet.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Borrows the underlying cross-file [`GroupKeyTable`].
    #[inline]
    #[must_use]
    pub(crate) fn keys(&self) -> &GroupKeyTable {
        &self.keys
    }

    /// Returns the cached 64-bit hash for `group_idx`, sourcing `fp_lo` from
    /// [`Self::derived_fp_keys`] when active or [`GroupKeyTable::hashes`]
    /// otherwise.
    #[inline]
    #[must_use]
    pub(crate) fn group_hash(&self, group_idx: usize) -> u64 {
        if let Some(ref dfp) = self.derived_fp_keys {
            dfp.fps[group_idx][0]
        } else {
            self.keys.hashes()[group_idx]
        }
    }

    /// Returns `true` if any configured aggregate tracks a deferred string
    /// extremum (`MIN` or `MAX`) requiring [`DictRegistry`] pinning.
    #[inline]
    #[must_use]
    pub(crate) fn has_extremum(&self) -> bool {
        !self.extremum_lanes.is_empty()
    }

    /// Returns `true` if any configured aggregate tracks a length-derived
    /// aggregate (`AVG`/`SUM`/`MIN`/`MAX` of `char_length`/`octet_length`).
    #[inline]
    #[must_use]
    pub(crate) const fn has_length_agg(&self) -> bool {
        self.has_byte_len_agg || self.has_char_len_agg
    }

    /// Validates that `spec.count_agg_idx` names a `COUNT(*)` or `COUNT(col)`
    /// aggregate in `self.aggs`.
    #[inline]
    #[must_use]
    pub(crate) fn supports_top_k(&self, spec: DictTopKSpec) -> bool {
        matches!(
            self.agg_slots.get(spec.count_agg_idx),
            Some(AggLaneSlot::Count(_))
        )
    }

    /// Validates that `floor.count_agg_idx` names a `COUNT(*)` or `COUNT(col)`
    /// aggregate in `self.aggs`.
    #[inline]
    #[must_use]
    pub(crate) fn supports_having_count_floor(&self, floor: DictHavingCountFloor) -> bool {
        matches!(
            self.agg_slots.get(floor.count_agg_idx),
            Some(AggLaneSlot::Count(_))
        )
    }

    /// Computes a conservative upper bound on heap bytes required by a
    /// destination [`DictGroupAccumulator`] constructed via
    /// [`Self::with_capacity_and_arena`] and populated via
    /// [`Self::merge_selected_from_cancellable_with_scratch`], returning
    /// `(estimated_total_bytes, exact_payload_bytes)`.
    ///
    /// Polls `cancel` cooperatively every 4,096 selected entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    #[cfg(test)]
    pub(crate) fn estimate_radix_dest_bytes_cancellable(
        sources: &[Self],
        selected: &[(u32, u32)],
        aggs: &[DictGroupAggKind],
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(usize, usize)> {
        let n = selected.len();
        if n == 0 {
            return Ok((0, 0));
        }
        let mut num_count = 0_usize;
        let mut num_ext = 0_usize;
        let mut num_len_sum = 0_usize;
        let mut num_len_minmax = 0_usize;
        for kind in aggs {
            match kind {
                DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol => num_count += 1,
                DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. } => {
                    num_ext += 1;
                }
                DictGroupAggKind::AvgLengthSameCol { .. }
                | DictGroupAggKind::SumLengthSameCol { .. } => num_len_sum += 1,
                DictGroupAggKind::MinLengthSameCol { .. }
                | DictGroupAggKind::MaxLengthSameCol { .. } => num_len_minmax += 1,
            }
        }
        let has_extremum = num_ext > 0;
        let is_derived_fp = sources.iter().any(|s| s.derived_fp_keys.is_some());
        let table_meta = if is_derived_fp {
            DerivedFpGroupKeys::estimate_growth_peak_bytes(n)
        } else {
            GroupKeyTable::estimate_table_bytes(n)
                .saturating_add(n.saturating_mul(size_of::<GroupKey>()))
                .saturating_add(n.saturating_mul(size_of::<u64>()))
        };

        let mut regular_payload_bytes = 0_usize;
        let mut regular_count = 0_usize;
        let mut max_regular_len = 0_usize;
        let mut oversized_bytes = 0_usize;
        let mut oversized_count = 0_usize;
        let mut owned_ext_bytes = 0_usize;
        for (idx, &(src_u32, grp_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let src = &sources[src_u32 as usize];
            let g = grp_u32 as usize;
            let key_bytes = if src.derived_fp_keys.is_some() {
                0
            } else {
                src.keys.keys()[g].out_of_line_bytes()
            };
            if key_bytes > 0 {
                if key_bytes > STRING_ARENA_SLAB_BYTES {
                    oversized_bytes = oversized_bytes.saturating_add(key_bytes);
                    oversized_count = oversized_count.saturating_add(1);
                } else {
                    regular_payload_bytes = regular_payload_bytes.saturating_add(key_bytes);
                    regular_count = regular_count.saturating_add(1);
                    max_regular_len = max_regular_len.max(key_bytes);
                }
            }
            if has_extremum {
                for lane in &src.extremum_lanes {
                    owned_ext_bytes = owned_ext_bytes.saturating_add(lane[g].allocated_bytes());
                }
            }
        }
        let exact_payload_bytes = regular_payload_bytes.saturating_add(oversized_bytes);
        let arena_bytes = StringArena::estimate_fresh_slab_bytes(
            regular_payload_bytes,
            regular_count,
            max_regular_len,
            oversized_bytes,
            oversized_count,
        );
        let lane_bytes = n
            .saturating_mul(num_count)
            .saturating_mul(size_of::<u64>())
            .saturating_add(
                n.saturating_mul(num_ext)
                    .saturating_mul(size_of::<DeferredStringExtremum>()),
            )
            .saturating_add(
                n.saturating_mul(num_len_sum)
                    .saturating_mul(size_of::<LengthSumCount>()),
            )
            .saturating_add(
                n.saturating_mul(num_len_minmax)
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(owned_ext_bytes);
        let total_dicts: usize = sources.iter().map(|s| s.registry.dicts().len()).sum();
        let total_varbinview_bytes: usize =
            sources.iter().map(|s| s.registry.varbinview_bytes()).sum();
        let registry_bytes = if total_dicts > 0 {
            DictRegistry::estimate_bytes(total_dicts)
                .saturating_add(total_varbinview_bytes)
                .saturating_add(total_dicts.saturating_mul(size_of::<Option<u32>>()))
                .saturating_add(
                    sources
                        .len()
                        .saturating_mul(size_of::<Option<Vec<Option<u32>>>>()),
                )
        } else {
            0
        };
        let total = table_meta
            .saturating_add(arena_bytes)
            .saturating_add(lane_bytes)
            .saturating_add(registry_bytes);
        Ok((total, exact_payload_bytes))
    }

    /// Computes an exact component-wise upper bound on total heap bytes
    /// required when reusing this currently empty accumulator for `selected`,
    /// taking `max(retained_component_bytes, needed_component_bytes)` per
    /// component (`table`, `keys`, `hashes`, `count_lanes`, `extremum_lanes`,
    /// `arena`, `registry`) plus the worker's reusable remap scratch.
    ///
    /// Sizes dictionary registry growth from only the participating
    /// `(src_idx, dict_slot)` dictionaries referenced by `selected` rather than
    /// summing all source dictionaries.
    ///
    /// Prevents under-admission when a prior leaf retained large key/lane
    /// capacities and the next leaf requires fresh arena or registry growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    pub(crate) fn estimate_reused_dest_bytes_cancellable(
        &self,
        sources: &[Self],
        selected: &[(u32, u32)],
        remap_scratch: &mut MergeSlotRemapScratch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(usize, usize)> {
        debug_assert!(self.is_empty());
        let n = selected.len();
        if n == 0 {
            return Ok((
                self.allocated_bytes()
                    .saturating_add(remap_scratch.allocated_bytes()),
                0,
            ));
        }

        let has_extremum = !self.extremum_lanes.is_empty();
        let track_dicts = !remap_scratch.is_empty();
        if track_dicts {
            remap_scratch.begin_partition();
        }
        let mut regular_payload_bytes = 0_usize;
        let mut regular_count = 0_usize;
        let mut max_regular_len = 0_usize;
        let mut oversized_bytes = 0_usize;
        let mut oversized_count = 0_usize;
        let mut owned_ext_bytes = 0_usize;
        let mut participating_dicts = 0_usize;
        let mut participating_varbinview_bytes = 0_usize;
        for (idx, &(src_u32, grp_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let src_idx = src_u32 as usize;
            let src = &sources[src_idx];
            let g = grp_u32 as usize;
            let key_bytes = if let Some(ref src_dfp) = src.derived_fp_keys {
                match src_dfp.reps[g] {
                    DerivedFpRep::DictCode {
                        slot: dict_slot, ..
                    } => {
                        if track_dicts && remap_scratch.mark_seen(src_idx, dict_slot) {
                            participating_dicts = participating_dicts.saturating_add(1);
                            participating_varbinview_bytes = participating_varbinview_bytes
                                .saturating_add(src.registry.get(dict_slot).owned_heap_bytes());
                        }
                        0
                    }
                    DerivedFpRep::Owned { len, .. } => len as usize,
                    DerivedFpRep::Null => 0,
                }
            } else {
                let key = src.keys.keys()[g];
                if track_dicts
                    && let GroupKey::DictStr(dict_key) = key
                    && remap_scratch.mark_seen(src_idx, dict_key.dict_slot())
                {
                    participating_dicts = participating_dicts.saturating_add(1);
                    participating_varbinview_bytes = participating_varbinview_bytes
                        .saturating_add(src.registry.get(dict_key.dict_slot()).owned_heap_bytes());
                }
                key.out_of_line_bytes()
            };
            if key_bytes > 0 {
                if key_bytes > STRING_ARENA_SLAB_BYTES {
                    oversized_bytes = oversized_bytes.saturating_add(key_bytes);
                    oversized_count = oversized_count.saturating_add(1);
                } else {
                    regular_payload_bytes = regular_payload_bytes.saturating_add(key_bytes);
                    regular_count = regular_count.saturating_add(1);
                    max_regular_len = max_regular_len.max(key_bytes);
                }
            }
            if has_extremum {
                for lane in &src.extremum_lanes {
                    let ext = &lane[g];
                    owned_ext_bytes = owned_ext_bytes.saturating_add(ext.allocated_bytes());
                    if track_dicts
                        && let DeferredStringExtremum::DictRef { dict_slot, .. } = ext
                        && remap_scratch.mark_seen(src_idx, *dict_slot)
                    {
                        participating_dicts = participating_dicts.saturating_add(1);
                        participating_varbinview_bytes = participating_varbinview_bytes
                            .saturating_add(src.registry.get(*dict_slot).owned_heap_bytes());
                    }
                }
            }
        }

        let exact_payload_bytes = regular_payload_bytes.saturating_add(oversized_bytes);
        let is_derived_fp =
            self.derived_fp_keys.is_some() || sources.iter().any(|s| s.derived_fp_keys.is_some());
        let arena_bytes = if is_derived_fp {
            self.keys
                .arena()
                .chunks_header_bytes()
                .saturating_add(self.keys.arena().slab_bytes())
                .saturating_add(self.derived_fp_keys.as_ref().map_or_else(
                    || {
                        DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(
                            exact_payload_bytes,
                        )
                    },
                    |dfp| dfp.estimate_owned_arena_growth(std::iter::once(exact_payload_bytes)),
                ))
        } else {
            let fresh_arena_bytes = StringArena::estimate_fresh_slab_bytes(
                regular_payload_bytes,
                regular_count,
                max_regular_len,
                oversized_bytes,
                oversized_count,
            );
            self.keys
                .arena()
                .chunks_header_bytes()
                .saturating_add(self.keys.arena().slab_bytes().max(fresh_arena_bytes))
        };
        let (table_bytes, keys_bytes, hashes_bytes) = if is_derived_fp {
            let derived_peak = self.derived_fp_keys.as_ref().map_or_else(
                || DerivedFpGroupKeys::estimate_growth_peak_bytes(n),
                |dfp| {
                    dfp.allocated_bytes()
                        .saturating_add(dfp.worst_case_growth_bytes(n))
                },
            );
            (
                derived_peak.saturating_add(self.keys.table_allocated_bytes()),
                self.keys
                    .keys_capacity()
                    .saturating_mul(size_of::<GroupKey>()),
                self.keys.hashes_capacity().saturating_mul(size_of::<u64>()),
            )
        } else {
            (
                self.keys
                    .table_allocated_bytes()
                    .max(GroupKeyTable::estimate_table_bytes(n)),
                self.keys
                    .keys_capacity()
                    .max(n)
                    .saturating_mul(size_of::<GroupKey>()),
                self.keys
                    .hashes_capacity()
                    .max(n)
                    .saturating_mul(size_of::<u64>()),
            )
        };
        let count_bytes: usize = self
            .count_lanes
            .iter()
            .map(|lane| lane.capacity().max(n).saturating_mul(size_of::<u64>()))
            .sum();
        let ext_bytes: usize = self
            .extremum_lanes
            .iter()
            .map(|lane| {
                lane.capacity()
                    .max(n)
                    .saturating_mul(size_of::<DeferredStringExtremum>())
            })
            .sum::<usize>()
            .saturating_add(owned_ext_bytes);
        let len_sum_bytes: usize = self
            .len_sum_lanes
            .iter()
            .map(|lane| {
                lane.capacity()
                    .max(n)
                    .saturating_mul(size_of::<LengthSumCount>())
            })
            .sum();
        let len_minmax_bytes: usize = self
            .len_minmax_lanes
            .iter()
            .map(|lane| lane.capacity().max(n).saturating_mul(size_of::<u64>()))
            .sum();

        let needed_registry = DictRegistry::estimate_bytes(participating_dicts)
            .saturating_add(participating_varbinview_bytes);
        let registry_bytes = self
            .registry
            .allocated_bytes()
            .max(needed_registry)
            .saturating_add(remap_scratch.allocated_bytes());

        let total = table_bytes
            .saturating_add(keys_bytes)
            .saturating_add(hashes_bytes)
            .saturating_add(count_bytes)
            .saturating_add(ext_bytes)
            .saturating_add(len_sum_bytes)
            .saturating_add(len_minmax_bytes)
            .saturating_add(arena_bytes)
            .saturating_add(registry_bytes);
        Ok((total, exact_payload_bytes))
    }

    /// Appends one zero-initialized group slot across all dense aggregate lanes.
    #[inline]
    fn push_new_group(&mut self) {
        for lane in &mut self.count_lanes {
            lane.push(0);
        }
        for lane in &mut self.extremum_lanes {
            lane.push(DeferredStringExtremum::Empty);
        }
        for lane in &mut self.len_sum_lanes {
            lane.push(LengthSumCount::default());
        }
        for lane in &mut self.len_minmax_lanes {
            lane.push(LEN_MINMAX_EMPTY);
        }
    }

    /// Computes exact worst-case accumulator growth for an Arrow string/binary
    /// (or scalar) column by walking its per-row byte lengths with zero heap
    /// allocations.
    #[must_use]
    pub(crate) fn estimate_arrow_growth(&self, col: &ArrayRef) -> usize {
        fn estimate_accessor<A>(acc: &DictGroupAccumulator, arr: A) -> usize
        where
            A: arrow::array::ArrayAccessor,
            A::Item: AsRef<[u8]>,
        {
            let len = arr.len();
            acc.worst_case_growth_bytes_for_lengths(
                len,
                (0..len).map(|i| {
                    if arr.is_null(i) {
                        0
                    } else {
                        arr.value(i).as_ref().len()
                    }
                }),
            )
        }

        let any = col.as_any();
        if let Some(arr) = any.downcast_ref::<StringArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<StringViewArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<LargeStringArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<BinaryArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<BinaryViewArray>() {
            estimate_accessor(self, arr)
        } else if let Some(arr) = any.downcast_ref::<LargeBinaryArray>() {
            estimate_accessor(self, arr)
        } else {
            self.worst_case_growth_bytes_for_lengths(col.len(), std::iter::empty())
        }
    }

    /// Pass 2 live-code countwalk: walks live codes adaptively in dense
    /// dictionary order (when `counter.is_dense()`) or sparse `touched` order,
    /// collapsing adjacent equal derived-expression keys when `key_expr` is
    /// present and storing zero-copy [`GroupKey::DictStr`] handles via a
    /// 16-ahead software-pipelined prefetch ring when grouping directly on the
    /// dictionary column.
    ///
    /// Any live code pointing to a `NULL` dictionary entry folds into
    /// `null_count` so `NULL` rows follow exact SQL semantics.
    ///
    /// # Errors
    ///
    /// Propagates any expression evaluation error on live codes (preserving
    /// exact DataFusion fallible-expression semantics) or UTF-8/bounds errors.
    #[cfg(test)]
    pub(crate) fn consume_live_codes(
        &mut self,
        dict_slice: DictValuesSlice,
        counter: &SliceCodeCounter,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let ctx = super::DictFlushCtx {
            source_field,
            key_expr,
            work_diag,
            cancel,
        };
        self.consume_live_codes_with_reservation(dict_slice, counter, &ctx, None)
    }

    /// Variant of [`Self::consume_live_codes`] that pre-admits evaluated
    /// derived-expression output string growth (e.g., `concat` producing longer
    /// strings than input dictionary entries) against `pre_admit` BEFORE
    /// interning into [`GroupKeyTable`] / [`StringArena`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// the post-evaluation growth budget, [`DataFusionError::Execution`] on
    /// cancellation, or propagates any expression evaluation / bounds error.
    pub(crate) fn consume_live_codes_with_reservation(
        &mut self,
        dict_slice: DictValuesSlice,
        counter: &SliceCodeCounter,
        ctx: &super::DictFlushCtx<'_>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let source_field = ctx.source_field;
        let key_expr = ctx.key_expr;
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
        let mut total_null_count = counter.null_count();
        let live_count = counter.live_code_count();
        if live_count > 0 {
            let dense = counter.is_dense();
            #[cfg(test)]
            if dense {
                self.dense_walk_flushes = self.dense_walk_flushes.saturating_add(1);
            } else {
                self.sparse_walk_flushes = self.sparse_walk_flushes.saturating_add(1);
            }

            if let Some(expr) = key_expr {
                // Pre-admit `valid_touched` capacity BEFORE allocating, then
                // check dictionary nullability via validity bitmap ONLY
                // (never reading/copying string bytes during filtering).
                if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                    reservation.sync(
                        (*external_bytes)
                            .saturating_add(live_count.saturating_mul(size_of::<u32>()))
                            .saturating_add(self.allocated_bytes()),
                    )?;
                }
                let mut valid_touched: Vec<u32> = Vec::with_capacity(live_count);
                let valid_touched_bytes = valid_touched.capacity().saturating_mul(size_of::<u32>());
                if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                    reservation.sync(
                        (*external_bytes)
                            .saturating_add(valid_touched_bytes)
                            .saturating_add(self.allocated_bytes()),
                    )?;
                }
                if dense {
                    for (idx, &cnt) in counter.counts().iter().enumerate() {
                        if (idx & RADIX_CANCEL_POLL_MASK) == 0
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        if cnt == 0 {
                            continue;
                        }
                        let code = u32::try_from(idx).expect("dictionary code fits in u32");
                        if dict_slice.is_valid(code)? {
                            valid_touched.push(code);
                        } else {
                            total_null_count = total_null_count.saturating_add(u64::from(cnt));
                        }
                    }
                } else {
                    for (idx, &code) in counter.touched().iter().enumerate() {
                        if (idx & RADIX_CANCEL_POLL_MASK) == 0
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        if dict_slice.is_valid(code)? {
                            valid_touched.push(code);
                        } else {
                            total_null_count =
                                total_null_count.saturating_add(counter.count_of(code));
                        }
                    }
                }

                let input_schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
                let detected_kernel = detect_native_kernel(expr, &input_schema);
                // Initialize `derived_fp_keys` BEFORE either the non-null or
                // NULL-only branch so a NULL-first flush interns SQL `NULL`
                // into `derived_fp_keys` and never collides with group index 0
                // on a subsequent non-null flush.
                if let Some(NativeKernel::PrefixDelimExtract(pattern)) = detected_kernel
                    && self.derived_fp_keys.is_none()
                    && self.keys.len() == 0
                {
                    self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
                }

                if !valid_touched.is_empty() {
                    let native_handled = match detected_kernel {
                        Some(NativeKernel::PrefixDelimExtract(pattern)) => {
                            self.consume_live_codes_native_prefix_delim(
                                &dict_slice,
                                counter,
                                &valid_touched,
                                valid_touched_bytes,
                                pattern,
                                ctx,
                                &mut pre_admit,
                            )?;
                            true
                        }
                        Some(
                            kernel @ (NativeKernel::ByteLength
                            | NativeKernel::BitLength
                            | NativeKernel::CharLength
                            | NativeKernel::IsNonEmpty
                            | NativeKernel::IsEmpty),
                        ) => self.try_consume_live_codes_native_scalar(
                            &dict_slice,
                            counter,
                            &valid_touched,
                            valid_touched_bytes,
                            kernel,
                            ctx,
                            &mut pre_admit,
                        )?,
                        _ => false,
                    };

                    if !native_handled {
                        let needs_registry = self.has_extremum();
                        let is_sorted = dict_slice.is_sorted();
                        let mut dict_slot: Option<u32> = None;
                        let mut estimator = DerivedExprChunkEstimator::from_expr(expr.as_ref());
                        let mut offset = 0_usize;

                        while offset < valid_touched.len() {
                            if cancel.is_some_and(CancellationToken::is_cancelled) {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            let sample_row_bytes = dict_slice
                                .get_opt_bytes(valid_touched[offset])?
                                .map_or(0, <[u8]>::len);
                            let mut chunk_len = estimator.suggested_chunk_rows(
                                valid_touched.len() - offset,
                                sample_row_bytes,
                            );

                            // Pre-admit estimated chunk batch + expression output +
                            // accumulator growth BEFORE building or evaluating the
                            // chunk, halving `chunk_len` down to 1 when remaining
                            // pool headroom is tighter than the initial target so
                            // expanding expressions fail pre-admission BEFORE
                            // calling `evaluate` if even 1 row exceeds the pool.
                            let (chunk_codes, chunk_input_bytes) =
                                if let Some((ref mut reservation, external_bytes)) = pre_admit {
                                    let reg_growth = if needs_registry && dict_slot.is_none() {
                                        self.registry_growth_bytes(1)
                                            .saturating_add(dict_slice.owned_heap_bytes())
                                    } else {
                                        0
                                    };
                                    loop {
                                        let codes = &valid_touched[offset..offset + chunk_len];
                                        let mut input_bytes = 0_usize;
                                        for &code in codes {
                                            if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                                                input_bytes =
                                                    input_bytes.saturating_add(bytes.len());
                                            }
                                        }
                                        let compact_est = input_bytes
                                            .saturating_add(chunk_len.saturating_mul(20));
                                        let (eval_est, est_row_bytes) =
                                            estimator.estimate_before_eval(chunk_len, input_bytes);
                                        let acc_growth_est = self
                                            .worst_case_growth_bytes_for_lengths(
                                                chunk_len,
                                                std::iter::repeat_n(est_row_bytes, chunk_len),
                                            );
                                        let pre_target = external_bytes
                                            .saturating_add(valid_touched_bytes)
                                            .saturating_add(self.allocated_bytes())
                                            .saturating_add(compact_est)
                                            .saturating_add(eval_est)
                                            .saturating_add(acc_growth_est)
                                            .saturating_add(reg_growth);
                                        match reservation.sync(pre_target) {
                                            Ok(()) => break (codes, input_bytes),
                                            Err(_) if chunk_len > 1 => {
                                                chunk_len = (chunk_len / 2).max(1);
                                            }
                                            Err(err) => return Err(err),
                                        }
                                    }
                                } else {
                                    let codes = &valid_touched[offset..offset + chunk_len];
                                    let mut input_bytes = 0_usize;
                                    for &code in codes {
                                        if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                                            input_bytes = input_bytes.saturating_add(bytes.len());
                                        }
                                    }
                                    (codes, input_bytes)
                                };

                            let compact_batch =
                                build_live_codes_batch(&dict_slice, chunk_codes, source_field)?;
                            let evaluated = expr.evaluate(&compact_batch)?.into_array(chunk_len)?;
                            let eval_bytes = evaluated.get_array_memory_size();
                            estimator.record_chunk(chunk_len, chunk_input_bytes, eval_bytes);

                            // Reconcile exact post-evaluation output + arena growth
                            // BEFORE interning any keys from this chunk.
                            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                                let compact_bytes = compact_batch.get_array_memory_size();
                                let acc_growth = self.estimate_arrow_growth(&evaluated);
                                let reg_growth = if needs_registry && dict_slot.is_none() {
                                    self.registry_growth_bytes(1)
                                        .saturating_add(dict_slice.owned_heap_bytes())
                                } else {
                                    0
                                };
                                let target = external_bytes
                                    .saturating_add(valid_touched_bytes)
                                    .saturating_add(self.allocated_bytes())
                                    .saturating_add(compact_bytes)
                                    .saturating_add(eval_bytes)
                                    .saturating_add(acc_growth)
                                    .saturating_add(reg_growth);
                                reservation.sync(target)?;
                            }
                            if let Some(diag) = work_diag {
                                diag.deferred_materializations.add(chunk_len);
                            }
                            let active_dict_slot = if needs_registry {
                                Some(*dict_slot.get_or_insert_with(|| {
                                    self.registry.register(dict_slice.clone())
                                }))
                            } else {
                                None
                            };
                            let eval_ref = evaluated.as_ref();

                            let needs_len = self.has_length_agg();
                            // Walk evaluated keys with adjacent equal-derived-key run
                            // collapse so consecutive dictionary codes mapping to the
                            // same derived key perform ONE hash-table intern and ONE
                            // count/length fold.
                            let mut run_start = 0_usize;
                            while run_start < chunk_len {
                                if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                                    && cancel.is_some_and(CancellationToken::is_cancelled)
                                {
                                    return Err(DataFusionError::Execution(
                                        "query cancelled".to_owned(),
                                    ));
                                }
                                let first_code = chunk_codes[run_start];
                                let first_freq = counter.count_of(first_code);
                                let mut run_count = first_freq;
                                let mut run_min_code = first_code;
                                let mut run_max_code = first_code;
                                let mut run_byte_sum = 0_u128;
                                let mut run_byte_min = LEN_MINMAX_EMPTY;
                                let mut run_byte_max = 0_u64;
                                let mut run_char_sum = 0_u128;
                                let mut run_char_min = LEN_MINMAX_EMPTY;
                                let mut run_char_max = 0_u64;
                                if needs_len {
                                    if self.has_byte_len_agg
                                        && let Some(blen) = dict_slice.byte_len(first_code)?
                                    {
                                        run_byte_sum = run_byte_sum.saturating_add(
                                            u128::from(blen) * u128::from(first_freq),
                                        );
                                        run_byte_min = blen;
                                        run_byte_max = blen;
                                    }
                                    if self.has_char_len_agg
                                        && let Some(clen) = dict_slice.char_len(first_code)?
                                    {
                                        run_char_sum = run_char_sum.saturating_add(
                                            u128::from(clen) * u128::from(first_freq),
                                        );
                                        run_char_min = clen;
                                        run_char_max = clen;
                                    }
                                }
                                let mut next_idx = run_start + 1;
                                while next_idx < chunk_len
                                    && arrow_values_equal(eval_ref, run_start, next_idx)
                                {
                                    if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                                        && cancel.is_some_and(CancellationToken::is_cancelled)
                                    {
                                        return Err(DataFusionError::Execution(
                                            "query cancelled".to_owned(),
                                        ));
                                    }
                                    if next_idx + PREFETCH_AHEAD < chunk_len {
                                        prefetch_slice_element(
                                            chunk_codes,
                                            next_idx + PREFETCH_AHEAD,
                                        );
                                    }
                                    let c = chunk_codes[next_idx];
                                    let freq = counter.count_of(c);
                                    run_count = run_count.saturating_add(freq);
                                    if needs_registry && is_sorted {
                                        run_min_code = run_min_code.min(c);
                                        run_max_code = run_max_code.max(c);
                                    }
                                    if needs_len {
                                        if self.has_byte_len_agg
                                            && let Some(blen) = dict_slice.byte_len(c)?
                                        {
                                            run_byte_sum = run_byte_sum.saturating_add(
                                                u128::from(blen) * u128::from(freq),
                                            );
                                            run_byte_min = run_byte_min.min(blen);
                                            run_byte_max = run_byte_max.max(blen);
                                        }
                                        if self.has_char_len_agg
                                            && let Some(clen) = dict_slice.char_len(c)?
                                        {
                                            run_char_sum = run_char_sum.saturating_add(
                                                u128::from(clen) * u128::from(freq),
                                            );
                                            run_char_min = run_char_min.min(clen);
                                            run_char_max = run_char_max.max(clen);
                                        }
                                    }
                                    next_idx += 1;
                                }
                                if run_start + PREFETCH_AHEAD < chunk_len {
                                    prefetch_slice_element(chunk_codes, run_start + PREFETCH_AHEAD);
                                }
                                #[cfg(test)]
                                {
                                    self.derived_key_interns =
                                        self.derived_key_interns.saturating_add(1);
                                }
                                let (group_id, is_new) = self.keys.intern_arrow_value(
                                    eval_ref,
                                    run_start,
                                    &self.registry,
                                )?;
                                if is_new {
                                    self.push_new_group();
                                }
                                for lane in &mut self.count_lanes {
                                    lane[group_id] = lane[group_id].saturating_add(run_count);
                                }
                                if needs_len {
                                    self.fold_length_run(
                                        group_id,
                                        run_count,
                                        (run_byte_sum, run_byte_min, run_byte_max),
                                        (run_char_sum, run_char_min, run_char_max),
                                    );
                                }
                                if needs_registry {
                                    if is_sorted {
                                        self.update_extremums_from_dict_code(
                                            group_id,
                                            active_dict_slot,
                                            run_min_code,
                                        )?;
                                        if run_max_code != run_min_code {
                                            self.update_extremums_from_dict_code(
                                                group_id,
                                                active_dict_slot,
                                                run_max_code,
                                            )?;
                                        }
                                    } else {
                                        for (ext_idx, &c) in
                                            chunk_codes[run_start..next_idx].iter().enumerate()
                                        {
                                            if (ext_idx & RADIX_CANCEL_POLL_MASK) == 0
                                                && cancel
                                                    .is_some_and(CancellationToken::is_cancelled)
                                            {
                                                return Err(DataFusionError::Execution(
                                                    "query cancelled".to_owned(),
                                                ));
                                            }
                                            self.update_extremums_from_dict_code(
                                                group_id,
                                                active_dict_slot,
                                                c,
                                            )?;
                                        }
                                    }
                                }
                                run_start = next_idx;
                            }

                            drop(evaluated);
                            drop(compact_batch);
                            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                                reservation.sync(
                                    external_bytes
                                        .saturating_add(valid_touched_bytes)
                                        .saturating_add(self.allocated_bytes()),
                                )?;
                            }
                            offset += chunk_len;
                        }
                    }
                }
            } else {
                // Direct dictionary grouping (no key_expr): pin the dictionary
                // slice once and store zero-copy `GroupKey::DictStr` handles
                // (zero `StringArena` bytes) using a 16-ahead software-pipelined
                // prefetch ring over `FlatTagTable`.
                let dict_slot = self.registry.register(dict_slice.clone());
                let cached_hashes = dict_slice.entry_hashes();
                let mut ring = [(0_u32, 0_u64, 0_u64); PREFETCH_AHEAD];
                let mut ring_len = 0_usize;
                let mut ring_head = 0_usize;

                if dense {
                    let counts = counter.counts();
                    let active_len = counts.len();
                    for (idx, &cnt) in counts.iter().enumerate() {
                        if (idx & RADIX_CANCEL_POLL_MASK) == 0
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        if idx + PREFETCH_AHEAD < active_len {
                            prefetch_slice_element(counts, idx + PREFETCH_AHEAD);
                            if counts[idx + PREFETCH_AHEAD] > 0 {
                                if let Some(hashes) = cached_hashes
                                    && idx + PREFETCH_AHEAD < hashes.len()
                                {
                                    prefetch_slice_element(hashes, idx + PREFETCH_AHEAD);
                                }
                                dict_slice.prefetch_code(
                                    u32::try_from(idx + PREFETCH_AHEAD)
                                        .expect("dictionary code fits in u32"),
                                );
                            }
                        }
                        if cnt == 0 {
                            continue;
                        }
                        let code = u32::try_from(idx).expect("dictionary code fits in u32");
                        let count = u64::from(cnt);
                        let hash = if let Some(hashes) = cached_hashes {
                            *hashes.get(idx).ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={}",
                                    hashes.len()
                                ))
                            })?
                        } else {
                            let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                                total_null_count = total_null_count.saturating_add(count);
                                continue;
                            };
                            self.keys.hash_bytes(bytes)
                        };
                        self.keys.prefetch(hash);
                        if ring_len == PREFETCH_AHEAD {
                            let (ev_code, ev_count, ev_hash) = ring[ring_head];
                            let ev_bytes = dict_slice.get_opt_bytes(ev_code)?.unwrap_or(&[]);
                            let (group_id, is_new) = self.keys.intern_dict_str_with_hash_lazy(
                                ev_bytes,
                                ev_hash,
                                ev_code,
                                &self.registry,
                                || dict_slot,
                            );
                            self.update_group_from_dict_code(
                                group_id,
                                is_new,
                                ev_count,
                                Some(dict_slot),
                                ev_code,
                            )?;
                            ring[ring_head] = (code, count, hash);
                            ring_head = (ring_head + 1) & (PREFETCH_AHEAD - 1);
                        } else {
                            let tail = (ring_head + ring_len) & (PREFETCH_AHEAD - 1);
                            ring[tail] = (code, count, hash);
                            ring_len += 1;
                        }
                    }
                } else {
                    let touched = counter.touched();
                    let tlen = touched.len();
                    for (i, &code) in touched.iter().enumerate() {
                        if (i & RADIX_CANCEL_POLL_MASK) == 0
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        if i + PREFETCH_AHEAD < tlen {
                            prefetch_slice_element(touched, i + PREFETCH_AHEAD);
                            let next_code = touched[i + PREFETCH_AHEAD];
                            if let Some(hashes) = cached_hashes
                                && (next_code as usize) < hashes.len()
                            {
                                prefetch_slice_element(hashes, next_code as usize);
                            }
                            dict_slice.prefetch_code(next_code);
                        }
                        let count = counter.count_of(code);
                        let hash = if let Some(hashes) = cached_hashes {
                            *hashes.get(code as usize).ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={}",
                                    hashes.len()
                                ))
                            })?
                        } else {
                            let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                                total_null_count = total_null_count.saturating_add(count);
                                continue;
                            };
                            self.keys.hash_bytes(bytes)
                        };
                        self.keys.prefetch(hash);
                        if ring_len == PREFETCH_AHEAD {
                            let (ev_code, ev_count, ev_hash) = ring[ring_head];
                            let ev_bytes = dict_slice.get_opt_bytes(ev_code)?.unwrap_or(&[]);
                            let (group_id, is_new) = self.keys.intern_dict_str_with_hash_lazy(
                                ev_bytes,
                                ev_hash,
                                ev_code,
                                &self.registry,
                                || dict_slot,
                            );
                            self.update_group_from_dict_code(
                                group_id,
                                is_new,
                                ev_count,
                                Some(dict_slot),
                                ev_code,
                            )?;
                            ring[ring_head] = (code, count, hash);
                            ring_head = (ring_head + 1) & (PREFETCH_AHEAD - 1);
                        } else {
                            let tail = (ring_head + ring_len) & (PREFETCH_AHEAD - 1);
                            ring[tail] = (code, count, hash);
                            ring_len += 1;
                        }
                    }
                }

                // Drain remaining pipelined entries in exact order.
                for _ in 0..ring_len {
                    let (ev_code, ev_count, ev_hash) = ring[ring_head];
                    ring_head = (ring_head + 1) & (PREFETCH_AHEAD - 1);
                    let ev_bytes = dict_slice.get_opt_bytes(ev_code)?.unwrap_or(&[]);
                    let (group_id, is_new) = self.keys.intern_dict_str_with_hash_lazy(
                        ev_bytes,
                        ev_hash,
                        ev_code,
                        &self.registry,
                        || dict_slot,
                    );
                    self.update_group_from_dict_code(
                        group_id,
                        is_new,
                        ev_count,
                        Some(dict_slot),
                        ev_code,
                    )?;
                }
            }
        }

        if total_null_count > 0 {
            self.consume_null_rows(total_null_count, source_field, key_expr, pre_admit)?;
        }
        Ok(())
    }

    /// Evaluates the original byte and Unicode character lengths of one
    /// dictionary entry, scanning characters only when a `CharLength`
    /// aggregate is requested.
    fn orig_lens(&mut self, orig: &[u8]) -> (u64, u64) {
        let blen = if self.has_byte_len_agg {
            u64::try_from(orig.len()).unwrap_or(u64::MAX)
        } else {
            0
        };
        let clen = if self.has_char_len_agg {
            #[cfg(test)]
            {
                self.char_len_evals += 1;
            }
            u64::try_from(utf8_char_len(orig)).unwrap_or(u64::MAX)
        } else {
            0
        };
        (blen, clen)
    }

    /// Flushes a stack-buffered batch of coalesced derived-key runs into
    /// `self.keys`, `self.count_lanes`, length accumulators, and extremum
    /// trackers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// dictionary lookup errors from extremum tracking.
    ///
    /// # Panics
    ///
    /// Panics if any run's `run.run_start..run.next_idx` range is out of
    /// bounds for `chunk_codes` when scanning unsorted dictionary extremums.
    fn flush_pending_derived_runs(
        &mut self,
        runs: &[PendingDerivedRun],
        chunk_codes: &[u32],
        active_dict_slot: u32,
        pattern: PrefixDelimPattern,
        is_sorted: bool,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let needs_len = self.has_length_agg();
        let needs_registry = self.has_extremum();
        if self.derived_fp_keys.is_none() {
            self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
        }
        for run in runs {
            debug_assert_eq!(chunk_codes[run.run_start], run.rep_code);
            #[cfg(test)]
            {
                self.derived_key_interns = self.derived_key_interns.saturating_add(1);
            }
            let (group_id, is_new) = self
                .derived_fp_keys
                .as_mut()
                .expect("derived_fp_keys initialized")
                .intern_fp(run.fp, active_dict_slot, run.rep_code);
            if is_new {
                self.push_new_group();
            }
            for lane in &mut self.count_lanes {
                lane[group_id] = lane[group_id].saturating_add(run.run_count);
            }
            if needs_len {
                self.fold_length_run(
                    group_id,
                    run.run_count,
                    (run.byte_sum, run.byte_min, run.byte_max),
                    (run.char_sum, run.char_min, run.char_max),
                );
            }
            if needs_registry {
                if is_sorted {
                    self.update_extremums_from_dict_code(
                        group_id,
                        Some(active_dict_slot),
                        run.min_code,
                    )?;
                    if run.max_code != run.min_code {
                        self.update_extremums_from_dict_code(
                            group_id,
                            Some(active_dict_slot),
                            run.max_code,
                        )?;
                    }
                } else {
                    for (ext_idx, &c) in chunk_codes[run.run_start..run.next_idx].iter().enumerate()
                    {
                        if (ext_idx & RADIX_CANCEL_POLL_MASK) == 0
                            && cancel.is_some_and(CancellationToken::is_cancelled)
                        {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        self.update_extremums_from_dict_code(group_id, Some(active_dict_slot), c)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Zero-copy native Pass-2 live-code countwalk for
    /// [`NativeKernel::PrefixDelimExtract`] (anchored URL host extraction),
    /// bypassing Arrow `StringViewBuilder` payload copying and DataFusion regex
    /// evaluation.
    ///
    /// Reuses [`Self::derived_key_cache`] across workers and flushes so each
    /// shared dictionary's `16 B/code` derived `Fp128` key image is built once
    /// per query in a single sweep with adjacent-value fingerprint reuse,
    /// collapses adjacent runs mapping to the same derived key into a single
    /// hash-table intern and count/length/extremum fold, and pre-admits
    /// accumulator growth against `pre_admit` before interning.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// accumulator growth, [`DataFusionError::Execution`] on cooperative
    /// cancellation, or propagates dictionary lookup errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "forwards pre-admitted flush context"
    )]
    fn consume_live_codes_native_prefix_delim(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        valid_touched: &[u32],
        valid_touched_bytes: usize,
        pattern: PrefixDelimPattern,
        ctx: &super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        self.consume_live_codes_native_prefix_delim_with(
            dict_slice,
            counter,
            valid_touched,
            valid_touched_bytes,
            pattern,
            ctx,
            pre_admit,
        )
    }

    /// Body of [`Self::consume_live_codes_native_prefix_delim`] operating over
    /// one-pass `16 B/code` derived `Fp128` key images without intermediary
    /// canonicalization tables.
    ///
    /// # Errors
    ///
    /// Same as [`Self::consume_live_codes_native_prefix_delim`].
    #[expect(clippy::too_many_arguments, reason = "mirrors the public flush entry")]
    fn consume_live_codes_native_prefix_delim_with(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        valid_touched: &[u32],
        valid_touched_bytes: usize,
        pattern: PrefixDelimPattern,
        ctx: &super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
        #[cfg(test)]
        {
            self.native_derived_flushes = self.native_derived_flushes.saturating_add(1);
        }

        let dict_len = dict_slice.len();
        let cached: Option<Arc<CachedPrefixDelimDict>> =
            if let Some(cache) = self.derived_key_cache.as_ref() {
                if let Some(hit) = cache.get_if_cached(dict_slice.identity_key()) {
                    Some(hit)
                } else if counter.is_dense() || valid_touched.len().saturating_mul(16) >= dict_len {
                    cache.get_or_build_prefix_delim(dict_slice, pattern, cancel)?
                } else {
                    None
                }
            } else {
                None
            };

        // Never scan the full dictionary payload on uncached sparse flushes:
        // check newline semantics only on the live entries actually evaluated.
        let check_tail_newline = true;

        let needs_len = self.has_length_agg();
        let is_sorted = dict_slice.is_sorted();
        let local_bytes = valid_touched_bytes;
        let mut dict_slot: Option<u32> = None;
        let mut offset = 0_usize;

        while offset < valid_touched.len() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let remaining = valid_touched.len() - offset;
            let mut chunk_len = remaining.min(NATIVE_DERIVED_CHUNK_CODES);

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                let reg_growth = if dict_slot.is_none() {
                    self.registry_growth_bytes(1)
                        .saturating_add(dict_slice.owned_heap_bytes())
                } else {
                    0
                };
                loop {
                    let acc_growth_est = self.worst_case_growth_bytes_for_lengths(
                        chunk_len,
                        std::iter::repeat_n(0_usize, chunk_len),
                    );
                    let pre_target = (*external_bytes)
                        .saturating_add(local_bytes)
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(acc_growth_est)
                        .saturating_add(reg_growth);
                    match reservation.sync(pre_target) {
                        Ok(()) => break,
                        Err(_) if chunk_len > 1 => {
                            chunk_len = (chunk_len / 2).max(1);
                        }
                        Err(err) => return Err(err),
                    }
                }
            }

            if let Some(diag) = work_diag {
                diag.deferred_materializations.add(chunk_len);
            }
            let active_dict_slot =
                *dict_slot.get_or_insert_with(|| self.registry.register(dict_slice.clone()));
            let chunk_codes = &valid_touched[offset..offset + chunk_len];

            let mut run_start = 0_usize;
            let mut pending_next: Option<(u32, [u64; 2], u64, u64)> = None;
            let mut run_batch = [PendingDerivedRun::EMPTY; NATIVE_DERIVED_RUN_BATCH];
            let mut batch_len = 0_usize;
            while run_start < chunk_len {
                if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if run_start + PREFETCH_AHEAD < chunk_len {
                    dict_slice.prefetch_code(chunk_codes[run_start + PREFETCH_AHEAD]);
                }
                let first_code = chunk_codes[run_start];
                let first_fp = cached.as_ref().and_then(|cdict| cdict.fp128(first_code));
                let (resolved_fp, first_byte_len, first_char_len): ([u64; 2], u64, u64) =
                    if let Some(fp) = first_fp {
                        let (blen, clen) = if needs_len {
                            if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
                                let Some(lens) = fp_entry
                                    .with_resolved_entry_bytes(first_code, |opt| {
                                        opt.map(|bytes| self.orig_lens(bytes))
                                    })
                                    .map_err(|err| DataFusionError::External(Box::new(err)))?
                                else {
                                    run_start += 1;
                                    continue;
                                };
                                lens
                            } else {
                                let Some(orig) = dict_slice.get_opt_bytes(first_code)? else {
                                    run_start += 1;
                                    continue;
                                };
                                self.orig_lens(orig)
                            }
                        } else {
                            (0, 0)
                        };
                        (fp, blen, clen)
                    } else {
                        if cached.is_some() {
                            // Cached table marked `first_code` invalid (NULL).
                            run_start += 1;
                            continue;
                        }
                        if let Some((p_code, p_fp, p_blen, p_clen)) = pending_next.take()
                            && p_code == first_code
                        {
                            (p_fp, p_blen, p_clen)
                        } else if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice
                        {
                            let Some(resolved) = fp_entry
                                .with_resolved_entry_bytes(first_code, |opt| {
                                    opt.map(|bytes| {
                                        let (out, _) = extract_prefix_delim_bytes(
                                            bytes,
                                            pattern,
                                            check_tail_newline,
                                        );
                                        let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                                        let (blen, clen) = if needs_len {
                                            self.orig_lens(bytes)
                                        } else {
                                            (0, 0)
                                        };
                                        (fp, blen, clen)
                                    })
                                })
                                .map_err(|err| DataFusionError::External(Box::new(err)))?
                            else {
                                run_start += 1;
                                continue;
                            };
                            resolved
                        } else {
                            let Some(orig) = dict_slice.get_opt_bytes(first_code)? else {
                                run_start += 1;
                                continue;
                            };
                            let (out, _) =
                                extract_prefix_delim_bytes(orig, pattern, check_tail_newline);
                            let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                            let (blen, clen) = if needs_len {
                                self.orig_lens(orig)
                            } else {
                                (0, 0)
                            };
                            (fp, blen, clen)
                        }
                    };

                let first_freq = counter.count_of(first_code);
                let mut run_count = first_freq;
                let mut run_min_code = first_code;
                let mut run_max_code = first_code;
                let mut run_byte_sum = 0_u128;
                let mut run_byte_min = LEN_MINMAX_EMPTY;
                let mut run_byte_max = 0_u64;
                let mut run_char_sum = 0_u128;
                let mut run_char_min = LEN_MINMAX_EMPTY;
                let mut run_char_max = 0_u64;
                if needs_len {
                    if self.has_byte_len_agg {
                        run_byte_sum = u128::from(first_byte_len) * u128::from(first_freq);
                        run_byte_min = first_byte_len;
                        run_byte_max = first_byte_len;
                    }
                    if self.has_char_len_agg {
                        run_char_sum = u128::from(first_char_len) * u128::from(first_freq);
                        run_char_min = first_char_len;
                        run_char_max = first_char_len;
                    }
                }

                let mut next_idx = run_start + 1;
                while next_idx < chunk_len {
                    if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if next_idx + PREFETCH_AHEAD < chunk_len {
                        dict_slice.prefetch_code(chunk_codes[next_idx + PREFETCH_AHEAD]);
                    }
                    let c = chunk_codes[next_idx];
                    let matched: Option<(u64, u64)> = if let Some(ref cdict) = cached {
                        if cdict.fp128(c) == Some(resolved_fp) {
                            if needs_len {
                                if let DictValuesSlice::FrontCodedFingerprints(fp_entry) =
                                    dict_slice
                                {
                                    let Some(lens) = fp_entry
                                        .with_resolved_entry_bytes(c, |opt| {
                                            opt.map(|bytes| self.orig_lens(bytes))
                                        })
                                        .map_err(|err| DataFusionError::External(Box::new(err)))?
                                    else {
                                        break;
                                    };
                                    Some(lens)
                                } else {
                                    let Some(orig) = dict_slice.get_opt_bytes(c)? else {
                                        break;
                                    };
                                    Some(self.orig_lens(orig))
                                }
                            } else {
                                Some((0, 0))
                            }
                        } else {
                            None
                        }
                    } else {
                        let (next_fp, next_blen, next_clen) =
                            if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
                                let Some(resolved) = fp_entry
                                    .with_resolved_entry_bytes(c, |opt| {
                                        opt.map(|bytes| {
                                            let (out, _) = extract_prefix_delim_bytes(
                                                bytes,
                                                pattern,
                                                check_tail_newline,
                                            );
                                            let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                                            let (bl, cl) = if needs_len {
                                                self.orig_lens(bytes)
                                            } else {
                                                (0, 0)
                                            };
                                            (fp, bl, cl)
                                        })
                                    })
                                    .map_err(|err| DataFusionError::External(Box::new(err)))?
                                else {
                                    break;
                                };
                                resolved
                            } else {
                                let Some(orig) = dict_slice.get_opt_bytes(c)? else {
                                    break;
                                };
                                let (out, _) =
                                    extract_prefix_delim_bytes(orig, pattern, check_tail_newline);
                                let fp = crate::oracle::vortex_scan::fp128_bytes(out);
                                let (bl, cl) = if needs_len {
                                    self.orig_lens(orig)
                                } else {
                                    (0, 0)
                                };
                                (fp, bl, cl)
                            };
                        if next_fp == resolved_fp {
                            Some((next_blen, next_clen))
                        } else {
                            pending_next = Some((c, next_fp, next_blen, next_clen));
                            None
                        }
                    };
                    let Some((blen, clen)) = matched else {
                        break;
                    };
                    let freq = counter.count_of(c);
                    run_count = run_count.saturating_add(freq);
                    if is_sorted {
                        run_min_code = run_min_code.min(c);
                        run_max_code = run_max_code.max(c);
                    }
                    if needs_len {
                        if self.has_byte_len_agg {
                            run_byte_sum =
                                run_byte_sum.saturating_add(u128::from(blen) * u128::from(freq));
                            run_byte_min = run_byte_min.min(blen);
                            run_byte_max = run_byte_max.max(blen);
                        }
                        if self.has_char_len_agg {
                            run_char_sum =
                                run_char_sum.saturating_add(u128::from(clen) * u128::from(freq));
                            run_char_min = run_char_min.min(clen);
                            run_char_max = run_char_max.max(clen);
                        }
                    }
                    next_idx += 1;
                }

                run_batch[batch_len] = PendingDerivedRun {
                    fp: resolved_fp,
                    rep_code: first_code,
                    run_count,
                    run_start,
                    next_idx,
                    min_code: run_min_code,
                    max_code: run_max_code,
                    byte_sum: run_byte_sum,
                    byte_min: run_byte_min,
                    byte_max: run_byte_max,
                    char_sum: run_char_sum,
                    char_min: run_char_min,
                    char_max: run_char_max,
                };
                batch_len += 1;
                run_start = next_idx;

                if batch_len == NATIVE_DERIVED_RUN_BATCH || run_start >= chunk_len {
                    self.flush_pending_derived_runs(
                        &run_batch[..batch_len],
                        chunk_codes,
                        active_dict_slot,
                        pattern,
                        is_sorted,
                        cancel,
                    )?;
                    batch_len = 0;
                }
            }
            if batch_len > 0 {
                self.flush_pending_derived_runs(
                    &run_batch[..batch_len],
                    chunk_codes,
                    active_dict_slot,
                    pattern,
                    is_sorted,
                    cancel,
                )?;
            }

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                reservation.sync(
                    (*external_bytes)
                        .saturating_add(local_bytes)
                        .saturating_add(self.allocated_bytes()),
                )?;
            }
            offset += chunk_len;
        }
        Ok(())
    }

    /// Attempts zero-copy native Pass-2 live-code countwalk for scalar
    /// [`NativeKernel`]s (`ByteLength`, `BitLength`, `CharLength`,
    /// `IsNonEmpty`, `IsEmpty`), returning `Ok(true)` if handled or `Ok(false)`
    /// to fall back to generic DataFusion expression evaluation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// accumulator growth, [`DataFusionError::Execution`] on cooperative
    /// cancellation, or propagates dictionary lookup errors.
    #[expect(
        clippy::too_many_arguments,
        reason = "forwards pre-admitted flush context"
    )]
    fn try_consume_live_codes_native_scalar(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        valid_touched: &[u32],
        valid_touched_bytes: usize,
        kernel: NativeKernel,
        ctx: &super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<bool> {
        let Some(expr) = ctx.key_expr else {
            return Ok(false);
        };
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
        let input_schema = Schema::new(vec![Arc::clone(ctx.source_field)]);
        let out_dt = expr.data_type(&input_schema)?;
        let is_i64 = match kernel {
            NativeKernel::ByteLength | NativeKernel::BitLength | NativeKernel::CharLength => {
                match out_dt {
                    DataType::Int32 => false,
                    DataType::Int64 => true,
                    _ => return Ok(false),
                }
            }
            NativeKernel::IsNonEmpty | NativeKernel::IsEmpty => {
                if out_dt != DataType::Boolean {
                    return Ok(false);
                }
                false
            }
            _ => return Ok(false),
        };

        // Guard against `Int32` length/bit-length overflow in O(1) before
        // mutating any accumulator state so overflowing dicts fall back cleanly.
        if !is_i64
            && matches!(
                kernel,
                NativeKernel::ByteLength | NativeKernel::BitLength | NativeKernel::CharLength
            )
        {
            let total_data_bytes = match dict_slice {
                DictValuesSlice::Flat(r) => r.flat().bytes.len(),
                DictValuesSlice::VarBinView { values, .. } => values
                    .data_buffers()
                    .iter()
                    .map(vortex::array::buffer::BufferHandle::len)
                    .sum(),
                DictValuesSlice::FrontCodedFingerprints(_) => return Ok(false),
            };
            let max_safe = (i32::MAX as usize) / 8;
            if total_data_bytes > max_safe {
                return Ok(false);
            }
        }

        let eval_code = |code: u32| -> DataFusionResult<Option<GroupKey>> {
            match kernel {
                NativeKernel::ByteLength => {
                    let Some(len) = dict_slice.byte_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    if is_i64 {
                        Ok(i64::try_from(len).ok().map(GroupKey::Int64))
                    } else {
                        Ok(i32::try_from(len).ok().map(GroupKey::Int32))
                    }
                }
                NativeKernel::BitLength => {
                    let Some(len) = dict_slice.byte_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    let Some(bits) = len.checked_mul(8) else {
                        return Ok(None);
                    };
                    if is_i64 {
                        Ok(i64::try_from(bits).ok().map(GroupKey::Int64))
                    } else {
                        Ok(i32::try_from(bits).ok().map(GroupKey::Int32))
                    }
                }
                NativeKernel::CharLength => {
                    let Some(len) = dict_slice.char_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    if is_i64 {
                        Ok(i64::try_from(len).ok().map(GroupKey::Int64))
                    } else {
                        Ok(i32::try_from(len).ok().map(GroupKey::Int32))
                    }
                }
                NativeKernel::IsNonEmpty => {
                    let Some(len) = dict_slice.byte_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    Ok(Some(GroupKey::Bool(len > 0)))
                }
                NativeKernel::IsEmpty => {
                    let Some(len) = dict_slice.byte_len(code)? else {
                        return Ok(Some(GroupKey::Null));
                    };
                    Ok(Some(GroupKey::Bool(len == 0)))
                }
                _ => Ok(None),
            }
        };

        #[cfg(test)]
        {
            self.native_derived_flushes = self.native_derived_flushes.saturating_add(1);
        }

        let needs_registry = self.has_extremum();
        let needs_len = self.has_length_agg();
        let is_sorted = dict_slice.is_sorted();
        let mut dict_slot: Option<u32> = None;
        let mut offset = 0_usize;

        while offset < valid_touched.len() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let remaining = valid_touched.len() - offset;
            let mut chunk_len = remaining.min(NATIVE_DERIVED_CHUNK_CODES);

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                let reg_growth = if needs_registry && dict_slot.is_none() {
                    self.registry_growth_bytes(1)
                        .saturating_add(dict_slice.owned_heap_bytes())
                } else {
                    0
                };
                loop {
                    let acc_growth_est =
                        self.worst_case_growth_bytes_for_lengths(chunk_len, std::iter::empty());
                    let pre_target = (*external_bytes)
                        .saturating_add(valid_touched_bytes)
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(acc_growth_est)
                        .saturating_add(reg_growth);
                    match reservation.sync(pre_target) {
                        Ok(()) => break,
                        Err(_) if chunk_len > 1 => {
                            chunk_len = (chunk_len / 2).max(1);
                        }
                        Err(err) => return Err(err),
                    }
                }
            }

            if let Some(diag) = work_diag {
                diag.deferred_materializations.add(chunk_len);
            }
            let active_dict_slot = if needs_registry {
                Some(*dict_slot.get_or_insert_with(|| self.registry.register(dict_slice.clone())))
            } else {
                None
            };
            let chunk_codes = &valid_touched[offset..offset + chunk_len];

            let mut run_start = 0_usize;
            while run_start < chunk_len {
                if (run_start & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let first_code = chunk_codes[run_start];
                let Some(first_key) = eval_code(first_code)? else {
                    return Ok(false);
                };
                let first_freq = counter.count_of(first_code);
                let mut run_count = first_freq;
                let mut run_min_code = first_code;
                let mut run_max_code = first_code;
                let mut run_byte_sum = 0_u128;
                let mut run_byte_min = LEN_MINMAX_EMPTY;
                let mut run_byte_max = 0_u64;
                let mut run_char_sum = 0_u128;
                let mut run_char_min = LEN_MINMAX_EMPTY;
                let mut run_char_max = 0_u64;
                if needs_len {
                    if self.has_byte_len_agg
                        && let Some(blen) = dict_slice.byte_len(first_code)?
                    {
                        run_byte_sum =
                            run_byte_sum.saturating_add(u128::from(blen) * u128::from(first_freq));
                        run_byte_min = blen;
                        run_byte_max = blen;
                    }
                    if self.has_char_len_agg
                        && let Some(clen) = dict_slice.char_len(first_code)?
                    {
                        run_char_sum =
                            run_char_sum.saturating_add(u128::from(clen) * u128::from(first_freq));
                        run_char_min = clen;
                        run_char_max = clen;
                    }
                }

                let mut next_idx = run_start + 1;
                while next_idx < chunk_len {
                    if (next_idx & RADIX_CANCEL_POLL_MASK) == 0
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let c = chunk_codes[next_idx];
                    let Some(next_key) = eval_code(c)? else {
                        break;
                    };
                    let same =
                        matches!(
                            (first_key, next_key),
                            (GroupKey::Int32(a), GroupKey::Int32(b)) if a == b
                        ) || matches!(
                            (first_key, next_key),
                            (GroupKey::Int64(a), GroupKey::Int64(b)) if a == b
                        ) || matches!(
                            (first_key, next_key),
                            (GroupKey::Bool(a), GroupKey::Bool(b)) if a == b
                        ) || matches!((first_key, next_key), (GroupKey::Null, GroupKey::Null));
                    if !same {
                        break;
                    }
                    let freq = counter.count_of(c);
                    run_count = run_count.saturating_add(freq);
                    if needs_registry && is_sorted {
                        run_min_code = run_min_code.min(c);
                        run_max_code = run_max_code.max(c);
                    }
                    if needs_len {
                        if self.has_byte_len_agg
                            && let Some(blen) = dict_slice.byte_len(c)?
                        {
                            run_byte_sum =
                                run_byte_sum.saturating_add(u128::from(blen) * u128::from(freq));
                            run_byte_min = run_byte_min.min(blen);
                            run_byte_max = run_byte_max.max(blen);
                        }
                        if self.has_char_len_agg
                            && let Some(clen) = dict_slice.char_len(c)?
                        {
                            run_char_sum =
                                run_char_sum.saturating_add(u128::from(clen) * u128::from(freq));
                            run_char_min = run_char_min.min(clen);
                            run_char_max = run_char_max.max(clen);
                        }
                    }
                    next_idx += 1;
                }

                #[cfg(test)]
                {
                    self.derived_key_interns = self.derived_key_interns.saturating_add(1);
                }
                let (group_id, is_new) = self.keys.intern_scalar(first_key, &self.registry);
                if is_new {
                    self.push_new_group();
                }
                for lane in &mut self.count_lanes {
                    lane[group_id] = lane[group_id].saturating_add(run_count);
                }
                if needs_len {
                    self.fold_length_run(
                        group_id,
                        run_count,
                        (run_byte_sum, run_byte_min, run_byte_max),
                        (run_char_sum, run_char_min, run_char_max),
                    );
                }
                if needs_registry {
                    if is_sorted {
                        self.update_extremums_from_dict_code(
                            group_id,
                            active_dict_slot,
                            run_min_code,
                        )?;
                        if run_max_code != run_min_code {
                            self.update_extremums_from_dict_code(
                                group_id,
                                active_dict_slot,
                                run_max_code,
                            )?;
                        }
                    } else {
                        for (ext_idx, &c) in chunk_codes[run_start..next_idx].iter().enumerate() {
                            if (ext_idx & RADIX_CANCEL_POLL_MASK) == 0
                                && cancel.is_some_and(CancellationToken::is_cancelled)
                            {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            self.update_extremums_from_dict_code(group_id, active_dict_slot, c)?;
                        }
                    }
                }
                run_start = next_idx;
            }

            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                reservation.sync(
                    (*external_bytes)
                        .saturating_add(valid_touched_bytes)
                        .saturating_add(self.allocated_bytes()),
                )?;
            }
            offset += chunk_len;
        }
        Ok(true)
    }

    /// Updates deferred `MIN`/`MAX` extremum lanes of `group_id` with
    /// `(dict_slot, code)`.
    fn update_extremums_from_dict_code(
        &mut self,
        group_id: usize,
        dict_slot: Option<u32>,
        code: u32,
    ) -> DataFusionResult<()> {
        if self.extremum_lanes.is_empty() {
            return Ok(());
        }
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            if let AggLaneSlot::Extremum(lane_idx) = self.agg_slots[agg_idx] {
                let is_min = match kind {
                    DictGroupAggKind::MinSameCol { .. } => true,
                    DictGroupAggKind::MaxSameCol { .. } => false,
                    _ => continue,
                };
                let slot = dict_slot.ok_or_else(|| {
                    DataFusionError::Internal("missing dict_slot for deferred extremum".to_owned())
                })?;
                let flat = self.registry.get(slot);
                self.extremum_lanes[lane_idx][group_id].update_dict_code(
                    slot,
                    code,
                    flat,
                    &self.registry,
                    is_min,
                )?;
            }
        }
        Ok(())
    }

    /// Folds pre-aggregated run length statistics `(sum, min, max)` and
    /// `run_count` into all length-derived aggregate lanes of `group_id`.
    #[inline]
    fn fold_length_run(
        &mut self,
        group_id: usize,
        run_count: u64,
        byte_stats: (u128, u64, u64),
        char_stats: (u128, u64, u64),
    ) {
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            match (self.agg_slots[agg_idx], kind) {
                (
                    AggLaneSlot::LenSum(lane_idx),
                    DictGroupAggKind::AvgLengthSameCol { metric }
                    | DictGroupAggKind::SumLengthSameCol { metric, .. },
                ) => {
                    let sum_add = match metric {
                        LengthMetric::ByteLength => byte_stats.0,
                        LengthMetric::CharLength => char_stats.0,
                    };
                    let st = &mut self.len_sum_lanes[lane_idx][group_id];
                    st.sum = st.sum.saturating_add(sum_add);
                    st.count = st.count.saturating_add(run_count);
                }
                (
                    AggLaneSlot::LenMinMax(lane_idx),
                    DictGroupAggKind::MinLengthSameCol { metric, .. },
                ) => {
                    let cand = match metric {
                        LengthMetric::ByteLength => byte_stats.1,
                        LengthMetric::CharLength => char_stats.1,
                    };
                    if cand != LEN_MINMAX_EMPTY {
                        let cur = &mut self.len_minmax_lanes[lane_idx][group_id];
                        if *cur == LEN_MINMAX_EMPTY || cand < *cur {
                            *cur = cand;
                        }
                    }
                }
                (
                    AggLaneSlot::LenMinMax(lane_idx),
                    DictGroupAggKind::MaxLengthSameCol { metric, .. },
                ) => {
                    let (min_check, cand) = match metric {
                        LengthMetric::ByteLength => (byte_stats.1, byte_stats.2),
                        LengthMetric::CharLength => (char_stats.1, char_stats.2),
                    };
                    if min_check != LEN_MINMAX_EMPTY {
                        let cur = &mut self.len_minmax_lanes[lane_idx][group_id];
                        if *cur == LEN_MINMAX_EMPTY || cand > *cur {
                            *cur = cand;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Updates length-derived aggregate lanes of `group_id` with `count`
    /// non-null rows carrying dictionary code `(dict_slot, code)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `dict_slot` is `None` or if
    /// `code` is out of bounds for the registered dictionary slice.
    fn update_lengths_from_dict_code(
        &mut self,
        group_id: usize,
        count: u64,
        dict_slot: Option<u32>,
        code: u32,
    ) -> DataFusionResult<()> {
        if !self.has_length_agg() {
            return Ok(());
        }
        let slot = dict_slot.ok_or_else(|| {
            DataFusionError::Internal("missing dict_slot for length aggregate".to_owned())
        })?;
        let dict = self.registry.get(slot);
        let byte_stats = if self.has_byte_len_agg {
            match dict.byte_len(code)? {
                Some(blen) => (u128::from(blen) * u128::from(count), blen, blen),
                None => (0, LEN_MINMAX_EMPTY, 0),
            }
        } else {
            (0, LEN_MINMAX_EMPTY, 0)
        };
        let char_stats = if self.has_char_len_agg {
            match dict.char_len(code)? {
                Some(clen) => (u128::from(clen) * u128::from(count), clen, clen),
                None => (0, LEN_MINMAX_EMPTY, 0),
            }
        } else {
            (0, LEN_MINMAX_EMPTY, 0)
        };
        self.fold_length_run(group_id, count, byte_stats, char_stats);
        Ok(())
    }

    /// Updates `group_id` with `count` non-null rows carrying dictionary code
    /// `(dict_slot, code)`.
    fn update_group_from_dict_code(
        &mut self,
        group_id: usize,
        is_new: bool,
        count: u64,
        dict_slot: Option<u32>,
        code: u32,
    ) -> DataFusionResult<()> {
        if is_new {
            self.push_new_group();
        }
        for lane in &mut self.count_lanes {
            lane[group_id] = lane[group_id].saturating_add(count);
        }
        self.update_lengths_from_dict_code(group_id, count, dict_slot, code)?;
        self.update_extremums_from_dict_code(group_id, dict_slot, code)
    }

    /// Updates the group mapped from SQL `NULL` (evaluating `key_expr` on a
    /// 1-row `NULL` batch when `key_expr` is present, so `COALESCE(col, ...)`
    /// or `CONCAT(col, <literal>)` maps `NULL` accurately), pre-admitting
    /// estimated expression output and accumulator growth via
    /// [`DerivedExprChunkEstimator`] BEFORE calling `evaluate`.
    fn consume_null_rows(
        &mut self,
        null_count: u64,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        if self.derived_fp_keys.is_none()
            && self.keys.len() == 0
            && let Some(expr) = key_expr
        {
            let input_schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            if let Some(NativeKernel::PrefixDelimExtract(pattern)) =
                detect_native_kernel(expr, &input_schema)
            {
                self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
            }
        }
        let (group_id, is_new) = if self.derived_fp_keys.is_some() {
            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                let acc_growth_est =
                    self.worst_case_growth_bytes_for_lengths(0, std::iter::empty());
                let pre_target = external_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(acc_growth_est);
                reservation.sync(pre_target)?;
            }
            let Some(ref mut dfp) = self.derived_fp_keys else {
                unreachable!("derived_fp_keys verified Some above");
            };
            dfp.intern_null()
        } else if let Some(expr) = key_expr {
            if let Some((ref mut reservation, external_bytes)) = pre_admit {
                let estimator = DerivedExprChunkEstimator::from_expr(expr.as_ref());
                let (eval_est, est_row_bytes) = estimator.estimate_before_eval(1, 0);
                let acc_growth_est = self.worst_case_growth_bytes_for_lengths(1, [est_row_bytes]);
                let pre_target = external_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(eval_est)
                    .saturating_add(acc_growth_est);
                reservation.sync(pre_target)?;
            }
            let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            let null_arr = new_null_array(source_field.data_type(), 1);
            let batch = RecordBatch::try_new(schema, vec![null_arr])?;
            let evaluated = expr.evaluate(&batch)?.into_array(1)?;
            if let Some((reservation, external_bytes)) = pre_admit {
                let target = external_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(evaluated.get_array_memory_size())
                    .saturating_add(self.estimate_arrow_growth(&evaluated));
                reservation.sync(target)?;
            }
            self.keys
                .intern_arrow_value(evaluated.as_ref(), 0, &self.registry)?
        } else {
            self.keys.intern_null(&self.registry)
        };
        if is_new {
            self.push_new_group();
        }
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            if matches!(kind, DictGroupAggKind::CountStar)
                && let AggLaneSlot::Count(lane_idx) = self.agg_slots[agg_idx]
            {
                let c = &mut self.count_lanes[lane_idx][group_id];
                *c = c.saturating_add(null_count);
            }
        }
        Ok(())
    }

    /// Consumes a non-dictionary fallback Arrow string/binary array with
    /// optional `ancestor_mask`, recording `full_string_fallback_rows`.
    ///
    /// Skips reading source bytes on `CountStar`-only plans, and checks only
    /// Arrow null validity when only `CountSameCol` needs nullness.
    ///
    /// # Errors
    ///
    /// Propagates any expression evaluation or type mismatch error.
    #[cfg(test)]
    pub(crate) fn consume_fallback_arrow(
        &mut self,
        source_array: &ArrayRef,
        ancestor_mask: Option<&Mask>,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<()> {
        let ctx = super::DictFlushCtx {
            source_field,
            key_expr,
            work_diag,
            cancel: None,
        };
        self.consume_fallback_arrow_with_reservation(source_array, ancestor_mask, &ctx, None)
    }

    /// Interns all rows of `key_array` alongside their aligned `source_slice`
    /// into [`Self::keys`] and dense aggregate lanes.
    ///
    /// # Errors
    ///
    /// Propagates any Arrow value decoding or type mismatch error.
    /// Interns one fallback Arrow key row into [`Self::derived_fp_keys`] when
    /// derived `Fp128` grouping is active, or into [`Self::keys`] otherwise.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading the Arrow cell fails.
    #[inline]
    fn intern_fallback_key(
        &mut self,
        key_array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<(usize, bool)> {
        if let Some(ref mut dfp) = self.derived_fp_keys {
            return match read_arrow_opt_bytes(key_array, row)? {
                Some(bytes) => {
                    let fp = crate::oracle::vortex_scan::fp128_bytes(bytes);
                    dfp.intern_owned_fp(fp, bytes)
                }
                None => Ok(dfp.intern_null()),
            };
        }
        self.keys.intern_arrow_value(key_array, row, &self.registry)
    }

    /// Interns fallback rows from `key_array` (already evaluated by `key_expr`
    /// if present) and updates aggregate lanes from `source_slice`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on unsupported Arrow key types or
    /// dictionary resolution errors.
    fn intern_fallback_rows(
        &mut self,
        key_array: &dyn Array,
        source_slice: &dyn Array,
    ) -> DataFusionResult<()> {
        let len = key_array.len();
        let needs_src_bytes = self.has_extremum() || self.has_length_agg();
        let needs_src_valid = self.has_count_same_col;

        if !needs_src_bytes && !needs_src_valid {
            // Fast path (`COUNT(*)`-only): avoid unneeded second source read.
            for row in 0..len {
                let (group_id, is_new) = self.intern_fallback_key(key_array, row)?;
                if is_new {
                    self.push_new_group();
                }
                for lane in &mut self.count_lanes {
                    lane[group_id] = lane[group_id].saturating_add(1);
                }
            }
            return Ok(());
        }

        for row in 0..len {
            let (group_id, is_new) = self.intern_fallback_key(key_array, row)?;
            if is_new {
                self.push_new_group();
            }
            if needs_src_bytes {
                let src_bytes = read_arrow_opt_bytes(source_slice, row)?;
                let (opt_blen, opt_clen) = if let Some(b) = src_bytes {
                    let blen = self
                        .has_byte_len_agg
                        .then(|| u64::try_from(b.len()).unwrap_or(u64::MAX));
                    let clen = self.has_char_len_agg.then(|| {
                        let c = crate::oracle::vortex_engine::dict_eval::utf8_char_len(b);
                        u64::try_from(c).unwrap_or(u64::MAX)
                    });
                    (blen, clen)
                } else {
                    (None, None)
                };
                for (agg_idx, kind) in self.aggs.iter().enumerate() {
                    match (self.agg_slots[agg_idx], kind) {
                        (AggLaneSlot::Count(lane_idx), DictGroupAggKind::CountStar) => {
                            let c = &mut self.count_lanes[lane_idx][group_id];
                            *c = c.saturating_add(1);
                        }
                        (AggLaneSlot::Count(lane_idx), DictGroupAggKind::CountSameCol) => {
                            if src_bytes.is_some() {
                                let c = &mut self.count_lanes[lane_idx][group_id];
                                *c = c.saturating_add(1);
                            }
                        }
                        (
                            AggLaneSlot::Extremum(lane_idx),
                            DictGroupAggKind::MinSameCol { .. }
                            | DictGroupAggKind::MaxSameCol { .. },
                        ) => {
                            if let Some(b) = src_bytes {
                                let is_min = matches!(kind, DictGroupAggKind::MinSameCol { .. });
                                let ext = &mut self.extremum_lanes[lane_idx][group_id];
                                let before = ext.allocated_bytes();
                                ext.update_owned_bytes(b, &self.registry, is_min)?;
                                let after = ext.allocated_bytes();
                                self.owned_extremum_bytes = self
                                    .owned_extremum_bytes
                                    .saturating_sub(before)
                                    .saturating_add(after);
                            }
                        }
                        (
                            AggLaneSlot::LenSum(lane_idx),
                            DictGroupAggKind::AvgLengthSameCol { metric }
                            | DictGroupAggKind::SumLengthSameCol { metric, .. },
                        ) => {
                            let opt_len = match metric {
                                LengthMetric::ByteLength => opt_blen,
                                LengthMetric::CharLength => opt_clen,
                            };
                            if let Some(l) = opt_len {
                                let st = &mut self.len_sum_lanes[lane_idx][group_id];
                                st.sum = st.sum.saturating_add(u128::from(l));
                                st.count = st.count.saturating_add(1);
                            }
                        }
                        (
                            AggLaneSlot::LenMinMax(lane_idx),
                            DictGroupAggKind::MinLengthSameCol { metric, .. }
                            | DictGroupAggKind::MaxLengthSameCol { metric, .. },
                        ) => {
                            let opt_len = match metric {
                                LengthMetric::ByteLength => opt_blen,
                                LengthMetric::CharLength => opt_clen,
                            };
                            if let Some(l) = opt_len {
                                let is_min =
                                    matches!(kind, DictGroupAggKind::MinLengthSameCol { .. });
                                let cur = &mut self.len_minmax_lanes[lane_idx][group_id];
                                if *cur == LEN_MINMAX_EMPTY
                                    || (is_min && l < *cur)
                                    || (!is_min && l > *cur)
                                {
                                    *cur = l;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            } else {
                // `CountSameCol` (and optional `CountStar`), no extremums:
                // check validity bitmap only without reading string bytes.
                let is_valid = !source_slice.is_null(row);
                for (agg_idx, kind) in self.aggs.iter().enumerate() {
                    if let AggLaneSlot::Count(lane_idx) = self.agg_slots[agg_idx] {
                        let inc = match kind {
                            DictGroupAggKind::CountStar => 1,
                            DictGroupAggKind::CountSameCol => u64::from(is_valid),
                            _ => 0,
                        };
                        let c = &mut self.count_lanes[lane_idx][group_id];
                        *c = c.saturating_add(inc);
                    }
                }
            }
        }
        Ok(())
    }

    /// Variant of [`Self::consume_fallback_arrow`] that evaluates any derived
    /// `key_expr` in bounded `<= DERIVED_EXPR_CHUNK_ROWS` slices, pre-admitting
    /// estimated chunk output growth BEFORE calling `evaluate` and reconciling
    /// exact evaluated output + arena growth BEFORE interning into
    /// [`GroupKeyTable`] / [`StringArena`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// the pre-evaluation or post-evaluation growth budget,
    /// [`DataFusionError::Execution`] on cancellation, or propagates any
    /// expression evaluation or type mismatch error.
    pub(crate) fn consume_fallback_arrow_with_reservation(
        &mut self,
        source_array: &ArrayRef,
        ancestor_mask: Option<&Mask>,
        ctx: &super::DictFlushCtx<'_>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let source_field = ctx.source_field;
        let key_expr = ctx.key_expr;
        let work_diag = ctx.work_diag;
        let cancel = ctx.cancel;
        let len = source_array.len();
        if len == 0 {
            return Ok(());
        }
        if let Some(diag) = work_diag {
            diag.full_string_fallback_rows.add(len);
        }
        let masked_source = apply_ancestor_mask_if_needed(source_array, ancestor_mask)?;
        if let Some(expr) = key_expr {
            let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            if self.derived_fp_keys.is_none()
                && self.keys.len() == 0
                && let Some(NativeKernel::PrefixDelimExtract(pattern)) =
                    detect_native_kernel(expr, &schema)
            {
                self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
            }
            let masked_bytes = masked_source.get_array_memory_size();
            let has_extremum = self.has_extremum();
            let mut estimator = DerivedExprChunkEstimator::from_expr(expr.as_ref());
            let mut offset = 0_usize;

            while offset < len {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let sample_row_bytes =
                    arrow_slice_payload_bytes(masked_source.slice(offset, 1).as_ref());
                let mut chunk_len = estimator.suggested_chunk_rows(len - offset, sample_row_bytes);

                let (source_slice, slice_input_bytes, ext_scratch) =
                    if let Some((ref mut reservation, external_bytes)) = pre_admit {
                        loop {
                            let slice = masked_source.slice(offset, chunk_len);
                            let input_bytes = arrow_slice_payload_bytes(slice.as_ref());
                            let scratch = if has_extremum { input_bytes } else { 0 };
                            let (eval_est, est_row_bytes) =
                                estimator.estimate_before_eval(chunk_len, input_bytes);
                            let acc_growth_est = self.worst_case_growth_bytes_for_lengths(
                                chunk_len,
                                std::iter::repeat_n(est_row_bytes, chunk_len),
                            );
                            let pre_target = external_bytes
                                .saturating_add(self.allocated_bytes())
                                .saturating_add(masked_bytes)
                                .saturating_add(eval_est)
                                .saturating_add(acc_growth_est)
                                .saturating_add(scratch);
                            match reservation.sync(pre_target) {
                                Ok(()) => break (slice, input_bytes, scratch),
                                Err(_) if chunk_len > 1 => {
                                    chunk_len = (chunk_len / 2).max(1);
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    } else {
                        let slice = masked_source.slice(offset, chunk_len);
                        let input_bytes = arrow_slice_payload_bytes(slice.as_ref());
                        let scratch = if has_extremum { input_bytes } else { 0 };
                        (slice, input_bytes, scratch)
                    };

                let batch =
                    RecordBatch::try_new(Arc::clone(&schema), vec![Arc::clone(&source_slice)])?;
                let evaluated = expr.evaluate(&batch)?.into_array(chunk_len)?;
                let eval_bytes = evaluated.get_array_memory_size();
                estimator.record_chunk(chunk_len, slice_input_bytes, eval_bytes);

                if let Some((ref mut reservation, external_bytes)) = pre_admit {
                    let post_target = external_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(masked_bytes)
                        .saturating_add(eval_bytes)
                        .saturating_add(self.estimate_arrow_growth(&evaluated))
                        .saturating_add(ext_scratch);
                    reservation.sync(post_target)?;
                }

                self.intern_fallback_rows(evaluated.as_ref(), source_slice.as_ref())?;
                drop(evaluated);
                drop(batch);
                if let Some((ref mut reservation, external_bytes)) = pre_admit {
                    reservation.sync(
                        external_bytes
                            .saturating_add(self.allocated_bytes())
                            .saturating_add(masked_bytes),
                    )?;
                }
                offset += chunk_len;
            }
            return Ok(());
        }

        self.intern_fallback_rows(masked_source.as_ref(), masked_source.as_ref())
    }

    /// Merges another file's [`DictGroupAccumulator`] into `self` by cross-file
    /// key identity (`64-bit hash + exact byte equality`), reusing precomputed
    /// 64-bit hashes from [`GroupKeyTable`] without re-hashing strings and
    /// remapping pinned dictionary slots for both zero-copy [`GroupKey::DictStr`]
    /// keys and deferred `MIN`/`MAX` extremums without copying dictionary bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds.
    pub(crate) fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        let needs_extremum = self.has_extremum();
        let mut slot_remap: Vec<Option<u32>> = vec![None; other.registry.dicts().len()];

        if let Some(ref other_dfp) = other.derived_fp_keys {
            if self.derived_fp_keys.is_none() {
                self.derived_fp_keys = Some(DerivedFpGroupKeys::new(other_dfp.pattern));
            }
            for src_gid in 0..other_dfp.len() {
                let (group_id, is_new) = match other_dfp.reps[src_gid] {
                    DerivedFpRep::DictCode {
                        slot: src_slot,
                        code: rep_code,
                    } => {
                        let dst_slot = *slot_remap[src_slot as usize].get_or_insert_with(|| {
                            self.registry.register(other.registry.get(src_slot).clone())
                        });
                        self.derived_fp_keys
                            .as_mut()
                            .expect("derived_fp_keys initialized")
                            .intern_fp(other_dfp.fps[src_gid], dst_slot, rep_code)
                    }
                    DerivedFpRep::Owned { offset, len } => self
                        .derived_fp_keys
                        .as_mut()
                        .expect("derived_fp_keys initialized")
                        .intern_owned_fp(
                            other_dfp.fps[src_gid],
                            other_dfp.owned_slice(offset, len),
                        )?,
                    DerivedFpRep::Null => self
                        .derived_fp_keys
                        .as_mut()
                        .expect("derived_fp_keys initialized")
                        .intern_null(),
                };
                if is_new {
                    self.push_new_group();
                }
                for (dst_lane, src_lane) in
                    self.count_lanes.iter_mut().zip(other.count_lanes.iter())
                {
                    dst_lane[group_id] = dst_lane[group_id].saturating_add(src_lane[src_gid]);
                }
                if self.has_length_agg() {
                    self.merge_group_lengths_from(group_id, &other, src_gid);
                }
                if needs_extremum {
                    self.merge_group_extremums_from(
                        group_id,
                        &other,
                        src_gid,
                        |src_slot, dst_reg| {
                            *slot_remap[src_slot as usize].get_or_insert_with(|| {
                                dst_reg.register(other.registry.get(src_slot).clone())
                            })
                        },
                    )?;
                }
            }
            return Ok(());
        }

        let other_len = other.keys.len();
        for src_gid in 0..other_len {
            let other_key = other.keys.keys()[src_gid];
            let other_hash = other.keys.hashes()[src_gid];
            let (group_id, is_new) = self.keys.intern_from_other(
                other_key,
                other_hash,
                other.keys.arena(),
                &other.registry,
                &mut self.registry,
                |src_slot, dst_reg| {
                    *slot_remap[src_slot as usize].get_or_insert_with(|| {
                        dst_reg.register(other.registry.get(src_slot).clone())
                    })
                },
            );
            if is_new {
                self.push_new_group();
            }
            for (dst_lane, src_lane) in self.count_lanes.iter_mut().zip(other.count_lanes.iter()) {
                dst_lane[group_id] = dst_lane[group_id].saturating_add(src_lane[src_gid]);
            }
            if self.has_length_agg() {
                self.merge_group_lengths_from(group_id, &other, src_gid);
            }
            if needs_extremum {
                self.merge_group_extremums_from(group_id, &other, src_gid, |src_slot, dst_reg| {
                    *slot_remap[src_slot as usize].get_or_insert_with(|| {
                        dst_reg.register(other.registry.get(src_slot).clone())
                    })
                })?;
            }
        }
        Ok(())
    }

    /// Merges a radix-partitioned slice of `(source_idx, group_idx)` entries
    /// from `sources` into `self`, reusing precomputed 64-bit hashes without
    /// re-hashing any string or scalar key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds.
    #[cfg(test)]
    pub(crate) fn merge_selected_from(
        &mut self,
        sources: &[Self],
        selected: &[(u32, u32)],
    ) -> DataFusionResult<()> {
        let mut remap_scratch = MergeSlotRemapScratch::default();
        remap_scratch.prepare(sources);
        self.merge_selected_from_cancellable_with_scratch(
            sources,
            selected,
            &mut remap_scratch,
            None,
        )
    }

    /// Merges a radix-partitioned slice of `(source_idx, group_idx)` entries
    /// from `sources` into `self`, reusing precomputed 64-bit hashes with
    /// 16-ahead software pipelining (`prefetch_slice_element` +
    /// [`GroupKeyTable::prefetch`]), zero-copy dictionary key remapping via
    /// the caller's reusable [`MergeSlotRemapScratch`], and cooperative
    /// cancellation polling every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered, or
    /// [`DataFusionError::Internal`] if a deferred dictionary code is out of
    /// bounds.
    pub(crate) fn merge_selected_from_cancellable_with_scratch(
        &mut self,
        sources: &[Self],
        selected: &[(u32, u32)],
        remap_scratch: &mut MergeSlotRemapScratch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let needs_extremum = self.has_extremum();
        if !remap_scratch.is_empty() {
            remap_scratch.begin_partition();
        }

        if let Some(pattern) = sources
            .iter()
            .find_map(|s| s.derived_fp_keys.as_ref().map(|d| d.pattern))
        {
            if self.derived_fp_keys.is_none() {
                self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
            }
            for (idx, &(src_idx_u32, grp_idx_u32)) in selected.iter().enumerate() {
                if (idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let src_idx = src_idx_u32 as usize;
                let grp_idx = grp_idx_u32 as usize;
                let src = &sources[src_idx];
                let src_dfp = src.derived_fp_keys.as_ref().ok_or_else(|| {
                    DataFusionError::Internal(
                        "mixed derived_fp_keys and generic keys in radix merge".to_owned(),
                    )
                })?;
                let (group_id, is_new) = match src_dfp.reps[grp_idx] {
                    DerivedFpRep::DictCode {
                        slot: src_slot,
                        code: rep_code,
                    } => {
                        let dst_slot = remap_scratch.get_or_insert(src_idx, src_slot, || {
                            self.registry.register(src.registry.get(src_slot).clone())
                        });
                        self.derived_fp_keys
                            .as_mut()
                            .expect("derived_fp_keys initialized")
                            .intern_fp(src_dfp.fps[grp_idx], dst_slot, rep_code)
                    }
                    DerivedFpRep::Owned { offset, len } => self
                        .derived_fp_keys
                        .as_mut()
                        .expect("derived_fp_keys initialized")
                        .intern_owned_fp(src_dfp.fps[grp_idx], src_dfp.owned_slice(offset, len))?,
                    DerivedFpRep::Null => self
                        .derived_fp_keys
                        .as_mut()
                        .expect("derived_fp_keys initialized")
                        .intern_null(),
                };
                if is_new {
                    self.push_new_group();
                }
                for (dst_lane, src_lane) in self.count_lanes.iter_mut().zip(src.count_lanes.iter())
                {
                    dst_lane[group_id] = dst_lane[group_id].saturating_add(src_lane[grp_idx]);
                }
                if self.has_length_agg() {
                    self.merge_group_lengths_from(group_id, src, grp_idx);
                }
                if needs_extremum {
                    self.merge_group_extremums_from(
                        group_id,
                        src,
                        grp_idx,
                        |src_slot, dst_reg| {
                            remap_scratch.get_or_insert(src_idx, src_slot, || {
                                dst_reg.register(src.registry.get(src_slot).clone())
                            })
                        },
                    )?;
                }
            }
            return Ok(());
        }

        let sel_len = selected.len();
        for (idx, &(src_idx_u32, grp_idx_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            // Stage 1 (2 * PREFETCH_AHEAD): prefetch upcoming `(src, grp)` pair
            // and its source key/hash metadata.
            if idx + 2 * PREFETCH_AHEAD < sel_len {
                prefetch_slice_element(selected, idx + 2 * PREFETCH_AHEAD);
                let (pf2_src_u32, pf2_grp_u32) = selected[idx + 2 * PREFETCH_AHEAD];
                let pf2_src = &sources[pf2_src_u32 as usize];
                let pf2_grp = pf2_grp_u32 as usize;
                prefetch_slice_element(pf2_src.keys.hashes(), pf2_grp);
                prefetch_slice_element(pf2_src.keys.keys(), pf2_grp);
            }
            // Stage 2 (PREFETCH_AHEAD): prefetch destination `FlatTagTable`
            // tag group + slot using the now-warm source hash.
            if idx + PREFETCH_AHEAD < sel_len {
                let (pf_src_u32, pf_grp_u32) = selected[idx + PREFETCH_AHEAD];
                let pf_src = &sources[pf_src_u32 as usize];
                let pf_grp = pf_grp_u32 as usize;
                let pf_hash = pf_src.keys.hashes()[pf_grp];
                self.keys.prefetch(pf_hash);
            }

            let src_idx = src_idx_u32 as usize;
            let grp_idx = grp_idx_u32 as usize;
            let src = &sources[src_idx];
            let key = src.keys.keys()[grp_idx];
            let hash = src.keys.hashes()[grp_idx];
            let (group_id, is_new) = self.keys.intern_from_other(
                key,
                hash,
                src.keys.arena(),
                &src.registry,
                &mut self.registry,
                |src_slot, dst_reg| {
                    remap_scratch.get_or_insert(src_idx, src_slot, || {
                        dst_reg.register(src.registry.get(src_slot).clone())
                    })
                },
            );
            if is_new {
                self.push_new_group();
            }
            for (dst_lane, src_lane) in self.count_lanes.iter_mut().zip(src.count_lanes.iter()) {
                dst_lane[group_id] = dst_lane[group_id].saturating_add(src_lane[grp_idx]);
            }
            if self.has_length_agg() {
                self.merge_group_lengths_from(group_id, src, grp_idx);
            }
            if needs_extremum {
                self.merge_group_extremums_from(group_id, src, grp_idx, |src_slot, dst_reg| {
                    remap_scratch.get_or_insert(src_idx, src_slot, || {
                        dst_reg.register(src.registry.get(src_slot).clone())
                    })
                })?;
            }
        }
        Ok(())
    }

    /// Folds length-derived aggregate lanes of `src` at `src_gid` into `self`
    /// at `group_id`.
    #[inline]
    fn merge_group_lengths_from(&mut self, group_id: usize, src: &Self, src_gid: usize) {
        for (dst_lane, src_lane) in self.len_sum_lanes.iter_mut().zip(src.len_sum_lanes.iter()) {
            let dst = &mut dst_lane[group_id];
            let s = src_lane[src_gid];
            dst.sum = dst.sum.saturating_add(s.sum);
            dst.count = dst.count.saturating_add(s.count);
        }
        if !self.len_minmax_lanes.is_empty() {
            for (agg_idx, kind) in self.aggs.iter().enumerate() {
                let AggLaneSlot::LenMinMax(lane_idx) = self.agg_slots[agg_idx] else {
                    continue;
                };
                let src_val = src.len_minmax_lanes[lane_idx][src_gid];
                if src_val == LEN_MINMAX_EMPTY {
                    continue;
                }
                let is_min = matches!(kind, DictGroupAggKind::MinLengthSameCol { .. });
                let dst_val = &mut self.len_minmax_lanes[lane_idx][group_id];
                if *dst_val == LEN_MINMAX_EMPTY
                    || (is_min && src_val < *dst_val)
                    || (!is_min && src_val > *dst_val)
                {
                    *dst_val = src_val;
                }
            }
        }
    }

    /// Folds extremum lanes of `src` at `src_gid` into `self` at `group_id`,
    /// lazily remapping deferred dictionary slots and updating
    /// [`Self::owned_extremum_bytes`] in `O(1)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds during extremum comparison.
    fn merge_group_extremums_from(
        &mut self,
        group_id: usize,
        src: &Self,
        src_gid: usize,
        mut remap_slot: impl FnMut(u32, &mut DictRegistry) -> u32,
    ) -> DataFusionResult<()> {
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            let AggLaneSlot::Extremum(lane_idx) = self.agg_slots[agg_idx] else {
                continue;
            };
            let is_min = match kind {
                DictGroupAggKind::MinSameCol { .. } => true,
                DictGroupAggKind::MaxSameCol { .. } => false,
                _ => continue,
            };
            let remapped = match &src.extremum_lanes[lane_idx][src_gid] {
                DeferredStringExtremum::Empty => continue,
                DeferredStringExtremum::DictRef { dict_slot, code } => {
                    let new_slot = remap_slot(*dict_slot, &mut self.registry);
                    DeferredStringExtremum::DictRef {
                        dict_slot: new_slot,
                        code: *code,
                    }
                }
                DeferredStringExtremum::Owned(bytes) => {
                    DeferredStringExtremum::Owned(bytes.clone())
                }
            };
            let dst = &mut self.extremum_lanes[lane_idx][group_id];
            let before = dst.allocated_bytes();
            dst.merge_from(remapped, &self.registry, is_min)?;
            let after = dst.allocated_bytes();
            self.owned_extremum_bytes = self
                .owned_extremum_bytes
                .saturating_sub(before)
                .saturating_add(after);
        }
        Ok(())
    }

    /// Selects the exact `<= spec.limit` winning groups from `self` and copies
    /// ONLY those winners (and any dictionaries referenced by their deferred
    /// extremums or zero-copy dictionary keys) into a tiny compact
    /// [`DictGroupAccumulator`], admitting and reconciling `compact`'s memory
    /// exclusively on `compact_res` (zero uncharged gap and zero 2x
    /// double-charge against the caller's reservation for `self`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` or
    /// `compact_res` rejects the Top-K selection heap or compact destination
    /// pre-admission, or [`DataFusionError::Internal`] if `spec.count_agg_idx`
    /// is not a `COUNT` aggregate.
    pub(crate) fn compact_to_top_k(
        &self,
        spec: DictTopKSpec,
        having_count_floor: Option<DictHavingCountFloor>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
        compact_res: &mut crate::oracle::fused::memory::FusedReservation,
    ) -> DataFusionResult<Self> {
        if !self.supports_top_k(spec) {
            return Err(DataFusionError::Internal(format!(
                "compact_to_top_k count_agg_idx={} is not a COUNT aggregate",
                spec.count_agg_idx
            )));
        }
        let single = std::slice::from_ref(self);
        let winners = Self::select_top_k_from_partitions(single, spec, having_count_floor, pool)?;
        if winners.is_empty() {
            return Ok(Self::new(&self.aggs));
        }

        // Compute exact upper bound for the compact destination while `self`
        // is still live, and pre-admit on `reservation` BEFORE allocating.
        let w = winners.len();
        let needs_extremum = self.has_extremum();
        let has_dicts = !self.registry.is_empty();
        let mut regular_payload_bytes = 0_usize;
        let mut regular_count = 0_usize;
        let mut max_regular_len = 0_usize;
        let mut oversized_bytes = 0_usize;
        let mut oversized_count = 0_usize;
        let mut owned_ext_bytes = 0_usize;
        let mut owned_derived_bytes = 0_usize;
        for &(_, g) in &winners {
            let key_bytes = self.out_of_line_key_bytes_at(g);
            if self.derived_fp_keys.is_some() {
                owned_derived_bytes = owned_derived_bytes.saturating_add(key_bytes);
            } else if key_bytes > 0 {
                if key_bytes > STRING_ARENA_SLAB_BYTES {
                    oversized_bytes = oversized_bytes.saturating_add(key_bytes);
                    oversized_count = oversized_count.saturating_add(1);
                } else {
                    regular_payload_bytes = regular_payload_bytes.saturating_add(key_bytes);
                    regular_count = regular_count.saturating_add(1);
                    max_regular_len = max_regular_len.max(key_bytes);
                }
            }
            if needs_extremum {
                for lane in &self.extremum_lanes {
                    owned_ext_bytes = owned_ext_bytes.saturating_add(lane[g].allocated_bytes());
                }
            }
        }
        let payload_bytes = regular_payload_bytes.saturating_add(oversized_bytes);
        let table_meta = if self.derived_fp_keys.is_some() {
            DerivedFpGroupKeys::estimate_growth_peak_bytes(w)
        } else {
            GroupKeyTable::estimate_table_bytes(w)
                .saturating_add(w.saturating_mul(size_of::<GroupKey>()))
                .saturating_add(w.saturating_mul(size_of::<u64>()))
        };
        let arena_est = if self.derived_fp_keys.is_some() {
            DerivedFpGroupKeys::estimate_fresh_owned_arena_peak_bytes(owned_derived_bytes)
        } else {
            StringArena::estimate_fresh_slab_bytes(
                regular_payload_bytes,
                regular_count,
                max_regular_len,
                oversized_bytes,
                oversized_count,
            )
        };
        let lane_bytes = w
            .saturating_mul(self.count_lanes.len())
            .saturating_mul(size_of::<u64>())
            .saturating_add(
                w.saturating_mul(self.extremum_lanes.len())
                    .saturating_mul(size_of::<DeferredStringExtremum>()),
            )
            .saturating_add(
                w.saturating_mul(self.len_sum_lanes.len())
                    .saturating_mul(size_of::<LengthSumCount>()),
            )
            .saturating_add(
                w.saturating_mul(self.len_minmax_lanes.len())
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(owned_ext_bytes);
        let registry_bytes = if has_dicts {
            let total_dicts = self.registry.dicts().len();
            let max_referenced = total_dicts.min(w.saturating_mul(1 + self.extremum_lanes.len()));
            DictRegistry::estimate_bytes(max_referenced)
                .saturating_add(self.registry.varbinview_bytes())
                .saturating_add(total_dicts.saturating_mul(size_of::<Option<u32>>()))
        } else {
            0
        };
        let winners_scratch = winners
            .capacity()
            .saturating_mul(size_of::<(usize, usize)>());
        let compact_est = table_meta
            .saturating_add(arena_est)
            .saturating_add(lane_bytes)
            .saturating_add(registry_bytes);
        compact_res.sync_exact(compact_est.saturating_add(winners_scratch))?;

        let mut compact = if let Some(ref src_dfp) = self.derived_fp_keys {
            let mut acc = Self::new(&self.aggs);
            acc.derived_fp_keys = Some(DerivedFpGroupKeys::new(src_dfp.pattern));
            acc
        } else {
            Self::with_capacity_and_arena(&self.aggs, w, payload_bytes)
        };
        let mut lazy_remap: Vec<Option<u32>> = if has_dicts {
            vec![None; self.registry.dicts().len()]
        } else {
            Vec::new()
        };

        for &(_, src_gid) in &winners {
            let (dst_gid, is_new) = if let Some(ref src_dfp) = self.derived_fp_keys {
                match src_dfp.reps[src_gid] {
                    DerivedFpRep::DictCode {
                        slot: src_slot,
                        code: rep_code,
                    } => {
                        let dst_slot = *lazy_remap[src_slot as usize].get_or_insert_with(|| {
                            compact
                                .registry
                                .register(self.registry.get(src_slot).clone())
                        });
                        compact
                            .derived_fp_keys
                            .as_mut()
                            .expect("derived_fp_keys initialized")
                            .intern_fp(src_dfp.fps[src_gid], dst_slot, rep_code)
                    }
                    DerivedFpRep::Owned { offset, len } => compact
                        .derived_fp_keys
                        .as_mut()
                        .expect("derived_fp_keys initialized")
                        .intern_owned_fp(src_dfp.fps[src_gid], src_dfp.owned_slice(offset, len))?,
                    DerivedFpRep::Null => compact
                        .derived_fp_keys
                        .as_mut()
                        .expect("derived_fp_keys initialized")
                        .intern_null(),
                }
            } else {
                let key = self.keys.keys()[src_gid];
                let hash = self.keys.hashes()[src_gid];
                compact.keys.intern_from_other(
                    key,
                    hash,
                    self.keys.arena(),
                    &self.registry,
                    &mut compact.registry,
                    |src_slot, dst_reg| {
                        *lazy_remap[src_slot as usize].get_or_insert_with(|| {
                            dst_reg.register(self.registry.get(src_slot).clone())
                        })
                    },
                )
            };
            if is_new {
                compact.push_new_group();
            }
            for (dst_lane, src_lane) in compact.count_lanes.iter_mut().zip(self.count_lanes.iter())
            {
                dst_lane[dst_gid] = src_lane[src_gid];
            }
            for (dst_lane, src_lane) in compact
                .len_sum_lanes
                .iter_mut()
                .zip(self.len_sum_lanes.iter())
            {
                dst_lane[dst_gid] = src_lane[src_gid];
            }
            for (dst_lane, src_lane) in compact
                .len_minmax_lanes
                .iter_mut()
                .zip(self.len_minmax_lanes.iter())
            {
                dst_lane[dst_gid] = src_lane[src_gid];
            }
            if needs_extremum {
                for (dst_lane, src_lane) in compact
                    .extremum_lanes
                    .iter_mut()
                    .zip(self.extremum_lanes.iter())
                {
                    let copied = match &src_lane[src_gid] {
                        DeferredStringExtremum::Empty => DeferredStringExtremum::Empty,
                        DeferredStringExtremum::DictRef { dict_slot, code } => {
                            let new_slot =
                                *lazy_remap[*dict_slot as usize].get_or_insert_with(|| {
                                    compact
                                        .registry
                                        .register(self.registry.get(*dict_slot).clone())
                                });
                            DeferredStringExtremum::DictRef {
                                dict_slot: new_slot,
                                code: *code,
                            }
                        }
                        DeferredStringExtremum::Owned(bytes) => {
                            let owned = DeferredStringExtremum::Owned(bytes.clone());
                            compact.owned_extremum_bytes = compact
                                .owned_extremum_bytes
                                .saturating_add(owned.allocated_bytes());
                            owned
                        }
                    };
                    dst_lane[dst_gid] = copied;
                }
            }
        }
        drop(winners);
        drop(lazy_remap);
        compact_res.sync_exact(compact.allocated_bytes())?;
        Ok(compact)
    }

    /// Selects up to `spec.limit` winning `(part_idx, group_idx)` pairs across
    /// key-disjoint `parts` ordered by `(count DESC, key_tie_break)` using a
    /// bounded max-heap of size `spec.limit` with an `O(1)` minimum-count
    /// fast-reject threshold so non-winning groups never touch `StringArena`.
    ///
    /// Pre-admits the heap and winner-index buffer against `pool` (when
    /// supplied) and reserves the heap backing fallibly before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` rejects the
    /// heap reservation or fallible allocation fails.
    fn select_top_k_from_partitions(
        parts: &[Self],
        spec: DictTopKSpec,
        having_count_floor: Option<DictHavingCountFloor>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
    ) -> DataFusionResult<Vec<(usize, usize)>> {
        let limit = spec.limit;
        let total_groups: usize = parts.iter().map(Self::len).sum();
        if limit == 0 || total_groups == 0 {
            return Ok(Vec::new());
        }
        let effective_limit = limit.min(total_groups);
        let heap_cap = effective_limit.saturating_add(1);
        let (key_descending, key_nulls_first) = spec.key_tie_break.unwrap_or((false, false));

        let heap_res = if let Some(pool) = pool {
            let mut res = crate::oracle::fused::memory::FusedReservation::new(
                "FusedDictGroupExec::top_k_heap",
                pool,
            );
            let heap_bytes = heap_cap
                .saturating_mul(std::mem::size_of::<TopKHeapEntry<'_>>())
                .saturating_add(
                    effective_limit.saturating_mul(std::mem::size_of::<(usize, usize)>()),
                );
            res.sync_exact(heap_bytes)?;
            Some(res)
        } else {
            None
        };

        let mut heap_buf: Vec<TopKHeapEntry<'_>> = Vec::new();
        heap_buf.try_reserve_exact(heap_cap).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("DictTopK heap allocation failed: {e}"))
        })?;
        let mut heap: Vec<TopKHeapEntry<'_>> = heap_buf;
        let mut threshold_count: u64 = 0;

        for (part_idx, part) in parts.iter().enumerate() {
            let count_lane = match part.agg_slots.get(spec.count_agg_idx) {
                Some(AggLaneSlot::Count(lane_idx)) => &part.count_lanes[*lane_idx],
                _ => continue,
            };
            let floor_check = having_count_floor.and_then(|floor| {
                match part.agg_slots.get(floor.count_agg_idx) {
                    Some(AggLaneSlot::Count(lane_idx)) => {
                        Some((&part.count_lanes[*lane_idx], floor.min_count))
                    }
                    _ => None,
                }
            });
            for (group_idx, &count) in count_lane.iter().enumerate() {
                if let Some((floor_lane, min_count)) = floor_check
                    && floor_lane[group_idx] < min_count
                {
                    continue;
                }
                if heap.len() == limit && count < threshold_count {
                    continue;
                }
                let key_ref = if let Some(ref dfp) = part.derived_fp_keys {
                    TopKKeyRef::DerivedFp {
                        rep: dfp.reps[group_idx],
                        pattern: dfp.pattern,
                        owned_arena: &dfp.owned_arena,
                        registry: &part.registry,
                    }
                } else {
                    TopKKeyRef::Standard {
                        key: part.keys.keys()[group_idx],
                        arena: part.keys.arena(),
                        registry: &part.registry,
                    }
                };
                let cand = TopKHeapEntry {
                    count,
                    part_idx,
                    group_idx,
                    key_ref,
                    key_descending,
                    key_nulls_first,
                };
                if heap.len() < limit {
                    try_top_k_heap_push(&mut heap, cand)?;
                    if heap.len() == limit
                        && let Some(worst) = heap.first()
                    {
                        threshold_count = worst.count;
                    }
                } else if let Some(worst) = heap.first()
                    && cand.try_is_better_than(worst)?
                {
                    try_top_k_heap_replace_root(&mut heap, cand)?;
                    if let Some(new_worst) = heap.first() {
                        threshold_count = new_worst.count;
                    }
                }
            }
        }

        // In-place heapsort over the max-heap (worst at root) yields exact
        // best-first order while propagating any lazy key-decode error.
        for end in (1..heap.len()).rev() {
            heap.swap(0, end);
            try_top_k_heap_sift_down(&mut heap[..end], 0)?;
        }
        let out: Vec<(usize, usize)> = heap
            .into_iter()
            .map(|e| (e.part_idx, e.group_idx))
            .collect();
        drop(heap_res);
        Ok(out)
    }

    /// Computes Arrow heap bytes required to materialize `rows` from `parts`
    /// into one output [`RecordBatch`] so callers can pre-admit output memory
    /// before allocating Arrow builders.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving any surviving derived
    /// dictionary representative fails (e.g. memory-pool refusal or corrupt
    /// front-coded block).
    fn estimate_emit_rows_bytes<I>(
        parts: &[Self],
        rows: I,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
    ) -> DataFusionResult<usize>
    where
        I: ExactSizeIterator<Item = (usize, usize)> + Clone,
    {
        let num_rows = rows.len();
        if num_rows == 0 || parts.is_empty() {
            return Ok(0);
        }
        let is_var_bytes_key = matches!(
            key_output_type,
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
        );
        let key_bytes = if is_var_bytes_key {
            let mut payload = 0_usize;
            for (p_idx, g_idx) in rows.clone() {
                let part = &parts[p_idx];
                let row_len = if let Some(ref dfp) = part.derived_fp_keys {
                    match dfp.reps[g_idx] {
                        DerivedFpRep::Null => 0,
                        DerivedFpRep::Owned { len, .. } => len as usize,
                        DerivedFpRep::DictCode {
                            slot,
                            code: rep_code,
                        } => match part.registry.get(slot) {
                            DictValuesSlice::FrontCodedFingerprints(fp_entry) => fp_entry
                                .with_resolved_entry_bytes(rep_code, |opt| {
                                    opt.map_or(0, |b| {
                                        extract_prefix_delim_bytes(b, dfp.pattern, true).0.len()
                                    })
                                })
                                .map_err(|err| DataFusionError::External(Box::new(err)))?,
                            other => other.get_opt_bytes(rep_code)?.map_or(0, |b| {
                                extract_prefix_delim_bytes(b, dfp.pattern, true).0.len()
                            }),
                        },
                    }
                } else {
                    part.keys.keys()[g_idx].str_bytes_len(&part.registry)
                };
                payload = payload.saturating_add(row_len);
            }
            payload
                .saturating_add(num_rows.saturating_mul(16))
                .saturating_add(num_rows.div_ceil(8))
                .saturating_add(256)
        } else {
            num_rows
                .saturating_mul(8)
                .saturating_add(num_rows.div_ceil(8))
                .saturating_add(128)
        };

        let mut agg_bytes = 0_usize;
        let aggs = &parts[0].aggs;
        for (agg_idx, kind) in aggs.iter().enumerate() {
            match (parts[0].agg_slots[agg_idx], kind) {
                (
                    AggLaneSlot::Count(_),
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol,
                ) => {
                    agg_bytes = agg_bytes
                        .saturating_add(num_rows.saturating_mul(8))
                        .saturating_add(64);
                }
                (
                    AggLaneSlot::Extremum(lane_idx),
                    DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. },
                ) => {
                    let mut payload = 0_usize;
                    for (p_idx, g_idx) in rows.clone() {
                        let part = &parts[p_idx];
                        let len = match &part.extremum_lanes[lane_idx][g_idx] {
                            DeferredStringExtremum::Empty => 0,
                            DeferredStringExtremum::DictRef { dict_slot, code } => {
                                part.registry.bytes_of(*dict_slot, *code).len()
                            }
                            DeferredStringExtremum::Owned(v) => v.len(),
                        };
                        payload = payload.saturating_add(len);
                    }
                    agg_bytes = agg_bytes
                        .saturating_add(payload)
                        .saturating_add(num_rows.saturating_mul(16))
                        .saturating_add(num_rows.div_ceil(8))
                        .saturating_add(256);
                }
                (AggLaneSlot::LenSum(_), DictGroupAggKind::AvgLengthSameCol { .. }) => {
                    let cols = if output_mode.is_partial() { 2 } else { 1 };
                    let per_col = num_rows
                        .saturating_mul(8)
                        .saturating_add(num_rows.div_ceil(8))
                        .saturating_add(64);
                    agg_bytes = agg_bytes.saturating_add(per_col.saturating_mul(cols));
                }
                (AggLaneSlot::LenSum(_), DictGroupAggKind::SumLengthSameCol { .. })
                | (
                    AggLaneSlot::LenMinMax(_),
                    DictGroupAggKind::MinLengthSameCol { .. }
                    | DictGroupAggKind::MaxLengthSameCol { .. },
                ) => {
                    agg_bytes = agg_bytes
                        .saturating_add(num_rows.saturating_mul(8))
                        .saturating_add(num_rows.div_ceil(8))
                        .saturating_add(64);
                }
                _ => {}
            }
        }
        Ok(key_bytes.saturating_add(agg_bytes))
    }

    /// Emits `rows` (an ordered sequence of `(part_idx, group_idx)` pairs into
    /// `parts`) as one Arrow [`RecordBatch`] matching `output_schema`,
    /// materializing deferred `MIN`/`MAX` dictionary locators once per emitted
    /// group.
    ///
    /// When `output_res` is `Some((res, base_bytes))`, pre-admits the estimated
    /// batch size BEFORE allocating Arrow columns and reconciles `res` to
    /// `base_bytes + batch.get_array_memory_size()` afterward.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory pre-admission fails, UTF-8
    /// validation fails, state types mismatch, or `RecordBatch::try_new` fails.
    fn emit_rows_from_partitions<I>(
        parts: &[Self],
        rows: I,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
        work_diag: Option<&DictWorkDiagnosticCounts>,
        output_res: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<RecordBatch>
    where
        I: ExactSizeIterator<Item = (usize, usize)> + Clone,
    {
        let num_rows = rows.len();
        if num_rows == 0 {
            return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
        }
        let mut output_res = output_res;
        if let Some((ref mut res, base_bytes)) = output_res {
            let est_bytes =
                Self::estimate_emit_rows_bytes(parts, rows.clone(), key_output_type, output_mode)?;
            res.sync_exact(base_bytes.saturating_add(est_bytes))?;
        }
        let aggs = &parts[0].aggs;
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(output_schema.fields().len());
        if parts.iter().any(|p| p.derived_fp_keys.is_some()) {
            columns.push(Self::emit_derived_fp_key_column(
                parts,
                rows.clone(),
                key_output_type,
            )?);
        } else {
            columns.push(GroupKeyTable::emit_arrow_column_from_pairs(
                key_output_type,
                rows.clone().map(|(p_idx, g_idx)| {
                    let part = &parts[p_idx];
                    (&part.keys.keys()[g_idx], part.keys.arena(), &part.registry)
                }),
            )?);
        }

        let mut deferred_mat_count = 0_usize;
        for (agg_idx, kind) in aggs.iter().enumerate() {
            match (parts[0].agg_slots[agg_idx], kind) {
                (
                    AggLaneSlot::Count(lane_idx),
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol,
                ) => {
                    let mut builder = Int64Builder::with_capacity(num_rows);
                    for (p_idx, g_idx) in rows.clone() {
                        let c = parts[p_idx].count_lanes[lane_idx][g_idx];
                        builder.append_value(i64::try_from(c).unwrap_or(i64::MAX));
                    }
                    columns.push(Arc::new(builder.finish()));
                }
                (
                    AggLaneSlot::Extremum(lane_idx),
                    DictGroupAggKind::MinSameCol { data_type }
                    | DictGroupAggKind::MaxSameCol { data_type },
                ) => {
                    let (col, mat_count) = emit_extremum_column_from_refs(
                        rows.clone().map(|(p_idx, g_idx)| {
                            let part = &parts[p_idx];
                            (&part.extremum_lanes[lane_idx][g_idx], &part.registry)
                        }),
                        data_type,
                    )?;
                    deferred_mat_count = deferred_mat_count.saturating_add(mat_count);
                    columns.push(col);
                }
                (AggLaneSlot::LenSum(lane_idx), DictGroupAggKind::AvgLengthSameCol { .. }) => {
                    if output_mode.is_partial() {
                        let mut count_builder = UInt64Builder::with_capacity(num_rows);
                        let mut sum_builder = Float64Builder::with_capacity(num_rows);
                        for (p_idx, g_idx) in rows.clone() {
                            let st = parts[p_idx].len_sum_lanes[lane_idx][g_idx];
                            if st.count == 0 {
                                count_builder.append_null();
                                sum_builder.append_null();
                            } else {
                                count_builder.append_value(st.count);
                                sum_builder.append_option(st.sum.to_f64());
                            }
                        }
                        columns.push(Arc::new(count_builder.finish()));
                        columns.push(Arc::new(sum_builder.finish()));
                    } else {
                        let mut avg_builder = Float64Builder::with_capacity(num_rows);
                        for (p_idx, g_idx) in rows.clone() {
                            let st = parts[p_idx].len_sum_lanes[lane_idx][g_idx];
                            let val = (st.count > 0)
                                .then(|| {
                                    let s = st.sum.to_f64()?;
                                    let c = st.count.to_f64()?;
                                    Some(s / c)
                                })
                                .flatten();
                            avg_builder.append_option(val);
                        }
                        columns.push(Arc::new(avg_builder.finish()));
                    }
                }
                (
                    AggLaneSlot::LenSum(lane_idx),
                    DictGroupAggKind::SumLengthSameCol { output_type, .. },
                ) => {
                    columns.push(emit_sum_length_column(
                        rows.clone()
                            .map(|(p_idx, g_idx)| parts[p_idx].len_sum_lanes[lane_idx][g_idx]),
                        output_type,
                    )?);
                }
                (
                    AggLaneSlot::LenMinMax(lane_idx),
                    DictGroupAggKind::MinLengthSameCol { output_type, .. }
                    | DictGroupAggKind::MaxLengthSameCol { output_type, .. },
                ) => {
                    columns.push(emit_minmax_length_column(
                        rows.clone()
                            .map(|(p_idx, g_idx)| parts[p_idx].len_minmax_lanes[lane_idx][g_idx]),
                        output_type,
                    )?);
                }
                _ => {
                    return Err(DataFusionError::Internal(
                        "aggregate lane layout mismatch during emission".to_owned(),
                    ));
                }
            }
        }

        if let Some(diag) = work_diag
            && deferred_mat_count > 0
        {
            diag.deferred_materializations.add(deferred_mat_count);
        }

        let batch = RecordBatch::try_new(Arc::clone(output_schema), columns)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        if let Some((ref mut res, base_bytes)) = output_res {
            res.sync_exact(base_bytes.saturating_add(batch.get_array_memory_size()))?;
        }
        Ok(batch)
    }

    /// Emits accumulated groups as one Arrow [`RecordBatch`] matching
    /// `output_schema`. When `output_mode != Partial` and `top_k` is `Some`,
    /// selects the winning `<= top_k.limit` groups in exact
    /// `(count DESC, key_tie_break)` order BEFORE materializing output Arrow
    /// strings.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if UTF-8 validation or `RecordBatch::try_new`
    /// fails.
    #[cfg(test)]
    pub(crate) fn emit_batch(
        &self,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
        top_k: Option<DictTopKSpec>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<RecordBatch> {
        self.emit_batch_with_reservation(
            &EmitBatchOpts {
                output_schema,
                key_output_type,
                output_mode,
                top_k,
                having_count_floor: None,
                work_diag,
            },
            None,
            None,
        )
    }

    /// Variant of [`Self::emit_batch`] that pre-admits any Top-K selection
    /// heap or `HAVING` survivor index buffer against `pool` and pre-admits /
    /// retains the emitted [`RecordBatch`] bytes on `output_res`.
    ///
    /// When `opts.output_mode != AggregateOutputMode::Partial`, applies
    /// `opts.having_count_floor` (and `opts.top_k`, when present) BEFORE
    /// materializing output key strings and deferred `MIN`/`MAX` dictionary
    /// locators so pruned groups pay zero UTF-8 validation or Arrow builder
    /// overhead.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on memory exhaustion, UTF-8 validation
    /// failure, or `RecordBatch::try_new` failure.
    pub(crate) fn emit_batch_with_reservation(
        &self,
        opts: &EmitBatchOpts<'_>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
        output_res: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<RecordBatch> {
        let num_groups = self.len();
        if num_groups == 0 {
            return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
        }

        let single = std::slice::from_ref(self);
        let active_floor = if opts.output_mode == AggregateOutputMode::Partial {
            None
        } else {
            opts.having_count_floor
                .filter(|&floor| self.supports_having_count_floor(floor))
        };

        if opts.output_mode != AggregateOutputMode::Partial
            && let Some(spec) = opts.top_k
            && self.supports_top_k(spec)
        {
            if spec.limit == 0 {
                return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
            }
            if num_groups > spec.limit || active_floor.is_some() {
                let winners = Self::select_top_k_from_partitions(single, spec, active_floor, pool)?;
                return Self::emit_rows_from_partitions(
                    single,
                    winners.iter().copied(),
                    opts.output_schema,
                    opts.key_output_type,
                    opts.output_mode,
                    opts.work_diag,
                    output_res,
                );
            }
        }

        if let Some(floor) = active_floor
            && let Some(AggLaneSlot::Count(lane_idx)) = self.agg_slots.get(floor.count_agg_idx)
        {
            let count_lane = &self.count_lanes[*lane_idx];
            let surviving = count_lane.iter().filter(|&&c| c >= floor.min_count).count();
            if surviving == 0 {
                return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
            }
            if surviving < num_groups {
                let mut survivors_res = pool.map(|p| {
                    crate::oracle::fused::memory::FusedReservation::new(
                        "FusedDictGroupExec::having_survivors",
                        p,
                    )
                });
                if let Some(ref mut res) = survivors_res {
                    res.sync_exact(surviving.saturating_mul(size_of::<(usize, usize)>()))?;
                }
                let mut survivors: Vec<(usize, usize)> = Vec::new();
                survivors.try_reserve_exact(surviving).map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "HAVING survivor index allocation failed: {e}"
                    ))
                })?;
                for (group_idx, &count) in count_lane.iter().enumerate() {
                    if count >= floor.min_count {
                        survivors.push((0, group_idx));
                    }
                }
                let batch = Self::emit_rows_from_partitions(
                    single,
                    survivors.iter().copied(),
                    opts.output_schema,
                    opts.key_output_type,
                    opts.output_mode,
                    opts.work_diag,
                    output_res,
                )?;
                drop(survivors);
                drop(survivors_res);
                return Ok(batch);
            }
        }

        Self::emit_rows_from_partitions(
            single,
            (0..num_groups).map(|g| (0, g)),
            opts.output_schema,
            opts.key_output_type,
            opts.output_mode,
            opts.work_diag,
            output_res,
        )
    }

    /// Selects the global Top-`opts.top_k.limit` groups across key-disjoint
    /// radix-merged `parts` in exact `(count DESC, key_tie_break)` order
    /// (filtering out groups below `opts.having_count_floor` when supplied) and
    /// materializes ONLY the winning `<= spec.limit` output strings into one
    /// [`RecordBatch`], pre-admitting and retaining the emitted batch bytes on
    /// `output_res` when provided.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `opts.top_k` is `None`,
    /// `spec.count_agg_idx` does not reference a `COUNT` aggregate, memory
    /// pre-admission fails, or UTF-8 validation / `RecordBatch::try_new` fails.
    pub(crate) fn emit_top_k_from_partitions(
        parts: &[Self],
        opts: &EmitBatchOpts<'_>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
        output_res: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<RecordBatch> {
        let Some(spec) = opts.top_k else {
            return Err(DataFusionError::Internal(
                "emit_top_k_from_partitions requires opts.top_k".to_owned(),
            ));
        };
        if spec.limit == 0 || parts.is_empty() {
            return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
        }
        let Some(first_non_empty) = parts.iter().find(|p| !p.is_empty()) else {
            return Ok(RecordBatch::new_empty(Arc::clone(opts.output_schema)));
        };
        if !first_non_empty.supports_top_k(spec) {
            return Err(DataFusionError::Internal(format!(
                "emit_top_k_from_partitions count_agg_idx={} is not a COUNT aggregate",
                spec.count_agg_idx
            )));
        }
        let winners =
            Self::select_top_k_from_partitions(parts, spec, opts.having_count_floor, pool)?;
        Self::emit_rows_from_partitions(
            parts,
            winners.iter().copied(),
            opts.output_schema,
            opts.key_output_type,
            AggregateOutputMode::Final,
            opts.work_diag,
            output_res,
        )
    }

    /// Estimates heap bytes currently allocated by this accumulator in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let count_bytes: usize = self
            .count_lanes
            .iter()
            .map(|lane| lane.capacity().saturating_mul(size_of::<u64>()))
            .sum();
        let ext_bytes: usize = self
            .extremum_lanes
            .iter()
            .map(|lane| {
                lane.capacity()
                    .saturating_mul(size_of::<DeferredStringExtremum>())
            })
            .sum();
        let len_sum_bytes: usize = self
            .len_sum_lanes
            .iter()
            .map(|lane| lane.capacity().saturating_mul(size_of::<LengthSumCount>()))
            .sum();
        let len_minmax_bytes: usize = self
            .len_minmax_lanes
            .iter()
            .map(|lane| lane.capacity().saturating_mul(size_of::<u64>()))
            .sum();
        self.keys
            .allocated_bytes()
            .saturating_add(count_bytes)
            .saturating_add(ext_bytes)
            .saturating_add(len_sum_bytes)
            .saturating_add(len_minmax_bytes)
            .saturating_add(self.owned_extremum_bytes)
            .saturating_add(self.registry.allocated_bytes())
            .saturating_add(
                self.derived_fp_keys
                    .as_ref()
                    .map_or(0, DerivedFpGroupKeys::allocated_bytes),
            )
    }

    /// Lazily renders derived group keys for surviving `(part_idx, group_idx)`
    /// rows from each group's `(dict_slot, rep_code)` provenance without having
    /// copied derived keys into a string arena during interning.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if representative resolution or UTF-8
    /// validation fails.
    fn emit_derived_fp_key_column<I>(
        parts: &[Self],
        rows: I,
        key_output_type: &DataType,
    ) -> DataFusionResult<ArrayRef>
    where
        I: ExactSizeIterator<Item = (usize, usize)>,
    {
        use arrow::array::{
            BinaryBuilder, BinaryViewBuilder, LargeBinaryBuilder, LargeStringBuilder,
            StringBuilder, StringViewBuilder,
        };

        let num_rows = rows.len();
        let resolve_derived = |p_idx: usize, g_idx: usize| -> DataFusionResult<Option<Vec<u8>>> {
            let part = &parts[p_idx];
            let Some(ref dfp) = part.derived_fp_keys else {
                return Err(DataFusionError::Internal(
                    "mixed derived_fp_keys and generic keys in emit_derived_fp_key_column"
                        .to_owned(),
                ));
            };
            let (dict_slot, rep_code) = match dfp.reps[g_idx] {
                DerivedFpRep::Null => return Ok(None),
                DerivedFpRep::Owned { offset, len } => {
                    return Ok(Some(dfp.owned_slice(offset, len).to_vec()));
                }
                DerivedFpRep::DictCode { slot, code } => (slot, code),
            };
            let slice = part.registry.get(dict_slot);
            if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = slice {
                fp_entry
                    .with_resolved_entry_bytes(rep_code, |opt| {
                        opt.map(|bytes| {
                            let (derived, _) = extract_prefix_delim_bytes(bytes, dfp.pattern, true);
                            derived.to_vec()
                        })
                    })
                    .map_err(|err| {
                        let msg = err.to_string();
                        if msg.contains("ResourcesExhausted")
                            || msg.contains("memory pool exhausted")
                            || msg.contains("Failed to allocate additional")
                        {
                            DataFusionError::ResourcesExhausted(msg)
                        } else {
                            DataFusionError::External(Box::new(err))
                        }
                    })
            } else {
                let Some(orig) = slice.get_opt_bytes(rep_code)? else {
                    return Ok(None);
                };
                let (derived, _) = extract_prefix_delim_bytes(orig, dfp.pattern, true);
                Ok(Some(derived.to_vec()))
            }
        };

        match key_output_type {
            DataType::Utf8 => {
                let mut b = StringBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                for (p_idx, g_idx) in rows {
                    match resolve_derived(p_idx, g_idx)? {
                        Some(bytes) => {
                            let s = std::str::from_utf8(&bytes).map_err(|e| {
                                DataFusionError::Execution(format!(
                                    "invalid UTF-8 derived key: {e}"
                                ))
                            })?;
                            b.append_value(s);
                        }
                        None => b.append_null(),
                    }
                }
                Ok(Arc::new(b.finish()))
            }
            DataType::LargeUtf8 => {
                let mut b =
                    LargeStringBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                for (p_idx, g_idx) in rows {
                    match resolve_derived(p_idx, g_idx)? {
                        Some(bytes) => {
                            let s = std::str::from_utf8(&bytes).map_err(|e| {
                                DataFusionError::Execution(format!(
                                    "invalid UTF-8 derived key: {e}"
                                ))
                            })?;
                            b.append_value(s);
                        }
                        None => b.append_null(),
                    }
                }
                Ok(Arc::new(b.finish()))
            }
            DataType::Utf8View => {
                let mut b = StringViewBuilder::with_capacity(num_rows);
                for (p_idx, g_idx) in rows {
                    match resolve_derived(p_idx, g_idx)? {
                        Some(bytes) => {
                            let s = std::str::from_utf8(&bytes).map_err(|e| {
                                DataFusionError::Execution(format!(
                                    "invalid UTF-8 derived key: {e}"
                                ))
                            })?;
                            b.append_value(s);
                        }
                        None => b.append_null(),
                    }
                }
                Ok(Arc::new(b.finish()))
            }
            DataType::Binary => {
                let mut b = BinaryBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                for (p_idx, g_idx) in rows {
                    match resolve_derived(p_idx, g_idx)? {
                        Some(bytes) => b.append_value(&bytes),
                        None => b.append_null(),
                    }
                }
                Ok(Arc::new(b.finish()))
            }
            DataType::LargeBinary => {
                let mut b =
                    LargeBinaryBuilder::with_capacity(num_rows, num_rows.saturating_mul(16));
                for (p_idx, g_idx) in rows {
                    match resolve_derived(p_idx, g_idx)? {
                        Some(bytes) => b.append_value(&bytes),
                        None => b.append_null(),
                    }
                }
                Ok(Arc::new(b.finish()))
            }
            DataType::BinaryView => {
                let mut b = BinaryViewBuilder::with_capacity(num_rows);
                for (p_idx, g_idx) in rows {
                    match resolve_derived(p_idx, g_idx)? {
                        Some(bytes) => b.append_value(&bytes),
                        None => b.append_null(),
                    }
                }
                Ok(Arc::new(b.finish()))
            }
            other => Err(DataFusionError::Internal(format!(
                "unsupported derived key output type {other:?}"
            ))),
        }
    }
}

/// Emits one `SUM(length(col))` Arrow column in `output_type` (`Int64`,
/// `UInt64`, or `Float64`), emitting `NULL` for groups with `count == 0`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on integer overflow or
/// [`DataFusionError::Internal`] for an unsupported output type.
fn emit_sum_length_column(
    states: impl ExactSizeIterator<Item = LengthSumCount>,
    output_type: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = states.len();
    match output_type {
        DataType::Int64 => {
            let mut builder = Int64Builder::with_capacity(n);
            for st in states {
                if st.count == 0 {
                    builder.append_null();
                } else {
                    let v = i64::try_from(st.sum).map_err(|_| {
                        DataFusionError::Execution("SUM(length) overflowed Int64".to_owned())
                    })?;
                    builder.append_value(v);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt64 => {
            let mut builder = UInt64Builder::with_capacity(n);
            for st in states {
                if st.count == 0 {
                    builder.append_null();
                } else {
                    let v = u64::try_from(st.sum).map_err(|_| {
                        DataFusionError::Execution("SUM(length) overflowed UInt64".to_owned())
                    })?;
                    builder.append_value(v);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Float64 => {
            let mut builder = Float64Builder::with_capacity(n);
            for st in states {
                builder.append_option((st.count > 0).then(|| st.sum.to_f64()).flatten());
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Internal(format!(
            "unsupported SumLengthSameCol output type: {other:?}"
        ))),
    }
}

/// Emits one `MIN(length(col))` or `MAX(length(col))` Arrow column in
/// `output_type` (`Int32`, `Int64`, `UInt32`, `UInt64`, or `Float64`),
/// emitting `NULL` for groups with `LEN_MINMAX_EMPTY`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on integer overflow or
/// [`DataFusionError::Internal`] for an unsupported output type.
fn emit_minmax_length_column(
    values: impl ExactSizeIterator<Item = u64>,
    output_type: &DataType,
) -> DataFusionResult<ArrayRef> {
    let n = values.len();
    match output_type {
        DataType::Int32 => {
            let mut builder = Int32Builder::with_capacity(n);
            for v in values {
                if v == LEN_MINMAX_EMPTY {
                    builder.append_null();
                } else {
                    let iv = i32::try_from(v).map_err(|_| {
                        DataFusionError::Execution("MIN/MAX(length) overflowed Int32".to_owned())
                    })?;
                    builder.append_value(iv);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Int64 => {
            let mut builder = Int64Builder::with_capacity(n);
            for v in values {
                if v == LEN_MINMAX_EMPTY {
                    builder.append_null();
                } else {
                    let iv = i64::try_from(v).map_err(|_| {
                        DataFusionError::Execution("MIN/MAX(length) overflowed Int64".to_owned())
                    })?;
                    builder.append_value(iv);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt32 => {
            let mut builder = UInt32Builder::with_capacity(n);
            for v in values {
                if v == LEN_MINMAX_EMPTY {
                    builder.append_null();
                } else {
                    let uv = u32::try_from(v).map_err(|_| {
                        DataFusionError::Execution("MIN/MAX(length) overflowed UInt32".to_owned())
                    })?;
                    builder.append_value(uv);
                }
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::UInt64 => {
            let mut builder = UInt64Builder::with_capacity(n);
            for v in values {
                builder.append_option((v != LEN_MINMAX_EMPTY).then_some(v));
            }
            Ok(Arc::new(builder.finish()))
        }
        DataType::Float64 => {
            let mut builder = Float64Builder::with_capacity(n);
            for v in values {
                builder.append_option((v != LEN_MINMAX_EMPTY).then(|| v.to_f64()).flatten());
            }
            Ok(Arc::new(builder.finish()))
        }
        other => Err(DataFusionError::Internal(format!(
            "unsupported MinLength/MaxLength output type: {other:?}"
        ))),
    }
}

/// Borrowed group key reference for Top-K tie-break comparison across either
/// standard [`GroupKeyTable`] or lazy [`DerivedFpGroupKeys`].
enum TopKKeyRef<'a> {
    /// Standard [`GroupKey`] backed by `arena` and `registry`.
    Standard {
        /// Group key handle.
        key: GroupKey,
        /// Arena backing out-of-line [`GroupKey::Str`].
        arena: &'a StringArena,
        /// Dictionary registry backing [`GroupKey::DictStr`].
        registry: &'a DictRegistry,
    },
    /// Lazy derived `Fp128` representative resolved only on count tie-breaks.
    DerivedFp {
        /// Representative provenance for this derived group.
        rep: DerivedFpRep,
        /// Prefix-delim extraction pattern for lazy derived byte comparison.
        pattern: PrefixDelimPattern,
        /// Arena backing [`DerivedFpRep::Owned`] fallback keys.
        owned_arena: &'a [u8],
        /// Dictionary registry owning `dict_slot`.
        registry: &'a DictRegistry,
    },
}

impl TopKKeyRef<'_> {
    /// Invokes `f` with the resolved derived key bytes (or `None` for SQL
    /// `NULL`) when `self` is [`Self::DerivedFp`], without copying the derived
    /// slice into an un-admitted `Vec<u8>`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding a front-coded restart block or
    /// reading dictionary entry bytes fails.
    fn with_derived_bytes<R>(
        &self,
        f: impl FnOnce(Option<&[u8]>) -> DataFusionResult<R>,
    ) -> DataFusionResult<R> {
        let Self::DerivedFp {
            rep,
            pattern,
            owned_arena,
            registry,
        } = self
        else {
            return f(None);
        };
        let (dict_slot, rep_code) = match *rep {
            DerivedFpRep::Null => return f(None),
            DerivedFpRep::Owned { offset, len } => {
                let start = offset as usize;
                return f(Some(&owned_arena[start..start + len as usize]));
            }
            DerivedFpRep::DictCode { slot, code } => (slot, code),
        };
        let slice = registry.get(dict_slot);
        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = slice {
            fp_entry
                .with_resolved_entry_bytes(rep_code, |opt| {
                    let derived =
                        opt.map(|bytes| extract_prefix_delim_bytes(bytes, *pattern, true).0);
                    f(derived)
                })
                .map_err(|err| DataFusionError::External(Box::new(err)))?
        } else {
            let opt = slice.get_opt_bytes(rep_code)?;
            let derived = opt.map(|orig| extract_prefix_delim_bytes(orig, *pattern, true).0);
            f(derived)
        }
    }

    /// Compares two Top-K keys according to `(key_descending, key_nulls_first)`,
    /// propagating any lazy representative-resolution failure instead of
    /// coercing errors into SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving either derived representative
    /// fails.
    fn try_cmp_with_order(
        &self,
        other: &Self,
        key_descending: bool,
        key_nulls_first: bool,
    ) -> DataFusionResult<Ordering> {
        if let (
            Self::Standard {
                key: ka,
                arena: aa,
                registry: ra,
            },
            Self::Standard {
                key: kb,
                arena: ab,
                registry: rb,
            },
        ) = (self, other)
        {
            Ok(ka.cmp_cross_arena_with_order(
                (*aa, *ra),
                *kb,
                (*ab, *rb),
                key_descending,
                key_nulls_first,
            ))
        } else {
            self.with_derived_bytes(|a| {
                other.with_derived_bytes(|b| {
                    Ok(match (a, b) {
                        (None, None) => Ordering::Equal,
                        (None, Some(_)) => {
                            if key_nulls_first {
                                Ordering::Less
                            } else {
                                Ordering::Greater
                            }
                        }
                        (Some(_), None) => {
                            if key_nulls_first {
                                Ordering::Greater
                            } else {
                                Ordering::Less
                            }
                        }
                        (Some(sa), Some(sb)) => {
                            let ord = sa.cmp(sb);
                            if key_descending { ord.reverse() } else { ord }
                        }
                    })
                })
            })
        }
    }
}

/// Heap entry for bounded Top-K group selection in
/// [`DictGroupAccumulator::select_top_k_from_partitions`].
///
/// Ordered so the **worst** of the currently retained Top-K candidates sits at
/// the root of the fallible max-heap (smallest `count`, and on equal `count`,
/// worst tie-break key so better keys replace it).
struct TopKHeapEntry<'a> {
    /// Accumulated `COUNT` value for this group.
    count: u64,
    /// Radix partition index (`0` for single-accumulator selection).
    part_idx: usize,
    /// Dense group index within `parts[part_idx]`.
    group_idx: usize,
    /// Borrowed key reference (for deterministic tie-breaking on equal `count`).
    key_ref: TopKKeyRef<'a>,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
    /// Secondary key null placement (`true` = `NULLS FIRST`, `false` = `NULLS LAST`).
    key_nulls_first: bool,
}

impl TopKHeapEntry<'_> {
    /// Compares two candidates in desired output order: `count DESC`, then
    /// `key` according to `(key_descending, key_nulls_first)`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving a derived tie-break key
    /// fails.
    #[inline]
    fn try_cmp_best_first(&self, other: &Self) -> DataFusionResult<Ordering> {
        let count_ord = other.count.cmp(&self.count);
        if count_ord != Ordering::Equal {
            return Ok(count_ord);
        }
        self.key_ref
            .try_cmp_with_order(&other.key_ref, self.key_descending, self.key_nulls_first)
    }

    /// Returns `true` if `self` ranks strictly better than `other` in
    /// `(count DESC, key)` order.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if resolving a derived tie-break key
    /// fails.
    #[inline]
    fn try_is_better_than(&self, other: &Self) -> DataFusionResult<bool> {
        Ok(self.try_cmp_best_first(other)? == Ordering::Less)
    }
}

/// Pushes `entry` onto a fallible max-heap ordered by
/// [`TopKHeapEntry::try_cmp_best_first`] (worst retained candidate at index
/// `0`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any tie-break key resolution fails.
fn try_top_k_heap_push<'a>(
    heap: &mut Vec<TopKHeapEntry<'a>>,
    entry: TopKHeapEntry<'a>,
) -> DataFusionResult<()> {
    let mut idx = heap.len();
    heap.push(entry);
    while idx > 0 {
        let parent = (idx - 1) / 2;
        if heap[idx].try_cmp_best_first(&heap[parent])? == Ordering::Greater {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
    Ok(())
}

/// Restores the max-heap invariant on `heap` starting at `start` using
/// [`TopKHeapEntry::try_cmp_best_first`] (worst retained candidate at index
/// `0`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any tie-break key resolution fails.
fn try_top_k_heap_sift_down(
    heap: &mut [TopKHeapEntry<'_>],
    mut idx: usize,
) -> DataFusionResult<()> {
    let len = heap.len();
    loop {
        let left = 2 * idx + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let mut worst = left;
        if right < len && heap[right].try_cmp_best_first(&heap[left])? == Ordering::Greater {
            worst = right;
        }
        if heap[worst].try_cmp_best_first(&heap[idx])? == Ordering::Greater {
            heap.swap(idx, worst);
            idx = worst;
        } else {
            break;
        }
    }
    Ok(())
}

/// Replaces the worst retained candidate at `heap[0]` with `entry` and
/// restores the max-heap invariant.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if any tie-break key resolution fails.
fn try_top_k_heap_replace_root<'a>(
    heap: &mut [TopKHeapEntry<'a>],
    entry: TopKHeapEntry<'a>,
) -> DataFusionResult<()> {
    heap[0] = entry;
    try_top_k_heap_sift_down(heap, 0)
}

/// Zero-allocation exact equality check between rows `a` and `b` of an Arrow
/// derived-key `array`, used by [`DictGroupAccumulator::consume_live_codes`] to
/// collapse runs of consecutive dictionary codes that evaluate to the same
/// SQL group key (including `NULL == NULL` and canonicalized float `-0.0 == +0.0`
/// / `NaN == NaN`).
#[inline]
#[must_use]
fn arrow_values_equal(array: &dyn Array, a: usize, b: usize) -> bool {
    let a_null = array.is_null(a);
    let b_null = array.is_null(b);
    if a_null || b_null {
        return a_null && b_null;
    }
    match array.data_type() {
        DataType::Utf8 => array
            .as_any()
            .downcast_ref::<StringArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Utf8View => array
            .as_any()
            .downcast_ref::<StringViewArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::LargeUtf8 => array
            .as_any()
            .downcast_ref::<LargeStringArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Binary => array
            .as_any()
            .downcast_ref::<BinaryArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::BinaryView => array
            .as_any()
            .downcast_ref::<BinaryViewArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::LargeBinary => array
            .as_any()
            .downcast_ref::<LargeBinaryArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Boolean => array
            .as_any()
            .downcast_ref::<BooleanArray>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int8 => array
            .as_any()
            .downcast_ref::<Int8Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int16 => array
            .as_any()
            .downcast_ref::<Int16Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int32 => array
            .as_any()
            .downcast_ref::<Int32Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Int64 => array
            .as_any()
            .downcast_ref::<Int64Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt8 => array
            .as_any()
            .downcast_ref::<UInt8Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt16 => array
            .as_any()
            .downcast_ref::<UInt16Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt32 => array
            .as_any()
            .downcast_ref::<UInt32Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::UInt64 => array
            .as_any()
            .downcast_ref::<UInt64Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Float32 => array
            .as_any()
            .downcast_ref::<Float32Array>()
            .is_some_and(|arr| {
                let va = arr.value(a);
                let vb = arr.value(b);
                GroupKey::canonical_f32_bits(va) == GroupKey::canonical_f32_bits(vb)
            }),
        DataType::Float64 => array
            .as_any()
            .downcast_ref::<Float64Array>()
            .is_some_and(|arr| {
                let va = arr.value(a);
                let vb = arr.value(b);
                GroupKey::canonical_f64_bits(va) == GroupKey::canonical_f64_bits(vb)
            }),
        DataType::Date32 => array
            .as_any()
            .downcast_ref::<Date32Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Date64 => array
            .as_any()
            .downcast_ref::<Date64Array>()
            .is_some_and(|arr| arr.value(a) == arr.value(b)),
        DataType::Timestamp(unit, _) => match unit {
            TimeUnit::Second => array
                .as_any()
                .downcast_ref::<TimestampSecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
            TimeUnit::Millisecond => array
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
            TimeUnit::Microsecond => array
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
            TimeUnit::Nanosecond => array
                .as_any()
                .downcast_ref::<TimestampNanosecondArray>()
                .is_some_and(|arr| arr.value(a) == arr.value(b)),
        },
        _ => false,
    }
}

/// Builds a compact 1-column Arrow [`RecordBatch`] containing ONLY the valid
/// live dictionary entries listed in `touched`, typed to `source_field`.
fn build_live_codes_batch(
    dict: &DictValuesSlice,
    touched: &[u32],
    source_field: &FieldRef,
) -> DataFusionResult<RecordBatch> {
    let len = touched.len();
    let col: ArrayRef = match source_field.data_type() {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 dict entry: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(len);
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 dict entry: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 dict entry: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(len);
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        other => {
            return Err(DataFusionError::NotImplemented(format!(
                "unsupported dictionary source type: {other:?}"
            )));
        }
    };
    let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
    RecordBatch::try_new(schema, vec![col])
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Emits one deferred `MIN`/`MAX` output column from an iterator of
/// `(extremum, registry)` pairs, returning `(array, deferred_count)`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on invalid UTF-8 extremum bytes, or
/// [`DataFusionError::NotImplemented`] for an unsupported extremum output
/// [`DataType`].
fn emit_extremum_column_from_refs<'a, I>(
    items: I,
    data_type: &DataType,
) -> DataFusionResult<(ArrayRef, usize)>
where
    I: ExactSizeIterator<Item = (&'a DeferredStringExtremum, &'a DictRegistry)>,
{
    let len = items.len();
    let mut deferred_count = 0_usize;
    let array: ArrayRef = match data_type {
        DataType::Utf8 => {
            let mut offsets: Vec<i32> = Vec::with_capacity(len.saturating_add(1));
            offsets.push(0);
            let mut values: Vec<u8> = Vec::with_capacity(len.saturating_mul(16));
            let mut nulls = NullBufferBuilder::new(len);
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve_bytes(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => {
                        nulls.append_null();
                        offsets.push(i32::try_from(values.len()).map_err(|_| {
                            DataFusionError::Internal("Utf8 extremum offset overflow".to_owned())
                        })?);
                    }
                    Some(bytes) => {
                        nulls.append_non_null();
                        values.extend_from_slice(bytes);
                        offsets.push(i32::try_from(values.len()).map_err(|_| {
                            DataFusionError::Internal("Utf8 extremum offset overflow".to_owned())
                        })?);
                    }
                }
            }
            let offset_buf = OffsetBuffer::new(offsets.into());
            let arr = StringArray::try_new(offset_buf, Buffer::from_vec(values), nulls.finish())
                .map_err(|e| DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}")))?;
            Arc::new(arr)
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(len);
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve_bytes(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeUtf8 => {
            let mut offsets: Vec<i64> = Vec::with_capacity(len.saturating_add(1));
            offsets.push(0);
            let mut values: Vec<u8> = Vec::with_capacity(len.saturating_mul(16));
            let mut nulls = NullBufferBuilder::new(len);
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve_bytes(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => {
                        nulls.append_null();
                        offsets.push(i64::try_from(values.len()).map_err(|_| {
                            DataFusionError::Internal(
                                "LargeUtf8 extremum offset overflow".to_owned(),
                            )
                        })?);
                    }
                    Some(bytes) => {
                        nulls.append_non_null();
                        values.extend_from_slice(bytes);
                        offsets.push(i64::try_from(values.len()).map_err(|_| {
                            DataFusionError::Internal(
                                "LargeUtf8 extremum offset overflow".to_owned(),
                            )
                        })?);
                    }
                }
            }
            let offset_buf = OffsetBuffer::new(offsets.into());
            let arr =
                LargeStringArray::try_new(offset_buf, Buffer::from_vec(values), nulls.finish())
                    .map_err(|e| {
                        DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}"))
                    })?;
            Arc::new(arr)
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve_bytes(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => builder.append_value(bytes),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(len);
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve_bytes(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => builder.append_value(bytes),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve_bytes(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => builder.append_value(bytes),
                }
            }
            Arc::new(builder.finish())
        }
        other => {
            return Err(DataFusionError::NotImplemented(format!(
                "unsupported deferred extremum output type: {other:?}"
            )));
        }
    };
    Ok((array, deferred_count))
}

/// Applies `ancestor_mask` to `array` by nulling out masked rows so fallback
/// expression evaluation never sees ancestor-masked values.
fn apply_ancestor_mask_if_needed(
    array: &ArrayRef,
    ancestor_mask: Option<&Mask>,
) -> DataFusionResult<ArrayRef> {
    let Some(mask) = ancestor_mask else {
        return Ok(Arc::clone(array));
    };
    match mask {
        Mask::AllTrue(_) => Ok(Arc::clone(array)),
        Mask::AllFalse(len) => Ok(new_null_array(array.data_type(), *len)),
        Mask::Values(vals) => {
            let bools: Vec<bool> = (0..array.len()).map(|i| vals.value(i)).collect();
            let keep = arrow::array::BooleanArray::from(bools);
            let nulls = new_null_array(array.data_type(), array.len());
            arrow::compute::kernels::zip::zip(&keep, array, &nulls)
                .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
        }
    }
}

/// Reads an optional byte slice at `row` from an Arrow UTF-8 or binary array.
fn read_arrow_opt_bytes(array: &dyn Array, row: usize) -> DataFusionResult<Option<&[u8]>> {
    if array.is_null(row) {
        return Ok(None);
    }
    match array.data_type() {
        DataType::Utf8 => Ok(Some(
            array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| DataFusionError::Internal("expected StringArray".to_owned()))?
                .value(row)
                .as_bytes(),
        )),
        DataType::Utf8View => Ok(Some(
            array
                .as_any()
                .downcast_ref::<StringViewArray>()
                .ok_or_else(|| DataFusionError::Internal("expected StringViewArray".to_owned()))?
                .value(row)
                .as_bytes(),
        )),
        DataType::LargeUtf8 => Ok(Some(
            array
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .ok_or_else(|| DataFusionError::Internal("expected LargeStringArray".to_owned()))?
                .value(row)
                .as_bytes(),
        )),
        DataType::Binary => Ok(Some(
            array
                .as_any()
                .downcast_ref::<BinaryArray>()
                .ok_or_else(|| DataFusionError::Internal("expected BinaryArray".to_owned()))?
                .value(row),
        )),
        DataType::BinaryView => Ok(Some(
            array
                .as_any()
                .downcast_ref::<BinaryViewArray>()
                .ok_or_else(|| DataFusionError::Internal("expected BinaryViewArray".to_owned()))?
                .value(row),
        )),
        DataType::LargeBinary => Ok(Some(
            array
                .as_any()
                .downcast_ref::<LargeBinaryArray>()
                .ok_or_else(|| DataFusionError::Internal("expected LargeBinaryArray".to_owned()))?
                .value(row),
        )),
        other => Err(DataFusionError::NotImplemented(format!(
            "unsupported fallback string source type: {other:?}"
        ))),
    }
}

/// Sentinel [`CompactHashRecord::dict_slot`] value indicating that
/// [`CompactHashRecord::code`] indexes a non-dictionary fallback group inside
/// [`CompactWorkerRegistry::fallback_acc`].
pub(crate) const COMPACT_FALLBACK_DICT_SLOT: u32 = u32::MAX;

/// Compact 24-byte fingerprint-count record emitted per positive-count
/// dictionary code without reading string bytes during scan or scatter.
///
/// Partitioned across `P` owner radix partitions by top bits of [`Self::hash`]
/// so equal strings from any worker or dictionary slice always land in the same
/// owner partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct CompactHashRecord {
    /// Cached 64-bit string fingerprint (`LocalByteHasher` with `BYTE_HASHER_SEED`).
    pub(crate) hash: u64,
    /// Positive row count for `(dict_slot, code)` in this slice (`>= 1`).
    pub(crate) count: u64,
    /// Local slot index in the emitting worker's [`DictRegistry`], or
    /// [`COMPACT_FALLBACK_DICT_SLOT`] for a non-dictionary fallback group.
    pub(crate) dict_slot: u32,
    /// Dictionary code within `registry.get(dict_slot)`, or fallback group
    /// index when `dict_slot == COMPACT_FALLBACK_DICT_SLOT`.
    pub(crate) code: u32,
}

const _: () = {
    assert!(size_of::<CompactHashRecord>() == 24);
};

/// Minimum element count requested from [`oracle_region_depot`] for one
/// fixed-size 64 KiB partition block of 24-byte [`CompactHashRecord`]s
/// (`2,730 * 24 = 65,520 <= 65,536`, mapping to the 64 KiB typed depot class
/// whose exact allocated capacity is `2,731` elements = `65,544` bytes).
const COMPACT_PARTITION_BLOCK_MIN_ELEMS: usize = 65_536 / size_of::<CompactHashRecord>();

/// Exact byte footprint of one 64 KiB [`CompactHashRecord`] block leased from
/// [`oracle_region_depot`].
const COMPACT_PARTITION_BLOCK_BYTES: usize =
    RegionDepot::pooled_vec_capacity_bytes::<CompactHashRecord>(COMPACT_PARTITION_BLOCK_MIN_ELEMS);

const _: () = {
    assert!(COMPACT_PARTITION_BLOCK_MIN_ELEMS == 2_730);
    assert!(COMPACT_PARTITION_BLOCK_BYTES == 2_731 * size_of::<CompactHashRecord>());
};

/// Chain of fixed-size 64 KiB [`oracle_region_depot`]-backed
/// [`CompactHashRecord`] blocks for one compact radix partition.
///
/// Appending never reallocates or copies previously written records: when the
/// tail block fills, a new fixed-size block is leased from
/// [`oracle_region_depot`]. Dropping returns every block back to
/// [`oracle_region_depot`] via [`RegionDepot::put_vec`] for resident page reuse
/// across partitions and queries.
#[derive(Default)]
pub(crate) struct CompactPartitionBlocks {
    /// Fixed-size depot-leased blocks in append order. Every block except
    /// possibly the last is full (`len == capacity`).
    blocks: Vec<Vec<CompactHashRecord>>,
    /// Total number of records stored across all blocks.
    len: usize,
    /// Running exact heap byte footprint (block spine capacity plus sum of all
    /// block capacities) maintained incrementally in `O(1)`.
    allocated_bytes: usize,
}

impl CompactPartitionBlocks {
    /// Creates an empty block chain with zero initial heap allocation.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            blocks: Vec::new(),
            len: 0,
            allocated_bytes: 0,
        }
    }

    /// Returns the total number of [`CompactHashRecord`]s stored across all
    /// blocks.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when this partition contains zero records.
    #[inline]
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrows the slice of fixed-size record blocks in append order.
    #[inline]
    #[must_use]
    pub(crate) fn blocks(&self) -> &[Vec<CompactHashRecord>] {
        &self.blocks
    }

    /// Returns exact heap bytes currently owned by this partition's block spine
    /// and all leased blocks in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) const fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }
}

impl Drop for CompactPartitionBlocks {
    /// Returns every leased 64 KiB block back to [`oracle_region_depot`] via
    /// [`RegionDepot::put_vec`] for resident page reuse across partitions and
    /// queries.
    ///
    /// Callers must settle or release the owning [`FusedReservation`] before
    /// dropping this value so parked blocks are never counted against an active
    /// query memory reservation while sitting in the depot.
    fn drop(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        let depot = oracle_region_depot();
        for block in self.blocks.drain(..) {
            depot.put_vec(block);
        }
        self.len = 0;
        self.allocated_bytes = 0;
    }
}

#[cfg(test)]
impl From<Vec<CompactHashRecord>> for CompactPartitionBlocks {
    /// Wraps a test `Vec<CompactHashRecord>` as a single-block
    /// [`CompactPartitionBlocks`] with exact byte-footprint accounting.
    fn from(records: Vec<CompactHashRecord>) -> Self {
        if records.is_empty() {
            return Self::new();
        }
        let len = records.len();
        let rec_bytes = records
            .capacity()
            .saturating_mul(size_of::<CompactHashRecord>());
        let blocks = vec![records];
        let spine_bytes = blocks
            .capacity()
            .saturating_mul(size_of::<Vec<CompactHashRecord>>());
        Self {
            blocks,
            len,
            allocated_bytes: spine_bytes.saturating_add(rec_bytes),
        }
    }
}

/// Maps a 64-bit string `hash` to its owner radix partition index in
/// `0..num_parts` (`num_parts` must be a non-zero power of two) using the top
/// bits of `hash`, keeping low bits unconstrained for per-partition open
/// addressing.
#[inline]
#[must_use]
pub(crate) fn compact_partition_index(hash: u64, num_parts: usize) -> usize {
    if num_parts <= 1 {
        return 0;
    }
    debug_assert!(num_parts.is_power_of_two());
    let shift = 64 - num_parts.trailing_zeros();
    usize::try_from(hash >> shift).unwrap_or(0)
}

/// Read-only dictionary and fallback key registry retained per scan worker so
/// parallel compact merge workers can resolve candidate `(worker_idx, dict_slot, code)`
/// contributions to exact byte slices during Top-K verification.
pub(crate) struct CompactWorkerRegistry {
    /// Pinned dictionary slices observed by this scan worker.
    registry: DictRegistry,
    /// Optional non-dictionary fallback accumulator populated only when a
    /// worker encountered flat-string or Arrow fallback spans.
    fallback_acc: Option<DictGroupAccumulator>,
}

impl CompactWorkerRegistry {
    /// Resolves `(dict_slot, code)` to its exact byte slice, borrowing directly
    /// from a pinned `Flat` / `VarBinView` dictionary or `fallback_acc` string
    /// arena (using `inline_buf` for `<= 12`-byte inline keys), or decoding
    /// ONLY the enclosing `<= 32`-entry restart block into reusable governed
    /// `block_buf` for [`DictValuesSlice::FrontCodedFingerprints`].
    ///
    /// Calls `admit_scratch(needed_len)` BEFORE growing `block_buf`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `admit_scratch`
    /// rejects scratch growth, [`DataFusionError::Internal`] if a dictionary
    /// code or fallback group index is out of bounds or unexpectedly `NULL`,
    /// or [`DataFusionError::External`] if front-coded block decoding fails.
    pub(crate) fn resolve_bytes_into<'a>(
        &'a self,
        dict_slot: u32,
        code: u32,
        inline_buf: &'a mut [u8; INLINE_STR_MAX],
        block_buf: &'a mut Vec<u8>,
        exec_ctx: Option<&mut vortex::array::ExecutionCtx>,
        admit_scratch: &mut impl FnMut(usize) -> DataFusionResult<()>,
    ) -> DataFusionResult<&'a [u8]> {
        if dict_slot == COMPACT_FALLBACK_DICT_SLOT {
            let acc = self.fallback_acc.as_ref().ok_or_else(|| {
                DataFusionError::Internal("missing fallback accumulator for compact record".into())
            })?;
            let grp = code as usize;
            let key = *acc.keys().keys().get(grp).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "fallback group index {grp} out of bounds for len={}",
                    acc.keys().len()
                ))
            })?;
            let bytes = key
                .str_bytes(acc.keys().arena(), acc.registry(), inline_buf)
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "fallback compact record at group {grp} is not a valid string key"
                    ))
                })?;
            return Ok(bytes);
        }
        let dict = self
            .registry
            .dicts()
            .get(dict_slot as usize)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "compact dict_slot {dict_slot} out of bounds for len={}",
                    self.registry.dicts().len()
                ))
            })?;
        match dict {
            DictValuesSlice::FrontCodedFingerprints(entry) => {
                use vortex::array::VortexSessionExecute as _;
                let mut fallback_ctx = if exec_ctx.is_none() {
                    Some(crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx())
                } else {
                    None
                };
                let ctx = match exec_ctx {
                    Some(c) => c,
                    None => fallback_ctx.as_mut().expect("fallback ctx"),
                };
                let mut admit_err: Option<DataFusionError> = None;
                let resolved =
                    entry.resolve_entry_bytes_into(code, block_buf, ctx, &mut |needed_len| {
                        if let Err(err) = admit_scratch(needed_len) {
                            admit_err = Some(err);
                            return Err(vortex::error::vortex_err!(
                                "query memory pool exhausted growing front-coded block scratch"
                            ));
                        }
                        Ok(())
                    });
                if let Some(err) = admit_err {
                    return Err(err);
                }
                let ok = resolved.map_err(|e| DataFusionError::External(Box::new(e)))?;
                if !ok {
                    return Err(DataFusionError::Internal(format!(
                        "compact front-coded fingerprint record ({dict_slot}, {code}) resolved to NULL or OOB"
                    )));
                }
                Ok(block_buf.as_slice())
            }
            DictValuesSlice::Flat(_) | DictValuesSlice::VarBinView { .. } => {
                dict.get_opt_bytes(code)?.ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "compact dict record ({dict_slot}, {code}) resolved to NULL"
                    ))
                })
            }
        }
    }

    /// Constructs a [`CompactWorkerRegistry`] directly from a [`DictRegistry`]
    /// for unit tests exercising exact collision resolution.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_registry_for_test(registry: DictRegistry) -> Self {
        Self {
            registry,
            fallback_acc: None,
        }
    }
}

/// Worker-local compact fingerprint-count collector for single-dictionary
/// `COUNT(*)` / `COUNT(col)` Top-K queries.
///
/// Bypasses worker-local generic `GroupKeyTable` interning completely on
/// dictionary spans: for each positive-count code, emits a 24-byte
/// [`CompactHashRecord`] directly into `num_parts` radix partitions using
/// cached [`DictValuesSlice::entry_hashes`] with zero string-byte reads.
pub(crate) struct CompactFingerprintCollector {
    /// Pinned dictionary slices referenced by emitted [`CompactHashRecord`]s.
    registry: DictRegistry,
    /// `num_parts` radix-partitioned block chains (length is a non-zero power
    /// of two), each backed by fixed-size 64 KiB [`oracle_region_depot`] blocks.
    partitions: Vec<CompactPartitionBlocks>,
    /// Running sum of [`CompactPartitionBlocks::allocated_bytes`] across all
    /// partitions, maintained incrementally in `O(1)`.
    partition_allocated_bytes: usize,
    /// Total `NULL` rows observed by this worker across dictionary and fallback
    /// spans.
    null_count: u64,
    /// Whether at least one SQL `NULL` key was observed by this worker
    /// (tracked independently of [`Self::null_count`] so `COUNT(key)` with
    /// no `COUNT(*)` still emits `(NULL, 0)` on fallback inputs).
    has_null_group: bool,
    /// Total non-null records emitted across all partitions.
    total_records: usize,
    /// Deterministic 64-bit byte hasher matching `FlatDict::compute_entry_hashes`
    /// (used only for non-`FlatDict` `VarBinView` dictionaries lacking cached
    /// hashes).
    hasher: datafusion::common::hash_utils::LocalByteHasher,
    /// Lazily allocated fallback accumulator used ONLY when a scan batch
    /// contains non-dictionary flat-string spans.
    fallback_acc: Option<DictGroupAccumulator>,
    /// Aggregate kinds mirrored for lazy fallback accumulator creation.
    aggs: Vec<DictGroupAggKind>,
}

impl CompactFingerprintCollector {
    /// Creates an empty collector partitioned into `num_parts` radix buckets
    /// (`num_parts` must be a non-zero power of two).
    #[must_use]
    pub(crate) fn new(aggs: &[DictGroupAggKind], num_parts: usize) -> Self {
        let parts = num_parts.max(1).next_power_of_two();
        Self {
            registry: DictRegistry::default(),
            partitions: (0..parts).map(|_| CompactPartitionBlocks::new()).collect(),
            partition_allocated_bytes: 0,
            null_count: 0,
            has_null_group: false,
            total_records: 0,
            hasher: datafusion::common::hash_utils::LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            fallback_acc: None,
            aggs: aggs.to_vec(),
        }
    }

    /// Returns `true` when this collector has observed zero records and zero
    /// `NULL` rows.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.total_records == 0
            && self.null_count == 0
            && !self.has_null_group
            && self
                .fallback_acc
                .as_ref()
                .is_none_or(DictGroupAccumulator::is_empty)
    }

    /// Returns a conservative upper bound on additional registry bytes needed
    /// to pin `additional_dicts` new dictionary slices.
    #[inline]
    #[must_use]
    pub(crate) fn registry_growth_bytes(&self, additional_dicts: usize) -> usize {
        self.registry.worst_case_growth_bytes(additional_dicts)
    }

    /// Returns exact heap bytes currently allocated by this collector's
    /// partition block chains, pinned dictionary registry, and optional
    /// fallback accumulator in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let part_headers = self
            .partitions
            .capacity()
            .saturating_mul(size_of::<CompactPartitionBlocks>());
        part_headers
            .saturating_add(self.partition_allocated_bytes)
            .saturating_add(self.registry.allocated_bytes())
            .saturating_add(
                self.fallback_acc
                    .as_ref()
                    .map_or(0, DictGroupAccumulator::allocated_bytes),
            )
    }

    /// Cold path for [`Self::push_record_reserved`] that pre-admits a new
    /// fixed-size 64 KiB [`oracle_region_depot`] block (plus the transient
    /// overlap peak of old + new outer block spine during reallocation) on
    /// `pre_admit` BEFORE acquiring the block, updates incremental byte
    /// accounting in `O(1)`, and reconciles down to the post-reallocation
    /// footprint when the spine reallocated.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// or fallible spine allocation rejects the new block.
    #[cold]
    #[inline(never)]
    fn push_record_new_block_reserved(
        &mut self,
        part_idx: usize,
        record: CompactHashRecord,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let old_spine_cap = self.partitions[part_idx].blocks.capacity();
        let need_spine_grow = self.partitions[part_idx].blocks.len() == old_spine_cap;
        let new_spine_cap = if old_spine_cap == 0 {
            4
        } else {
            old_spine_cap.saturating_mul(2)
        };
        // During spine reallocation both old and new spine buffers coexist in
        // memory; `old_spine_cap` is already counted in `self.allocated_bytes()`,
        // so adding `new_spine_cap` bytes admits the exact `(old + new)` peak.
        let spine_peak_add_bytes = if need_spine_grow {
            new_spine_cap.saturating_mul(size_of::<Vec<CompactHashRecord>>())
        } else {
            0
        };
        let peak_add_bytes = spine_peak_add_bytes.saturating_add(COMPACT_PARTITION_BLOCK_BYTES);
        if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            let peak_target = external_bytes
                .saturating_add(self.allocated_bytes())
                .saturating_add(peak_add_bytes);
            reservation.sync(peak_target)?;
        }
        let part = &mut self.partitions[part_idx];
        if need_spine_grow {
            part.blocks
                .try_reserve_exact(new_spine_cap - old_spine_cap)
                .map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact partition block spine allocation failed: {e}"
                    ))
                })?;
        }
        let actual_spine_grow_bytes = part
            .blocks
            .capacity()
            .saturating_sub(old_spine_cap)
            .saturating_mul(size_of::<Vec<CompactHashRecord>>());
        let mut block =
            oracle_region_depot().take_vec::<CompactHashRecord>(COMPACT_PARTITION_BLOCK_MIN_ELEMS);
        let actual_block_bytes = block
            .capacity()
            .saturating_mul(size_of::<CompactHashRecord>());
        block.push(record);
        part.blocks.push(block);
        part.len = part.len.saturating_add(1);
        let net_added_bytes = actual_spine_grow_bytes.saturating_add(actual_block_bytes);
        part.allocated_bytes = part.allocated_bytes.saturating_add(net_added_bytes);
        self.partition_allocated_bytes = self
            .partition_allocated_bytes
            .saturating_add(net_added_bytes);
        if need_spine_grow
            && old_spine_cap > 0
            && let Some((reservation, external_bytes)) = pre_admit.as_mut()
        {
            reservation.sync_exact(external_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(())
    }

    /// Pushes `record` into radix partition `part_idx` without updating
    /// [`Self::total_records`], allowing tight per-chunk loops to accumulate
    /// record counts in a local register and flush once per chunk.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// rejects a new partition block.
    #[inline]
    fn push_into_part_reserved(
        &mut self,
        part_idx: usize,
        record: CompactHashRecord,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let part = &mut self.partitions[part_idx];
        if let Some(tail) = part.blocks.last_mut()
            && tail.len() < tail.capacity()
        {
            tail.push(record);
            part.len = part.len.saturating_add(1);
            return Ok(());
        }
        self.push_record_new_block_reserved(part_idx, record, pre_admit)
    }

    /// Pushes `record` into radix partition `part_idx` without reallocating or
    /// copying existing records, leasing a new fixed-size 64 KiB block from
    /// [`oracle_region_depot`] under `pre_admit` only when the tail block is
    /// full.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// rejects a new partition block.
    #[inline]
    fn push_record_reserved(
        &mut self,
        part_idx: usize,
        record: CompactHashRecord,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        self.push_into_part_reserved(part_idx, record, pre_admit)?;
        self.total_records = self.total_records.saturating_add(1);
        Ok(())
    }

    /// Emits one [`CompactHashRecord`] per positive-count dictionary code in
    /// `counter` directly into `self.partitions` without interning into a
    /// worker-local hash table or reading string bytes when `dict_slice` has
    /// cached [`DictValuesSlice::entry_hashes`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] on memory-pool refusal, or
    /// [`DataFusionError::Internal`] if a dictionary code is out of bounds.
    pub(crate) fn consume_live_codes_with_reservation(
        &mut self,
        dict_slice: DictValuesSlice,
        counter: &SliceCodeCounter,
        cancel: Option<&CancellationToken>,
        mut pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        /// Lookahead distance (in touched codes) for software-pipelined L2/L3
        /// prefetching of cached dictionary entry hashes during sparse flushes.
        const SPARSE_HASH_PREFETCH_DIST: usize = 8;

        let mut total_null_count = counter.null_count();
        let live_count = counter.live_code_count();
        if live_count > 0 {
            let dict_slot = if let Some(existing) = self.registry.slot_of(&dict_slice) {
                existing
            } else {
                self.registry.register(dict_slice.clone())
            };
            let cached_hashes = dict_slice.entry_hashes();
            let num_parts = self.partitions.len();
            debug_assert!(num_parts.is_power_of_two());
            let part_shift: u32 = if num_parts <= 1 {
                0
            } else {
                64 - num_parts.trailing_zeros()
            };
            let part_mask = num_parts.saturating_sub(1);
            let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);
            let dense = counter.is_dense();

            if let DictValuesSlice::FrontCodedFingerprints(ref fp_entry) = dict_slice {
                let fps = fp_entry.table.fingerprints();
                let validity = fp_entry.table.validity.as_ref();
                if dense {
                    let counts = counter.counts();
                    let valid_len = counts.len().min(fps.len());
                    if u32::try_from(valid_len.saturating_sub(1)).is_err() {
                        return Err(DataFusionError::Internal(format!(
                            "dictionary length {valid_len} exceeds u32 code range"
                        )));
                    }
                    let mut base = 0_usize;
                    while base < valid_len {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let end = base.saturating_add(poll_chunk).min(valid_len);
                        let cnt_chunk = &counts[base..end];
                        let fp_chunk = &fps[base..end];
                        let mut code = u32::try_from(base).unwrap_or(0);
                        let mut chunk_added = 0_usize;
                        for i in 0..cnt_chunk.len() {
                            let cnt = cnt_chunk[i];
                            if cnt != 0 {
                                let count = u64::from(cnt);
                                if validity.is_some_and(|bits| !bits.value(base + i)) {
                                    total_null_count = total_null_count.saturating_add(count);
                                } else {
                                    let hash = fp_chunk[i][0];
                                    let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0)
                                        & part_mask;
                                    self.push_into_part_reserved(
                                        part_idx,
                                        CompactHashRecord {
                                            hash,
                                            count,
                                            dict_slot,
                                            code,
                                        },
                                        &mut pre_admit,
                                    )?;
                                    chunk_added = chunk_added.saturating_add(1);
                                }
                            }
                            code = code.wrapping_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                        base = end;
                    }
                    if counts.len() > fps.len() {
                        for (offset, &cnt) in counts[fps.len()..].iter().enumerate() {
                            if cnt != 0 {
                                let code = fps.len().saturating_add(offset);
                                return Err(DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={}",
                                    fps.len()
                                )));
                            }
                        }
                    }
                } else {
                    let fps_len = fps.len();
                    for code_chunk in counter.touched().chunks(poll_chunk) {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let chunk_len = code_chunk.len();
                        let mut chunk_added = 0_usize;
                        for i in 0..chunk_len {
                            let pf_i = i + SPARSE_HASH_PREFETCH_DIST;
                            if pf_i < chunk_len {
                                let next_code = code_chunk[pf_i] as usize;
                                if next_code < fps_len {
                                    prefetch_slice_element(fps, next_code);
                                }
                            }
                            let code = code_chunk[i];
                            let count = counter.count_of(code);
                            if count == 0 {
                                continue;
                            }
                            let code_idx = code as usize;
                            let fp = *fps.get(code_idx).ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={fps_len}"
                                ))
                            })?;
                            if validity.is_some_and(|bits| !bits.value(code_idx)) {
                                total_null_count = total_null_count.saturating_add(count);
                                continue;
                            }
                            let hash = fp[0];
                            let part_idx =
                                usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                            self.push_into_part_reserved(
                                part_idx,
                                CompactHashRecord {
                                    hash,
                                    count,
                                    dict_slot,
                                    code,
                                },
                                &mut pre_admit,
                            )?;
                            chunk_added = chunk_added.saturating_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                    }
                }
            } else if dense {
                let counts = counter.counts();
                if let Some(hashes) = cached_hashes {
                    let valid_len = counts.len().min(hashes.len());
                    if u32::try_from(valid_len.saturating_sub(1)).is_err() {
                        return Err(DataFusionError::Internal(format!(
                            "dictionary length {valid_len} exceeds u32 code range"
                        )));
                    }
                    let mut base = 0_usize;
                    while base < valid_len {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let end = base.saturating_add(poll_chunk).min(valid_len);
                        let cnt_chunk = &counts[base..end];
                        let hash_chunk = &hashes[base..end];
                        let mut code = u32::try_from(base).unwrap_or(0);
                        let mut chunk_added = 0_usize;
                        for i in 0..cnt_chunk.len() {
                            let cnt = cnt_chunk[i];
                            if cnt != 0 {
                                let hash = hash_chunk[i];
                                let part_idx =
                                    usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                                self.push_into_part_reserved(
                                    part_idx,
                                    CompactHashRecord {
                                        hash,
                                        count: u64::from(cnt),
                                        dict_slot,
                                        code,
                                    },
                                    &mut pre_admit,
                                )?;
                                chunk_added = chunk_added.saturating_add(1);
                            }
                            code = code.wrapping_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                        base = end;
                    }
                    if counts.len() > hashes.len() {
                        for (offset, &cnt) in counts[hashes.len()..].iter().enumerate() {
                            if cnt != 0 {
                                let code = hashes.len().saturating_add(offset);
                                return Err(DataFusionError::Internal(format!(
                                    "dictionary code {code} out of bounds for dict_len={}",
                                    hashes.len()
                                )));
                            }
                        }
                    }
                } else {
                    if u32::try_from(counts.len().saturating_sub(1)).is_err() {
                        return Err(DataFusionError::Internal(format!(
                            "dictionary length {} exceeds u32 code range",
                            counts.len()
                        )));
                    }
                    let mut base = 0_usize;
                    while base < counts.len() {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        let end = base.saturating_add(poll_chunk).min(counts.len());
                        let cnt_chunk = &counts[base..end];
                        let mut code = u32::try_from(base).unwrap_or(0);
                        let mut chunk_added = 0_usize;
                        for &cnt in cnt_chunk {
                            if cnt != 0 {
                                let count = u64::from(cnt);
                                if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                                    let hash = self.hasher.hash_bytes(bytes);
                                    let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0)
                                        & part_mask;
                                    self.push_into_part_reserved(
                                        part_idx,
                                        CompactHashRecord {
                                            hash,
                                            count,
                                            dict_slot,
                                            code,
                                        },
                                        &mut pre_admit,
                                    )?;
                                    chunk_added = chunk_added.saturating_add(1);
                                } else {
                                    total_null_count = total_null_count.saturating_add(count);
                                }
                            }
                            code = code.wrapping_add(1);
                        }
                        self.total_records = self.total_records.saturating_add(chunk_added);
                        base = end;
                    }
                }
            } else if let Some(hashes) = cached_hashes {
                let hashes_len = hashes.len();
                for code_chunk in counter.touched().chunks(poll_chunk) {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let chunk_len = code_chunk.len();
                    let mut chunk_added = 0_usize;
                    for i in 0..chunk_len {
                        let pf_i = i + SPARSE_HASH_PREFETCH_DIST;
                        if pf_i < chunk_len {
                            let next_code = code_chunk[pf_i] as usize;
                            if next_code < hashes_len {
                                prefetch_slice_element(hashes, next_code);
                            }
                        }
                        let code = code_chunk[i];
                        let count = counter.count_of(code);
                        if count == 0 {
                            continue;
                        }
                        let hash = *hashes.get(code as usize).ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "dictionary code {code} out of bounds for dict_len={hashes_len}"
                            ))
                        })?;
                        let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                        self.push_into_part_reserved(
                            part_idx,
                            CompactHashRecord {
                                hash,
                                count,
                                dict_slot,
                                code,
                            },
                            &mut pre_admit,
                        )?;
                        chunk_added = chunk_added.saturating_add(1);
                    }
                    self.total_records = self.total_records.saturating_add(chunk_added);
                }
            } else {
                for code_chunk in counter.touched().chunks(poll_chunk) {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let mut chunk_added = 0_usize;
                    for &code in code_chunk {
                        let count = counter.count_of(code);
                        if count == 0 {
                            continue;
                        }
                        let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                            total_null_count = total_null_count.saturating_add(count);
                            continue;
                        };
                        let hash = self.hasher.hash_bytes(bytes);
                        let part_idx = usize::try_from(hash >> part_shift).unwrap_or(0) & part_mask;
                        self.push_into_part_reserved(
                            part_idx,
                            CompactHashRecord {
                                hash,
                                count,
                                dict_slot,
                                code,
                            },
                            &mut pre_admit,
                        )?;
                        chunk_added = chunk_added.saturating_add(1);
                    }
                    self.total_records = self.total_records.saturating_add(chunk_added);
                }
            }
        }
        if total_null_count > 0 {
            self.has_null_group = true;
            self.null_count = self.null_count.saturating_add(total_null_count);
        }
        Ok(())
    }

    /// Consumes a non-dictionary Arrow fallback array into the lazily created
    /// [`Self::fallback_acc`], preserving exactness on mixed dict + flat files.
    ///
    /// # Errors
    ///
    /// Propagates memory-pool exhaustion, cancellation, or decoding errors from
    /// [`DictGroupAccumulator::consume_fallback_arrow_with_reservation`].
    pub(crate) fn consume_fallback_arrow_with_reservation(
        &mut self,
        col: &ArrayRef,
        ancestor_mask: Option<&Mask>,
        ctx: &super::DictFlushCtx<'_>,
        pre_admit: Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let non_fallback_bytes = self.allocated_bytes().saturating_sub(
            self.fallback_acc
                .as_ref()
                .map_or(0, DictGroupAccumulator::allocated_bytes),
        );
        let acc = self
            .fallback_acc
            .get_or_insert_with(|| DictGroupAccumulator::new(&self.aggs));
        let mapped_pre_admit =
            pre_admit.map(|(res, ext)| (res, ext.saturating_add(non_fallback_bytes)));
        acc.consume_fallback_arrow_with_reservation(col, ancestor_mask, ctx, mapped_pre_admit)
    }

    /// Estimates worst-case growth for consuming a fallback Arrow column.
    #[must_use]
    pub(crate) fn estimate_arrow_growth(&self, col: &ArrayRef) -> usize {
        if let Some(acc) = &self.fallback_acc {
            acc.estimate_arrow_growth(col)
        } else {
            DictGroupAccumulator::new(&self.aggs).estimate_arrow_growth(col)
        }
    }

    /// Emits any groups accumulated in [`Self::fallback_acc`] into
    /// [`Self::partitions`] using [`COMPACT_FALLBACK_DICT_SLOT`] without an
    /// intermediate staging vector, and records any fallback `NULL` group
    /// independently of its aggregate count (preserving `(NULL, 0)` for
    /// `COUNT(key)` queries without `COUNT(*)`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if partition growth
    /// exceeds the query memory pool.
    pub(crate) fn finalize_fallback_into_partitions(
        &mut self,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<()> {
        if self
            .fallback_acc
            .as_ref()
            .is_none_or(DictGroupAccumulator::is_empty)
        {
            self.fallback_acc = None;
            return Ok(());
        }
        let count_lane_idx = self
            .aggs
            .iter()
            .position(|a| matches!(a, DictGroupAggKind::CountStar))
            .unwrap_or(0);
        let fallback_is_count_star = matches!(
            self.aggs.get(count_lane_idx),
            Some(DictGroupAggKind::CountStar)
        );
        let Some(acc) = self.fallback_acc.take() else {
            return Ok(());
        };
        let fallback_bytes = acc.allocated_bytes();
        let num_parts = self.partitions.len();
        let fallback_count_lane = match acc.agg_slots.get(count_lane_idx) {
            Some(AggLaneSlot::Count(idx)) => *idx,
            _ => 0,
        };
        let mut emit_res: DataFusionResult<()> = Ok(());
        for grp_idx in 0..acc.keys.len() {
            let key = acc.keys.keys()[grp_idx];
            let count = acc.count_lanes[fallback_count_lane][grp_idx];
            if matches!(key, GroupKey::Null) {
                self.has_null_group = true;
                if fallback_is_count_star {
                    self.null_count = self.null_count.saturating_add(count);
                }
                continue;
            }
            if count == 0 {
                continue;
            }
            let hash = acc.keys.hashes()[grp_idx];
            let part_idx = compact_partition_index(hash, num_parts);
            let code = u32::try_from(grp_idx).expect("fallback group index fits in u32");
            let mut pre_admit = Some((&mut *reservation, fallback_bytes));
            if let Err(err) = self.push_record_reserved(
                part_idx,
                CompactHashRecord {
                    hash,
                    count,
                    dict_slot: COMPACT_FALLBACK_DICT_SLOT,
                    code,
                },
                &mut pre_admit,
            ) {
                emit_res = Err(err);
                break;
            }
        }
        self.fallback_acc = Some(acc);
        emit_res
    }

    /// Consumes this collector into
    /// `(worker_registry, partitions, null_count, has_null_group)`.
    #[must_use]
    pub(crate) fn into_parts(
        self,
    ) -> (
        CompactWorkerRegistry,
        Vec<CompactPartitionBlocks>,
        u64,
        bool,
    ) {
        (
            CompactWorkerRegistry {
                registry: self.registry,
                fallback_acc: self.fallback_acc,
            },
            self.partitions,
            self.null_count,
            self.has_null_group,
        )
    }
}

/// Exact verified winner `(key_bytes, count)` rendered by
/// [`reduce_and_emit_compact_top_k_candidates`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompactConfirmedWinner {
    /// Exact non-null UTF-8/binary key bytes.
    pub(crate) key_bytes: Vec<u8>,
    /// Exact summed row count across all workers and dictionary slices.
    pub(crate) count: u64,
}

/// Returns the exact heap byte footprint (vector capacity plus owned key
/// payload capacities) retained by a slice/vector of [`CompactConfirmedWinner`].
#[inline]
#[must_use]
pub(crate) fn compact_winners_allocated_bytes(winners: &Vec<CompactConfirmedWinner>) -> usize {
    let vec_bytes = winners
        .capacity()
        .saturating_mul(size_of::<CompactConfirmedWinner>());
    let payload_bytes: usize = winners.iter().map(|w| w.key_bytes.capacity()).sum();
    vec_bytes.saturating_add(payload_bytes)
}

/// Lightweight unrendered Top-K candidate referencing an exact representative
/// `(worker_idx, dict_slot, code)` in [`CompactWorkerRegistry`] plus its exact
/// summed `count`.
///
/// Carried across owner radix partitions into global count reduction with zero
/// owned output string allocations. Candidates strictly below the global
/// `K`-th count threshold are eliminated before output rendering; per-partition
/// tie tails remain strictly `O(K)`-bounded via worst-first binary-heap
/// compaction once a partition's tie tail exceeds `max(2 * K, 64)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CompactTopKCandidate {
    /// Exact summed row count across all workers and dictionary slices.
    pub(crate) count: u64,
    /// Index into the worker registry slice (`workers: &[CompactWorkerRegistry]`).
    pub(crate) worker_idx: u32,
    /// Dictionary slot (`COMPACT_FALLBACK_DICT_SLOT` for fallback accumulator).
    pub(crate) dict_slot: u32,
    /// Dictionary code (or fallback group index).
    pub(crate) code: u32,
}

/// Returns the exact heap byte footprint retained by a vector of
/// [`CompactTopKCandidate`].
#[inline]
#[must_use]
pub(crate) fn compact_candidates_allocated_bytes(candidates: &Vec<CompactTopKCandidate>) -> usize {
    candidates
        .capacity()
        .saturating_mul(size_of::<CompactTopKCandidate>())
}

/// Test-only execution counters tracking late Top-K candidate reduction and
/// string rendering work separately from boundary tie-comparison decoding.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct CompactTopKRenderMetrics {
    /// Number of owner radix partitions created for this execution.
    pub(crate) radix_partitions: AtomicUsize,
    /// Number of candidates eliminated by global count reduction (`count < T`)
    /// before any string rendering.
    pub(crate) globally_eliminated_candidates: AtomicUsize,
    /// Number of output-payload string renderings performed for candidates
    /// eliminated by global count reduction (must remain `0`).
    pub(crate) eliminated_output_renderings: AtomicUsize,
    /// Number of output-payload string renderings performed for final global
    /// surviving rows (bounded by `<= K` before `OFFSET`).
    pub(crate) output_payload_renderings: AtomicUsize,
    /// Number of string decodes performed specifically for lexical tie-break
    /// comparison on the `K`-th count boundary (tracked separately from output
    /// rendering).
    pub(crate) tie_comparison_decodes: AtomicUsize,
    /// Maximum compressed entries decoded in any single front-coded restart
    /// block call touched during tie-breaking or output rendering.
    pub(crate) max_compressed_restart_entries: AtomicUsize,
}

/// Shared monotonic lower bound on the global `K`-th largest count across
/// key-disjoint owner radix partitions.
///
/// Because owner radix partitions are strictly key-disjoint, every exact
/// candidate count observed from a completed partition (plus the optional
/// global `NULL` group) represents a distinct key. Once `limit` distinct counts
/// have been observed, the smallest of those top `limit` counts is a sound
/// global lower bound: any bucket or candidate with `count < floor()` is
/// mathematically eliminated from the global Top-`K`.
pub(crate) struct CompactGlobalCountFloor {
    /// Current confirmed global `K`-th largest count (`0` until `limit`
    /// distinct counts have been observed).
    floor: AtomicU64,
    /// Min-heap retaining the top `limit` observed counts across completed
    /// partitions.
    top_counts: Mutex<BinaryHeap<std::cmp::Reverse<u64>>>,
    /// Target Top-K bound (`limit + offset`).
    limit: usize,
}

impl CompactGlobalCountFloor {
    /// Creates a new shared global count floor for `limit`, pre-admitting its
    /// `limit`-entry count heap on `reservation`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` rejects
    /// the count heap backing bytes or allocation fails.
    pub(crate) fn try_new_reserved(
        limit: usize,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let bytes = limit
            .checked_mul(size_of::<std::cmp::Reverse<u64>>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact global count floor heap byte overflow for limit={limit}"
                ))
            })?;
        reservation.sync_exact(bytes)?;
        let mut buf: Vec<std::cmp::Reverse<u64>> = Vec::new();
        buf.try_reserve_exact(limit).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact global count floor heap allocation failed: {e}"
            ))
        })?;
        Ok(Self {
            floor: AtomicU64::new(0),
            top_counts: Mutex::new(BinaryHeap::from(buf)),
            limit,
        })
    }

    /// Returns the current confirmed global `K`-th count lower bound.
    #[inline]
    #[must_use]
    pub(crate) fn floor(&self) -> u64 {
        self.floor.load(AtomicOrdering::Relaxed)
    }

    /// Records one exact distinct-key count (such as the optional global `NULL`
    /// group) and advances [`Self::floor`] if the `limit`-th largest count rises.
    pub(crate) fn observe_count(&self, count: u64) {
        if self.limit == 0 || count <= self.floor() {
            return;
        }
        let Ok(mut heap) = self.top_counts.lock() else {
            return;
        };
        if heap.len() < self.limit {
            heap.push(std::cmp::Reverse(count));
            if heap.len() == self.limit
                && let Some(&std::cmp::Reverse(min_top)) = heap.peek()
            {
                self.floor.fetch_max(min_top, AtomicOrdering::Relaxed);
            }
        } else if heap
            .peek()
            .is_some_and(|&std::cmp::Reverse(min_top)| count > min_top)
        {
            let _ = heap.pop();
            heap.push(std::cmp::Reverse(count));
            if let Some(&std::cmp::Reverse(min_top)) = heap.peek() {
                self.floor.fetch_max(min_top, AtomicOrdering::Relaxed);
            }
        }
    }

    /// Records all exact distinct-key counts from one completed radix partition
    /// and advances [`Self::floor`] when the global `K`-th count increases.
    pub(crate) fn observe_candidates(&self, candidates: &[CompactTopKCandidate]) {
        if self.limit == 0 || candidates.is_empty() {
            return;
        }
        let Ok(mut heap) = self.top_counts.lock() else {
            return;
        };
        let mut cur_floor = self.floor.load(AtomicOrdering::Relaxed);
        for cand in candidates {
            let c = cand.count;
            if heap.len() < self.limit {
                heap.push(std::cmp::Reverse(c));
                if heap.len() == self.limit
                    && let Some(&std::cmp::Reverse(min_top)) = heap.peek()
                {
                    cur_floor = cur_floor.max(min_top);
                }
            } else if c > cur_floor
                && heap
                    .peek()
                    .is_some_and(|&std::cmp::Reverse(min_top)| c > min_top)
            {
                let _ = heap.pop();
                heap.push(std::cmp::Reverse(c));
                if let Some(&std::cmp::Reverse(min_top)) = heap.peek() {
                    cur_floor = cur_floor.max(min_top);
                }
            }
        }
        if cur_floor > 0 {
            self.floor.fetch_max(cur_floor, AtomicOrdering::Relaxed);
        }
    }
}

/// Min-heap wrapper over [`CompactTopKCandidate`] ordered by ascending `count`
/// so `BinaryHeap::peek` returns the smallest retained count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReverseCountCandidate(CompactTopKCandidate);

impl PartialOrd for ReverseCountCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ReverseCountCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.count.cmp(&self.0.count)
    }
}

/// Bounded max-heap wrapper over [`CompactConfirmedWinner`] ordered so the
/// **worst** retained winner sits at the root (`BinaryHeap::peek`).
#[derive(Clone, Debug)]
struct CompactWinnerHeapEntry {
    /// Exact verified non-null winner.
    winner: CompactConfirmedWinner,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
}

impl CompactWinnerHeapEntry {
    /// Compares two non-null winners in desired output order (`count DESC`,
    /// then `key_bytes` in `key_descending` order).
    #[inline]
    fn cmp_best_first(&self, other: &Self) -> Ordering {
        other.winner.count.cmp(&self.winner.count).then_with(|| {
            if self.key_descending {
                other.winner.key_bytes.cmp(&self.winner.key_bytes)
            } else {
                self.winner.key_bytes.cmp(&other.winner.key_bytes)
            }
        })
    }
}

impl PartialEq for CompactWinnerHeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_best_first(other) == Ordering::Equal
    }
}

impl Eq for CompactWinnerHeapEntry {}

impl PartialOrd for CompactWinnerHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CompactWinnerHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_best_first(other)
    }
}

/// 32-byte generation-stamped open-addressed hash-count bucket inside
/// [`CompactHashBucketTable`].
///
/// `generation != table.current_gen` unambiguously marks an empty/stale slot
/// (since freshly zeroed slots have `generation == 0` and `current_gen` is
/// always `>= 1`), enabling `O(1)` partition clears with zero `memset` while
/// still allowing `hash == 0` without a separate occupied bitmap.
///
/// Each bucket also records the first contributing `(worker_idx, dict_slot,
/// code)` and `contrib_count`. When `contrib_count == 1`, all rows in the
/// bucket came from a single exact dictionary entry, so
/// [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`] extracts it
/// directly from the bucket without rescanning partition records. If
/// `worker_idx > u16::MAX`,
/// `contrib_count` is set to `2` so Phase B resolves exact provenance using the
/// full `u32` worker index from `part_chunks`.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct CompactHashBucket {
    /// 64-bit string hash.
    hash: u64,
    /// Exact upper bound on any single string's count in this hash bucket.
    total_count: u64,
    /// Dictionary slot (or `COMPACT_FALLBACK_DICT_SLOT`) of the first
    /// contribution inserted into this bucket.
    first_dict_slot: u32,
    /// Dictionary code (or fallback group index) of the first contribution
    /// inserted into this bucket.
    first_code: u32,
    /// Generation stamp matching [`CompactHashBucketTable::current_gen`] for
    /// live slots (`0` or any prior generation = empty slot).
    generation: u32,
    /// Worker index of the first contribution inserted into this bucket (valid
    /// when `contrib_count == 1`).
    first_worker_idx: u16,
    /// Distinct-source counter (`0` = empty, `1` = single exact source stored
    /// inline, `>= 2` = multiple sources requiring exact-equality collection
    /// only if selected as a Top-K candidate).
    contrib_count: u16,
}

const _: () = {
    assert!(size_of::<CompactHashBucket>() == 32);
};

/// Estimates conservative physical SwissTable heap bytes for a `HashMap` or
/// `HashSet` with logical capacity `cap` and `entry_bytes`-wide entries.
#[inline]
#[must_use]
fn estimate_compact_hash_table_bytes(cap: usize, entry_bytes: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap
        .saturating_mul(8)
        .div_ceil(7)
        .max(16)
        .next_power_of_two();
    buckets
        .saturating_mul(entry_bytes.saturating_add(1))
        .saturating_add(16)
}

/// Reusable, memory-reserved scratch state owned by [`CompactHashBucketTable`]
/// and reused across resolution rounds and across radix partitions on one merge
/// worker.
///
/// Field declaration order drops all owned heap containers BEFORE dropping
/// [`Self::reservation`], ensuring heap memory is freed before the
/// corresponding `MemoryPool` charge is released.
#[derive(Default)]
struct CompactResolveScratch {
    /// Reusable min-heap buffer for Round 1 top-`batch_size` candidate
    /// selection (`Reverse((total_count, hash, slot_idx))`).
    cand_heap: BinaryHeap<std::cmp::Reverse<(u64, u64, usize)>>,
    /// Reusable sorted candidate batch `(total_count, hash, slot_idx)` for
    /// Round 1.
    batch: Vec<(u64, u64, usize)>,
    /// Reusable sorted list of remaining unresolved candidates
    /// `(total_count, hash, slot_idx)` populated at most once per partition
    /// when Round 1 does not prove completion, eliminating full-table slot
    /// rescans on Rounds 2..N.
    remaining: Vec<(u64, u64, usize)>,
    /// Boundary hashes (`total_count == max_remaining_unresolved`) resolved in
    /// Round 1, consulted only once during the Round 2 filtered scan.
    round1_boundary_hashes: HashSet<u64>,
    /// Reusable `hash -> multi_contribs index` lookup table for Phase B
    /// multi-source candidate collection.
    multi_map: HashMap<u64, usize>,
    /// Reusable per-candidate contribution lists for Phase B (inner `Vec`
    /// capacities are retained across rounds and partitions).
    multi_contribs: Vec<Vec<(u32, u32, u32, u64)>>,
    /// Incremental sum of `v.capacity() * size_of::<(u32, u32, u32, u64)>()`
    /// across all inner vectors in [`Self::multi_contribs`].
    multi_contrib_cap_bytes: usize,
    /// Reusable governed byte buffer for deferred single-block front-coded
    /// dictionary resolution via `resolve_entry_bytes_into`.
    block_buf: Vec<u8>,
    /// Pool identity to which [`Self::reservation`] is currently bound.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Continuous memory reservation covering all heap buffers in this struct.
    reservation: Option<FusedReservation>,
    /// Diagnostic count of backing-capacity growths for `cand_heap` / `batch`
    /// (for verifying cross-round and cross-partition scratch reuse in tests).
    #[cfg(test)]
    alloc_count: usize,
}

impl CompactResolveScratch {
    /// Releases all retained scratch buffers and drops the bound
    /// [`FusedReservation`], immediately returning all reserved bytes to the
    /// memory pool.
    fn release(&mut self) {
        self.cand_heap = BinaryHeap::new();
        self.batch = Vec::new();
        self.remaining = Vec::new();
        self.round1_boundary_hashes = HashSet::new();
        self.multi_map = HashMap::new();
        self.multi_contribs = Vec::new();
        self.multi_contrib_cap_bytes = 0;
        self.block_buf = Vec::new();
        self.reservation = None;
        self.pool = None;
    }

    /// Returns exact heap bytes currently retained by the non-Phase-B scratch
    /// buffers (`cand_heap`, `batch`, `remaining`, `round1_boundary_hashes`).
    #[inline]
    #[must_use]
    fn base_allocated_bytes(&self) -> usize {
        self.cand_heap
            .capacity()
            .saturating_mul(size_of::<std::cmp::Reverse<(u64, u64, usize)>>())
            .saturating_add(
                self.batch
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64, usize)>()),
            )
            .saturating_add(
                self.remaining
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64, usize)>()),
            )
            .saturating_add(estimate_compact_hash_table_bytes(
                self.round1_boundary_hashes.capacity(),
                size_of::<u64>(),
            ))
    }

    /// Returns exact heap bytes currently retained by Phase B multi-source
    /// scratch buffers (`multi_map`, outer `multi_contribs`, and inner
    /// contribution vectors).
    #[inline]
    #[must_use]
    fn multi_allocated_bytes(&self) -> usize {
        estimate_compact_hash_table_bytes(self.multi_map.capacity(), size_of::<(u64, usize)>())
            .saturating_add(
                self.multi_contribs
                    .capacity()
                    .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
            )
            .saturating_add(self.multi_contrib_cap_bytes)
    }

    /// Returns total heap bytes currently retained by all scratch buffers.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.base_allocated_bytes()
            .saturating_add(self.multi_allocated_bytes())
            .saturating_add(self.block_buf.capacity())
    }

    /// Prepares this scratch state for a new resolution call on `pool`,
    /// clearing logical contents while retaining backing capacities whenever
    /// `pool` matches the previously bound pool.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if syncing the retained
    /// reservation against `pool` fails.
    fn prepare_for_pool(&mut self, pool: &Arc<dyn MemoryPool>) -> DataFusionResult<()> {
        if self.pool.as_ref().is_none_or(|p| !Arc::ptr_eq(p, pool)) {
            self.release();
            self.pool = Some(Arc::clone(pool));
            self.reservation = Some(FusedReservation::new(
                "FusedDictGroupExec[compact_resolve]",
                pool,
            ));
        } else {
            self.cand_heap.clear();
            self.batch.clear();
            self.remaining.clear();
            self.round1_boundary_hashes.clear();
            self.multi_map.clear();
            for v in &mut self.multi_contribs {
                v.clear();
            }
            self.block_buf.clear();
        }
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur)?;
        }
        Ok(())
    }

    /// Ensures [`Self::cand_heap`] and [`Self::batch`] have capacity for at
    /// least `cand_heap_cap` and `batch_cap` elements respectively,
    /// pre-admitting reallocation peak bytes BEFORE allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    fn ensure_round1_capacity(
        &mut self,
        cand_heap_cap: usize,
        batch_cap: usize,
    ) -> DataFusionResult<()> {
        if self.cand_heap.capacity() < cand_heap_cap {
            let add_peak =
                cand_heap_cap.saturating_mul(size_of::<std::cmp::Reverse<(u64, u64, usize)>>());
            let cur = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(cur.saturating_add(add_peak))?;
            }
            let mut buf = std::mem::take(&mut self.cand_heap).into_vec();
            buf.clear();
            buf.try_reserve_exact(cand_heap_cap).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact candidate heap allocation failed: {e}"
                ))
            })?;
            self.cand_heap = BinaryHeap::from(buf);
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
            let after = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(after)?;
            }
        }
        if self.batch.capacity() < batch_cap {
            let add_peak = batch_cap.saturating_mul(size_of::<(u64, u64, usize)>());
            let cur = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(cur.saturating_add(add_peak))?;
            }
            self.batch.clear();
            self.batch.try_reserve_exact(batch_cap).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact candidate batch allocation failed: {e}"
                ))
            })?;
            #[cfg(test)]
            {
                self.alloc_count = self.alloc_count.saturating_add(1);
            }
            let after = self.allocated_bytes();
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(after)?;
            }
        }
        Ok(())
    }

    /// Ensures [`Self::round1_boundary_hashes`] can hold at least `needed`
    /// hashes without rehashing, pre-admitting peak bytes BEFORE growing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission
    /// fails.
    fn ensure_boundary_hashes_capacity(&mut self, needed: usize) -> DataFusionResult<()> {
        if needed <= self.round1_boundary_hashes.capacity() {
            return Ok(());
        }
        let target_cap = needed.max(16).next_power_of_two();
        let add_peak = estimate_compact_hash_table_bytes(target_cap, size_of::<u64>());
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur.saturating_add(add_peak))?;
        }
        self.round1_boundary_hashes
            .reserve(target_cap.saturating_sub(self.round1_boundary_hashes.len()));
        let after = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(after)?;
        }
        Ok(())
    }

    /// Appends `entry` to [`Self::remaining`], pre-admitting geometric growth
    /// peak bytes BEFORE reallocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    #[inline]
    fn push_remaining(&mut self, entry: (u64, u64, usize)) -> DataFusionResult<()> {
        if self.remaining.len() == self.remaining.capacity() {
            self.grow_remaining()?;
        }
        self.remaining.push(entry);
        Ok(())
    }

    /// Cold path that doubles [`Self::remaining`] capacity after pre-admitting
    /// old + new buffer overlap on [`Self::reservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    #[cold]
    #[inline(never)]
    fn grow_remaining(&mut self) -> DataFusionResult<()> {
        let old_cap = self.remaining.capacity();
        let new_cap = if old_cap == 0 {
            64
        } else {
            old_cap.saturating_mul(2)
        };
        let add_peak = new_cap.saturating_mul(size_of::<(u64, u64, usize)>());
        let cur = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(cur.saturating_add(add_peak))?;
        }
        self.remaining
            .try_reserve_exact(new_cap - old_cap)
            .map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact remaining-candidate allocation failed: {e}"
                ))
            })?;
        let after = self.allocated_bytes();
        if let Some(res) = self.reservation.as_mut() {
            res.sync_exact(after)?;
        }
        Ok(())
    }
}

/// Bijective 64-bit avalanche mixer used to derive uniformly distributed
/// overflow-subdivision route bits from any 64-bit bucket hash.
///
/// Because this mixer is deterministic and bijective on `u64`, identical hashes
/// always map to the same sub-partition while sequential or fixed-prefix hashes
/// split evenly across binary subdivision branches.
#[inline]
#[must_use]
const fn compact_overflow_route_hash(mut h: u64) -> u64 {
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Hash-space sub-partition filter used for bounded-table overflow routing in
/// [`CompactHashBucketTable`].
///
/// At `depth == 0`, every hash matches without extra bit mixing. When a bounded
/// ingest overflows, the active split forks into two disjoint child splits
/// fixing the next bit of [`compact_overflow_route_hash`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactHashSubSplit {
    /// Number of route bits currently fixed (`0` = full unfiltered partition).
    pub(crate) depth: u8,
    /// Required low-`depth` bit pattern of [`compact_overflow_route_hash`].
    pub(crate) branch: u64,
}

impl CompactHashSubSplit {
    /// Returns `true` when `hash` belongs to this hash-space sub-partition.
    #[inline]
    #[must_use]
    pub(crate) const fn matches(self, hash: u64) -> bool {
        if self.depth == 0 {
            return true;
        }
        let mask = if self.depth >= 64 {
            u64::MAX
        } else {
            (1_u64 << self.depth) - 1
        };
        (compact_overflow_route_hash(hash) & mask) == self.branch
    }

    /// Splits this sub-partition into two disjoint child sub-partitions on the
    /// next route bit, or returns `None` when maximum route depth (`63`) has
    /// already been reached.
    #[inline]
    #[must_use]
    pub(crate) const fn split_children(self) -> Option<[Self; 2]> {
        if self.depth >= 63 {
            return None;
        }
        let bit = 1_u64 << self.depth;
        let next_depth = self.depth + 1;
        Some([
            Self {
                depth: next_depth,
                branch: self.branch,
            },
            Self {
                depth: next_depth,
                branch: self.branch | bit,
            },
        ])
    }
}

/// Outcome of one bounded partition ingest attempt in
/// [`CompactHashBucketTable::try_ingest_partition_bounded`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CompactBoundedIngestStatus {
    /// All matching non-zero records fit within the bounded load-factor limit
    /// without mid-ingest growth or bucket relocation.
    Complete {
        /// Number of non-zero matching records folded into the table.
        folded_records: usize,
    },
    /// A new distinct hash could not be inserted without exceeding the bounded
    /// table's load-factor limit; the caller must subdivide the hash space
    /// instead of reallocating and relocating live buckets in-place.
    Overflowed {
        /// Number of non-zero matching records folded prior to exhaustion.
        folded_records: usize,
        /// Number of occupied buckets in the table when exhaustion occurred.
        occupied: usize,
    },
}

/// Snapshot of diagnostic and storage counters on [`CompactHashBucketTable`].
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactHashBucketTableCounters {
    /// Number of mid-ingest table reallocations/growths (`grow_to` calls).
    pub(crate) ingest_table_growths: usize,
    /// Number of live 32-byte buckets copied/relocated during table growths.
    pub(crate) relocated_live_buckets: usize,
    /// Number of bucket slots written during partition clears (`0` for O(1)
    /// generation-stamped clears; `slots.len()` on `u32::MAX` wraparound).
    pub(crate) partition_clear_slot_writes: usize,
    /// Number of bounded-table overflow subdivisions triggered during ingest.
    pub(crate) overflow_subdivisions: usize,
    /// Current power-of-two bucket slot count.
    pub(crate) bucket_capacity: usize,
    /// Current bucket slot array storage in bytes (`32 * bucket_capacity`).
    pub(crate) bucket_storage_bytes: usize,
    /// Cumulative newly allocated bucket-storage bytes since construction or
    /// the last [`CompactHashBucketTable::reset_counters`] call.
    pub(crate) table_allocation_bytes: usize,
}

/// Tight, memory-reserved open-addressed `(hash -> total_count)` aggregation
/// table reused across owner radix partitions on one merge worker.
pub(crate) struct CompactHashBucketTable {
    /// Power-of-two slot array (`len == 0` until pre-sized or first insert).
    slots: Vec<CompactHashBucket>,
    /// Number of occupied slots (`slot.generation == self.current_gen`).
    occupied: usize,
    /// Maximum occupied count before the next insert would exceed the 70% load
    /// factor (`floor(slots.len() * 7 / 10)`, or `0` when empty).
    growth_limit: usize,
    /// Active non-zero generation stamp (`1..=u32::MAX`) distinguishing live
    /// slots from stale slots left by earlier partitions without zero-filling.
    current_gen: u32,
    /// When `true`, the caller explicitly pinned a bounded capacity via
    /// [`Self::reserve_bounded`], so [`Self::ingest_partition`] never replaces
    /// the table with a larger capacity.
    explicit_bounded: bool,
    /// Set to `true` when [`Self::ingest_partition`] encountered bounded-table
    /// overflow so [`Self::extract_top_k_candidates_with_ctx`] resolves the
    /// partition via [`Self::fold_partition_bounded`] leaf subdivision instead
    /// of in-place table growth.
    overflowed: bool,
    /// Reusable, memory-reserved candidate resolution scratch retained across
    /// resolution rounds and across radix partitions on one merge worker.
    resolve_scratch: CompactResolveScratch,
    /// Number of mid-ingest `grow_to` reallocations since construction or the
    /// last [`Self::reset_counters`].
    #[cfg(test)]
    ingest_table_growths: usize,
    /// Number of live 32-byte buckets copied/relocated during mid-ingest
    /// `grow_to` reallocations since construction or [`Self::reset_counters`].
    #[cfg(test)]
    relocated_live_buckets: usize,
    /// Number of bucket slots overwritten by [`Self::clear_retain_capacity`]
    /// (`0` for O(1) generation bumps; `slots.len()` on `u32::MAX` wraparound).
    #[cfg(test)]
    partition_clear_slot_writes: usize,
    /// Number of bounded-table overflow subdivisions performed by
    /// [`Self::fold_partition_bounded`] since construction or
    /// [`Self::reset_counters`].
    #[cfg(test)]
    overflow_subdivisions: usize,
    /// Cumulative newly allocated bucket-storage bytes since construction or
    /// the last [`Self::reset_counters`].
    #[cfg(test)]
    table_allocation_bytes: usize,
    /// Diagnostic count of `grow_to` rehashes during inserts (for verifying
    /// zero-rehash partition pre-sizing in unit tests).
    #[cfg(test)]
    grow_count: usize,
    /// Diagnostic count of full `self.slots.fill(...)` clears performed by
    /// [`Self::clear_retain_capacity`] (only expected on `u32::MAX -> 1`
    /// generation wraparound).
    #[cfg(test)]
    clear_full_fills: usize,
    /// Diagnostic count of full `self.slots` scans performed by the most recent
    /// [`Self::extract_top_k_candidates_with_ctx`] call.
    #[cfg(test)]
    resolve_slot_scans: usize,
    /// Diagnostic count of candidate extraction rounds executed by the most
    /// recent [`Self::extract_top_k_candidates_with_ctx`] call.
    #[cfg(test)]
    resolve_rounds: usize,
    /// Diagnostic count of mid-merge byte-equality comparisons executed by the
    /// most recent [`Self::extract_top_k_candidates_with_ctx`] call (`0` under
    /// the unified 128-bit `Fp128` merge path).
    #[cfg(test)]
    mid_merge_byte_eq_comparisons: usize,
}

impl CompactHashBucketTable {
    /// Creates an empty hash-bucket table with zero initial allocation.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            occupied: 0,
            growth_limit: 0,
            current_gen: 1,
            explicit_bounded: false,
            overflowed: false,
            resolve_scratch: CompactResolveScratch::default(),
            #[cfg(test)]
            ingest_table_growths: 0,
            #[cfg(test)]
            relocated_live_buckets: 0,
            #[cfg(test)]
            partition_clear_slot_writes: 0,
            #[cfg(test)]
            overflow_subdivisions: 0,
            #[cfg(test)]
            table_allocation_bytes: 0,
            #[cfg(test)]
            grow_count: 0,
            #[cfg(test)]
            clear_full_fills: 0,
            #[cfg(test)]
            resolve_slot_scans: 0,
            #[cfg(test)]
            resolve_rounds: 0,
            #[cfg(test)]
            mid_merge_byte_eq_comparisons: 0,
        }
    }

    /// Computes the power-of-two bucket capacity with 70% load-factor headroom
    /// for `expected_unique_keys`, returning `None` on `usize` overflow.
    #[inline]
    #[must_use]
    pub(crate) fn bounded_capacity_for_keys(expected_unique_keys: usize) -> Option<usize> {
        if expected_unique_keys == 0 {
            return Some(0);
        }
        let with_headroom = expected_unique_keys.checked_mul(10)?.div_ceil(7).max(16);
        with_headroom.checked_next_power_of_two()
    }

    /// Pre-sizes this table up front as a bounded open-addressed table sized
    /// for `expected_unique_keys` (power-of-two capacity with 70% load-factor
    /// headroom, e.g. `65_536` unique keys -> `131_072` buckets, `4_194_304`
    /// bytes).
    ///
    /// When the table already holds at least the required bucket capacity, this
    /// is a zero-allocation warm reuse no-op (`table_allocation_bytes` unchanged).
    /// Otherwise, any prior slot buffer is released before allocating the new
    /// capacity so old and new tables never coexist and zero live buckets are
    /// relocated.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if capacity computation
    /// overflows `usize`, `reservation` rejects the requested bytes, or
    /// fallible allocation fails.
    pub(crate) fn reserve_bounded(
        &mut self,
        expected_unique_keys: usize,
        reservation: &mut FusedReservation,
        external_bytes: usize,
    ) -> DataFusionResult<()> {
        self.explicit_bounded = true;
        let target_cap = Self::bounded_capacity_for_keys(expected_unique_keys).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "CompactHashBucketTable bounded capacity overflow for {expected_unique_keys} keys"
            ))
        })?;
        if target_cap == 0 || self.slots.len() >= target_cap {
            return Ok(());
        }
        self.reserve_exact_bounded_cap(target_cap, reservation, external_bytes)
    }

    /// Allocates an exact power-of-two bounded bucket array of `target_cap`
    /// slots, releasing any smaller prior buffer first so old and new tables
    /// never overlap and zero live buckets are relocated.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if byte calculation
    /// overflows, `reservation` rejects the requested bytes, or allocation
    /// fails.
    fn reserve_exact_bounded_cap(
        &mut self,
        target_cap: usize,
        reservation: &mut FusedReservation,
        external_bytes: usize,
    ) -> DataFusionResult<()> {
        debug_assert!(target_cap.is_power_of_two());
        let new_bytes = target_cap
            .checked_mul(size_of::<CompactHashBucket>())
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "CompactHashBucketTable storage byte overflow for {target_cap} buckets"
                ))
            })?;

        if !self.slots.is_empty() {
            self.slots = Vec::new();
            self.occupied = 0;
            self.growth_limit = 0;
            self.current_gen = 1;
            self.overflowed = false;
            reservation.sync_exact(external_bytes)?;
        }

        reservation.sync_exact(external_bytes.saturating_add(new_bytes))?;
        let mut new_slots: Vec<CompactHashBucket> = Vec::new();
        if let Err(e) = new_slots.try_reserve_exact(target_cap) {
            let _ = reservation.sync_exact(external_bytes);
            return Err(DataFusionError::ResourcesExhausted(format!(
                "CompactHashBucketTable bounded allocation failed for {target_cap} slots: {e}"
            )));
        }
        new_slots.resize(target_cap, CompactHashBucket::default());
        self.slots = new_slots;
        self.occupied = 0;
        self.growth_limit = target_cap.saturating_mul(7) / 10;
        self.current_gen = 1;
        self.overflowed = false;
        #[cfg(test)]
        {
            self.table_allocation_bytes = self.table_allocation_bytes.saturating_add(new_bytes);
        }
        reservation.sync_exact(external_bytes.saturating_add(self.allocated_bytes()))?;
        Ok(())
    }

    /// Pre-sizes this table up front for `expected_unique_keys` (with a
    /// `1_024`-slot / 32 KiB floor), stepping down by powers of two if the
    /// memory pool rejects the full target capacity so tight-pool partitions
    /// run inside the largest fitting bounded table and subdivide on overflow.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if even the minimum
    /// `1_024`-slot (32 KiB) bounded table cannot be admitted by `reservation`.
    fn reserve_bounded_fitting_pool(
        &mut self,
        expected_unique_keys: usize,
        reservation: &mut FusedReservation,
        external_bytes: usize,
    ) -> DataFusionResult<()> {
        /// Minimum bounded bucket capacity (32 KiB) used by implicit
        /// production partition sizing.
        const COMPACT_MIN_BOUNDED_SLOTS: usize = 1_024;
        /// Key count corresponding to `COMPACT_MIN_BOUNDED_SLOTS` at 70% load.
        const COMPACT_MIN_BOUNDED_KEYS: usize = 700;

        let (keys, target_cap) = match Self::bounded_capacity_for_keys(
            expected_unique_keys.max(COMPACT_MIN_BOUNDED_KEYS),
        ) {
            Some(cap) if cap >= COMPACT_MIN_BOUNDED_SLOTS => {
                (expected_unique_keys.max(COMPACT_MIN_BOUNDED_KEYS), cap)
            }
            _ => (COMPACT_MIN_BOUNDED_KEYS, COMPACT_MIN_BOUNDED_SLOTS),
        };
        if self.slots.len() >= target_cap {
            return Ok(());
        }

        if !self.slots.is_empty() {
            self.slots = Vec::new();
            self.occupied = 0;
            self.growth_limit = 0;
            self.current_gen = 1;
            self.overflowed = false;
            reservation.sync_exact(external_bytes)?;
        }

        let mut cap = target_cap;
        loop {
            let attempt = if cap == target_cap {
                let res = self.reserve_bounded(keys, reservation, external_bytes);
                self.explicit_bounded = false;
                res
            } else {
                self.reserve_exact_bounded_cap(cap, reservation, external_bytes)
            };
            match attempt {
                Ok(()) => return Ok(()),
                Err(DataFusionError::ResourcesExhausted(_)) if cap > COMPACT_MIN_BOUNDED_SLOTS => {
                    cap = (cap / 2).max(COMPACT_MIN_BOUNDED_SLOTS);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Estimates distinct hash cardinality for `part_chunks` in `O(1)` stack
    /// memory (zero heap allocations) using a strided 256-record sample and a
    /// Good-Turing singleton estimator so high-duplication partitions stay
    /// compact while high-cardinality partitions pre-size accurately in one
    /// upfront bounded allocation.
    #[must_use]
    fn estimate_partition_unique_keys(
        part_chunks: &[(u32, CompactPartitionBlocks)],
        total_records: usize,
    ) -> usize {
        const SAMPLE_LIMIT: usize = 256;
        const SET_CAP: usize = 512;
        const SET_MASK: usize = SET_CAP - 1;

        let mut seen_hashes = [0_u64; SET_CAP];
        // 0 = empty, 1 = seen once (singleton), 2 = seen >= 2 times.
        let mut seen_state = [0_u8; SET_CAP];
        let mut zero_state = 0_u8;
        let mut sample_seen = 0_usize;
        let mut sample_unique = 0_usize;
        let mut singletons = 0_usize;

        let stride = (total_records / SAMPLE_LIMIT).max(1);
        let mut skip = 0_usize;

        'outer: for (_, part_blocks) in part_chunks {
            for block in part_blocks.blocks() {
                let block_len = block.len();
                if skip >= block_len {
                    skip -= block_len;
                    continue;
                }
                let mut idx_in_block = skip;
                while idx_in_block < block_len {
                    let rec = block[idx_in_block];
                    idx_in_block = idx_in_block.saturating_add(stride);
                    if rec.count == 0 {
                        continue;
                    }
                    sample_seen += 1;
                    if rec.hash == 0 {
                        if zero_state == 0 {
                            zero_state = 1;
                            sample_unique += 1;
                            singletons += 1;
                        } else if zero_state == 1 {
                            zero_state = 2;
                            singletons -= 1;
                        }
                    } else {
                        let mut slot = usize::try_from(rec.hash).unwrap_or(0) & SET_MASK;
                        loop {
                            let st = seen_state[slot];
                            if st == 0 {
                                seen_hashes[slot] = rec.hash;
                                seen_state[slot] = 1;
                                sample_unique += 1;
                                singletons += 1;
                                break;
                            }
                            if seen_hashes[slot] == rec.hash {
                                if st == 1 {
                                    seen_state[slot] = 2;
                                    singletons -= 1;
                                }
                                break;
                            }
                            slot = (slot + 1) & SET_MASK;
                        }
                    }
                    if sample_seen >= SAMPLE_LIMIT {
                        break 'outer;
                    }
                }
                skip = idx_in_block.saturating_sub(block_len);
            }
        }

        if sample_seen == 0 {
            return 0;
        }
        if total_records <= sample_seen || singletons == 0 {
            return sample_unique;
        }
        let remaining = total_records.saturating_sub(sample_seen);
        let est_unseen =
            (singletons as u128).saturating_mul(remaining as u128) / (sample_seen as u128);
        let est = sample_unique.saturating_add(usize::try_from(est_unseen).unwrap_or(remaining));
        est.clamp(sample_unique, total_records)
    }

    /// Resets all cumulative diagnostic counters (`ingest_table_growths`,
    /// `relocated_live_buckets`, `partition_clear_slot_writes`,
    /// `overflow_subdivisions`, and `table_allocation_bytes`) to zero without
    /// altering table storage or live buckets.
    #[cfg(test)]
    #[inline]
    pub(crate) fn reset_counters(&mut self) {
        self.ingest_table_growths = 0;
        self.relocated_live_buckets = 0;
        self.partition_clear_slot_writes = 0;
        self.overflow_subdivisions = 0;
        self.table_allocation_bytes = 0;
    }

    /// Returns a snapshot of all diagnostic and storage counters.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn counters(&self) -> CompactHashBucketTableCounters {
        CompactHashBucketTableCounters {
            ingest_table_growths: self.ingest_table_growths,
            relocated_live_buckets: self.relocated_live_buckets,
            partition_clear_slot_writes: self.partition_clear_slot_writes,
            overflow_subdivisions: self.overflow_subdivisions,
            bucket_capacity: self.bucket_capacity(),
            bucket_storage_bytes: self.bucket_storage_bytes(),
            table_allocation_bytes: self.table_allocation_bytes,
        }
    }

    /// Returns the number of mid-ingest table growths since construction or
    /// [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn ingest_table_growths(&self) -> usize {
        self.ingest_table_growths
    }

    /// Returns the number of live 32-byte buckets relocated during table
    /// growths since construction or [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn relocated_live_buckets(&self) -> usize {
        self.relocated_live_buckets
    }

    /// Returns the number of bucket slots overwritten by partition clears since
    /// construction or [`Self::reset_counters`] (`0` on normal O(1) generation
    /// clears).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn partition_clear_slot_writes(&self) -> usize {
        self.partition_clear_slot_writes
    }

    /// Returns the number of bounded-table overflow subdivisions since
    /// construction or [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn overflow_subdivisions(&self) -> usize {
        self.overflow_subdivisions
    }

    /// Returns the current power-of-two bucket slot capacity.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn bucket_capacity(&self) -> usize {
        self.slots.len()
    }

    /// Returns the current bucket slot array storage in bytes
    /// (`32 * bucket_capacity`).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn bucket_storage_bytes(&self) -> usize {
        self.slots
            .len()
            .saturating_mul(size_of::<CompactHashBucket>())
    }

    /// Returns cumulative newly allocated bucket-storage bytes since
    /// construction or [`Self::reset_counters`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn table_allocation_bytes(&self) -> usize {
        self.table_allocation_bytes
    }

    /// Returns the number of mid-merge byte-equality comparisons performed by
    /// the most recent [`Self::extract_top_k_candidates_with_ctx`] call (`0`
    /// under the unified 128-bit `Fp128` merge path).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn mid_merge_byte_eq_comparisons(&self) -> usize {
        self.mid_merge_byte_eq_comparisons
    }

    /// Returns the number of live occupied buckets in the current generation.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn occupied(&self) -> usize {
        self.occupied
    }

    /// Invokes `visit(hash, total_count)` for every live bucket
    /// (`generation == self.current_gen`) currently stored in this table.
    #[cfg(test)]
    pub(crate) fn for_each_live_bucket(&self, mut visit: impl FnMut(u64, u64)) {
        let current_gen = self.current_gen;
        for bucket in &self.slots {
            if bucket.generation == current_gen {
                visit(bucket.hash, bucket.total_count);
            }
        }
    }

    /// Returns exact heap bytes currently allocated by [`Self::slots`].
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<CompactHashBucket>())
    }

    /// Logically clears all slots in `O(1)` by advancing [`Self::current_gen`]
    /// while retaining the backing allocation for reuse across subsequent radix
    /// partitions.
    ///
    /// Only falls back to zero-filling [`Self::slots`] on `u32::MAX -> 0`
    /// generation wraparound (once per `2^32 - 1` non-empty clears).
    pub(crate) fn clear_retain_capacity(&mut self) {
        if self.occupied == 0 {
            return;
        }
        self.occupied = 0;
        self.current_gen = self.current_gen.wrapping_add(1);
        if self.current_gen == 0 {
            self.current_gen = 1;
            self.slots.fill(CompactHashBucket::default());
            #[cfg(test)]
            {
                self.partition_clear_slot_writes = self
                    .partition_clear_slot_writes
                    .saturating_add(self.slots.len());
                self.clear_full_fills = self.clear_full_fills.saturating_add(1);
            }
        }
    }

    /// Pre-sizes (if not already sized for the partition's estimated distinct
    /// cardinality) and ingests `part_chunks` into this bounded open-addressed
    /// table with zero mid-ingest reallocation or bucket relocation.
    ///
    /// When the partition's distinct hashes exceed [`Self::growth_limit`] (for
    /// example under a tight memory pool or an explicitly pinned small bounded
    /// capacity), records [`Self::overflowed`] `= true` instead of reallocating
    /// in-place so [`Self::extract_top_k_candidates_with_ctx`] automatically
    /// subdivides the partition via [`Self::fold_partition_bounded`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or
    /// [`DataFusionError::ResourcesExhausted`] if upfront bounded table
    /// admission fails.
    pub(crate) fn ingest_partition(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        reservation: &mut FusedReservation,
        external_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        self.overflowed = false;
        let total_records: usize = part_chunks.iter().map(|(_, blocks)| blocks.len).sum();
        if total_records == 0 {
            self.clear_retain_capacity();
            return Ok(());
        }
        if !self.explicit_bounded {
            let est_keys = Self::estimate_partition_unique_keys(part_chunks, total_records);
            if est_keys == 0 {
                self.clear_retain_capacity();
                return Ok(());
            }
            self.reserve_bounded_fitting_pool(est_keys, reservation, external_bytes)?;
        }
        match self.try_ingest_partition_bounded(
            part_chunks,
            CompactHashSubSplit::default(),
            cancel,
        )? {
            CompactBoundedIngestStatus::Complete { .. } => {
                self.overflowed = false;
            }
            CompactBoundedIngestStatus::Overflowed { .. } => {
                self.overflowed = true;
            }
        }
        Ok(())
    }

    /// Attempts to ingest all records in `part_chunks` matching `split` into
    /// this pre-sized bounded table without reallocating or relocating live
    /// buckets.
    ///
    /// Returns [`CompactBoundedIngestStatus::Complete`] when every matching
    /// non-zero record fits within [`Self::growth_limit`], or
    /// [`CompactBoundedIngestStatus::Overflowed`] as soon as a new distinct
    /// hash would exceed [`Self::growth_limit`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    pub(crate) fn try_ingest_partition_bounded(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        split: CompactHashSubSplit,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<CompactBoundedIngestStatus> {
        if split.depth == 0 {
            self.ingest_bounded_impl::<false>(part_chunks, split, cancel)
        } else {
            self.ingest_bounded_impl::<true>(part_chunks, split, cancel)
        }
    }

    /// Const-specialized inner loop for [`Self::try_ingest_partition_bounded`]
    /// so the common `split.depth == 0` path incurs zero route-hash mixing
    /// overhead.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
    fn ingest_bounded_impl<const FILTERED: bool>(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        split: CompactHashSubSplit,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<CompactBoundedIngestStatus> {
        /// Lookahead distance (in compact hash records) for software-pipelined
        /// L3/DRAM bucket prefetching during bounded partition ingest.
        const INGEST_PREFETCH_DIST: usize = 8;

        self.clear_retain_capacity();
        let current_gen = self.current_gen;
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);

        if self.slots.is_empty() || self.growth_limit == 0 {
            for (_, part_blocks) in part_chunks {
                for block in part_blocks.blocks() {
                    for chunk in block.chunks(poll_chunk) {
                        if cancel.is_some_and(CancellationToken::is_cancelled) {
                            return Err(DataFusionError::Execution("query cancelled".to_owned()));
                        }
                        for &rec in chunk {
                            if rec.count == 0 {
                                continue;
                            }
                            if FILTERED && !split.matches(rec.hash) {
                                continue;
                            }
                            return Ok(CompactBoundedIngestStatus::Overflowed {
                                folded_records: 0,
                                occupied: 0,
                            });
                        }
                    }
                }
            }
            return Ok(CompactBoundedIngestStatus::Complete { folded_records: 0 });
        }

        let slots = self.slots.as_mut_slice();
        let mask = slots.len() - 1;
        let growth_limit = self.growth_limit;
        let mut occupied = 0_usize;
        let mut folded_records = 0_usize;

        for &(worker_idx, ref part_blocks) in part_chunks {
            let (first_worker_u16, init_contrib_count) = match u16::try_from(worker_idx) {
                Ok(w16) => (w16, 1_u16),
                Err(_) => (0, 2_u16),
            };
            for block in part_blocks.blocks() {
                for chunk in block.chunks(poll_chunk) {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        self.occupied = occupied;
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let chunk_len = chunk.len();
                    for i in 0..chunk_len {
                        let pf_i = i + INGEST_PREFETCH_DIST;
                        if pf_i < chunk_len {
                            let pf_idx = usize::try_from(chunk[pf_i].hash).unwrap_or(0) & mask;
                            prefetch_slice_element(slots, pf_idx);
                        }
                        let rec = chunk[i];
                        if rec.count == 0 {
                            continue;
                        }
                        if FILTERED && !split.matches(rec.hash) {
                            continue;
                        }
                        let mut idx = usize::try_from(rec.hash).unwrap_or(0) & mask;
                        loop {
                            let slot = &mut slots[idx];
                            if slot.generation != current_gen {
                                if occupied >= growth_limit {
                                    self.occupied = occupied;
                                    return Ok(CompactBoundedIngestStatus::Overflowed {
                                        folded_records,
                                        occupied,
                                    });
                                }
                                slot.generation = current_gen;
                                slot.hash = rec.hash;
                                slot.total_count = rec.count;
                                slot.first_dict_slot = rec.dict_slot;
                                slot.first_code = rec.code;
                                slot.first_worker_idx = first_worker_u16;
                                slot.contrib_count = init_contrib_count;
                                occupied = occupied.saturating_add(1);
                                break;
                            }
                            if slot.hash == rec.hash {
                                slot.total_count = slot.total_count.saturating_add(rec.count);
                                if slot.contrib_count == 1 {
                                    let diff = (u32::from(slot.first_worker_idx) ^ worker_idx)
                                        | (slot.first_dict_slot ^ rec.dict_slot)
                                        | (slot.first_code ^ rec.code);
                                    if diff != 0 {
                                        slot.contrib_count = 2;
                                    }
                                }
                                break;
                            }
                            idx = (idx + 1) & mask;
                        }
                        folded_records = folded_records.saturating_add(1);
                    }
                }
            }
        }
        self.occupied = occupied;
        Ok(CompactBoundedIngestStatus::Complete { folded_records })
    }

    /// Folds `part_chunks` into this pre-sized bounded table, automatically
    /// subdividing the hash space on overflow instead of reallocating or
    /// relocating live buckets in-place.
    ///
    /// For every leaf sub-partition that fits within [`Self::growth_limit`],
    /// invokes `on_leaf(self, split)` while that leaf's exact aggregated
    /// buckets are live in `self`. Every distinct hash in `part_chunks` belongs
    /// to exactly one leaf sub-partition, preserving exact aggregate counts and
    /// sums across all leaves.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] if the table has zero bounded
    /// capacity or subdivision depth is exhausted, or propagates any error
    /// returned by `on_leaf`.
    pub(crate) fn fold_partition_bounded<F>(
        &mut self,
        part_chunks: &[(u32, CompactPartitionBlocks)],
        cancel: Option<&CancellationToken>,
        mut on_leaf: F,
    ) -> DataFusionResult<()>
    where
        F: FnMut(&mut Self, CompactHashSubSplit) -> DataFusionResult<()>,
    {
        if self.slots.is_empty() || self.growth_limit == 0 {
            return Err(DataFusionError::ResourcesExhausted(
                "CompactHashBucketTable::fold_partition_bounded requires non-zero bounded capacity"
                    .to_owned(),
            ));
        }
        self.overflowed = false;
        // Binary DFS over at most 63 route bits requires at most 64 stack
        // entries, avoiding any heap allocation during overflow subdivision.
        let mut stack = [CompactHashSubSplit::default(); 65];
        let mut top = 1_usize;
        while top > 0 {
            top -= 1;
            let split = stack[top];
            match self.try_ingest_partition_bounded(part_chunks, split, cancel)? {
                CompactBoundedIngestStatus::Complete { .. } => {
                    on_leaf(self, split)?;
                }
                CompactBoundedIngestStatus::Overflowed { .. } => {
                    #[cfg(test)]
                    {
                        self.overflow_subdivisions = self.overflow_subdivisions.saturating_add(1);
                    }
                    let [left, right] = split.split_children().ok_or_else(|| {
                        DataFusionError::ResourcesExhausted(
                            "CompactHashBucketTable overflow subdivision depth exhausted"
                                .to_owned(),
                        )
                    })?;
                    stack[top] = right;
                    top += 1;
                    stack[top] = left;
                    top += 1;
                }
            }
        }
        Ok(())
    }

    /// Extracts lightweight unrendered [`CompactTopKCandidate`] representatives
    /// for this partition's count-descending Top-`K` without resolving owned
    /// output string payloads per partition.
    ///
    /// Candidates strictly below the partition's `K`-th count or below the
    /// shared [`CompactGlobalCountFloor`] are eliminated with zero string
    /// decoding. Exact multi-source counts are unified via 128-bit
    /// fingerprints (`Fp128`) without resolving front-coded string bytes.
    /// Candidates tied at the partition's `K`-th count boundary are retained
    /// as lightweight 24-byte representatives up to `max(2 * K, 64)` (`O(K)`);
    /// if a partition's tie tail reaches `max(2 * K, 64)` or exceeds the
    /// memory pool, bounded `O(log K)` local lexical tie compaction runs via a
    /// governed worst-first binary heap without emitting owned output payloads.
    ///
    /// On any error (memory refusal, cancellation, or lookup failure), all
    /// retained scratch reservations are released before returning so
    /// `pool.reserved()` settles cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] if candidate scratch or output
    /// storage exceeds `ctx.pool`, or [`DataFusionError::Internal`] /
    /// [`DataFusionError::External`] if dictionary lookup fails.
    pub(crate) fn extract_top_k_candidates_with_ctx(
        &mut self,
        ctx: CompactCandidateExtractCtx<'_>,
    ) -> DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)> {
        let res = self.extract_top_k_candidates_inner(ctx);
        if res.is_err() {
            self.resolve_scratch.release();
        }
        res
    }

    /// Inner implementation of [`Self::extract_top_k_candidates_with_ctx`]
    /// whose errors trigger scratch cleanup in the outer wrapper.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-pool refusal, or dictionary lookup
    /// errors.
    fn extract_top_k_candidates_inner(
        &mut self,
        mut ctx: CompactCandidateExtractCtx<'_>,
    ) -> DataFusionResult<(Vec<CompactTopKCandidate>, FusedReservation)> {
        #[cfg(test)]
        {
            self.resolve_slot_scans = 0;
            self.resolve_rounds = 0;
            self.mid_merge_byte_eq_comparisons = 0;
        }
        let mut cands_res =
            FusedReservation::new("FusedDictGroupExec[compact_candidates]", ctx.pool);
        let limit = ctx.spec.limit;
        if limit == 0 || (!self.overflowed && self.occupied == 0) {
            return Ok((Vec::new(), cands_res));
        }
        let (key_descending, _) = ctx.spec.key_tie_break.unwrap_or((false, false));
        let effective_limit = if self.overflowed {
            limit
        } else {
            limit.min(self.occupied)
        };
        let above_cap = effective_limit.saturating_add(1);
        let above_bytes = above_cap.saturating_mul(size_of::<ReverseCountCandidate>());
        cands_res.sync_exact(above_bytes)?;
        let mut above_buf: Vec<ReverseCountCandidate> = Vec::new();
        above_buf.try_reserve_exact(above_cap).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "CompactTopKCandidate heap allocation failed: {e}"
            ))
        })?;
        let mut cand_state = CandidateCountState {
            above: BinaryHeap::from(above_buf),
            tied: Vec::new(),
            above_bytes,
            floor_count: 0,
            have_full_k: false,
            limit,
            key_descending,
            global_floor: ctx.global_floor,
            reservation: &mut cands_res,
        };

        if self.overflowed {
            self.overflowed = false;
            let part_chunks = ctx.part_chunks;
            let cancel = ctx.cancel;
            let mut leaf_ctx = CompactCandidateExtractCtx {
                part_chunks,
                workers: ctx.workers,
                spec: ctx.spec,
                global_floor: ctx.global_floor,
                cancel,
                pool: ctx.pool,
                exec_ctx: ctx.exec_ctx.take(),
                #[cfg(test)]
                render_metrics: ctx.render_metrics,
            };
            self.fold_partition_bounded(part_chunks, cancel, |leaf_table, _split| {
                if leaf_table.occupied == 0 {
                    return Ok(());
                }
                leaf_table
                    .extract_current_generation_into_candidates(&mut leaf_ctx, &mut cand_state)
            })?;
        } else {
            self.extract_current_generation_into_candidates(&mut ctx, &mut cand_state)?;
        }

        let candidates = cand_state.into_candidates(
            #[cfg(test)]
            ctx.render_metrics,
        )?;
        cands_res.sync_exact(compact_candidates_allocated_bytes(&candidates))?;
        Ok((candidates, cands_res))
    }

    /// Extracts count-Top-K [`CompactTopKCandidate`]s from the live buckets of
    /// the current generation into `cand_state`, pruning buckets strictly below
    /// `cand_state.effective_floor()` with zero string decoding.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory-pool refusal, or dictionary lookup
    /// errors.
    fn extract_current_generation_into_candidates(
        &mut self,
        ctx: &mut CompactCandidateExtractCtx<'_>,
        cand_state: &mut CandidateCountState<'_>,
    ) -> DataFusionResult<()> {
        let part_chunks = ctx.part_chunks;
        let workers = ctx.workers;
        let cancel = ctx.cancel;
        let pool = ctx.pool;
        let limit = cand_state.limit;
        self.resolve_scratch.prepare_for_pool(pool)?;

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut batch_size = limit.max(16).saturating_mul(2).min(self.occupied);
        let cand_heap_cap = batch_size.saturating_add(1);
        self.resolve_scratch
            .ensure_round1_capacity(cand_heap_cap, batch_size)?;

        #[cfg(test)]
        {
            self.resolve_slot_scans = self.resolve_slot_scans.saturating_add(1);
        }
        let current_gen = self.current_gen;
        let round1_min_floor = cand_state.effective_floor();
        let mut max_remaining_unresolved = 0_u64;
        let mut heap_floor = 0_u64;
        let mut heap_full = false;
        for (slot_idx, bucket) in self.slots.iter().enumerate() {
            if (slot_idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if bucket.generation != current_gen {
                continue;
            }
            let cnt = bucket.total_count;
            if cnt < round1_min_floor {
                #[cfg(test)]
                if let Some(m) = ctx.render_metrics {
                    m.globally_eliminated_candidates
                        .fetch_add(1, AtomicOrdering::Relaxed);
                }
                continue;
            }
            if !heap_full {
                self.resolve_scratch.cand_heap.push(std::cmp::Reverse((
                    cnt,
                    bucket.hash,
                    slot_idx,
                )));
                if self.resolve_scratch.cand_heap.len() == batch_size {
                    heap_full = true;
                    heap_floor = self.resolve_scratch.cand_heap.peek().map_or(0, |r| r.0.0);
                }
            } else if cnt <= heap_floor {
                if cnt > max_remaining_unresolved {
                    max_remaining_unresolved = cnt;
                }
            } else {
                if let Some(std::cmp::Reverse((evicted_cnt, _, _))) =
                    self.resolve_scratch.cand_heap.pop()
                    && evicted_cnt > max_remaining_unresolved
                {
                    max_remaining_unresolved = evicted_cnt;
                }
                self.resolve_scratch.cand_heap.push(std::cmp::Reverse((
                    cnt,
                    bucket.hash,
                    slot_idx,
                )));
                heap_floor = self.resolve_scratch.cand_heap.peek().map_or(0, |r| r.0.0);
            }
        }

        if !self.resolve_scratch.cand_heap.is_empty() {
            self.resolve_scratch.batch.clear();
            self.resolve_scratch.batch.extend(
                self.resolve_scratch
                    .cand_heap
                    .drain()
                    .map(|std::cmp::Reverse(entry)| entry),
            );
            self.resolve_scratch
                .batch
                .sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

            let base_bytes = self.resolve_scratch.base_allocated_bytes();
            let input = CompactResolveSliceInput {
                slots: &self.slots,
                part_chunks,
                workers,
                cancel,
            };
            let proved_done = {
                let scratch = &mut self.resolve_scratch;
                let scratch_res = scratch.reservation.as_mut().ok_or_else(|| {
                    DataFusionError::Internal("missing compact resolve scratch reservation".into())
                })?;
                let mut multi = CompactMultiSourceScratch {
                    multi_map: &mut scratch.multi_map,
                    multi_contribs: &mut scratch.multi_contribs,
                    multi_contrib_cap_bytes: &mut scratch.multi_contrib_cap_bytes,
                    block_buf: &mut scratch.block_buf,
                    exec_ctx: ctx.exec_ctx.as_deref_mut(),
                    base_scratch_bytes: base_bytes,
                    scratch_res,
                };
                Self::extract_candidate_slice(
                    &input,
                    &scratch.batch,
                    &mut multi,
                    cand_state,
                    #[cfg(test)]
                    ctx.render_metrics,
                )?
            };
            #[cfg(test)]
            {
                self.resolve_rounds = self.resolve_rounds.saturating_add(1);
            }

            let floor_after_round1 = cand_state.effective_floor();
            let done_after_round1 = proved_done
                || max_remaining_unresolved == 0
                || max_remaining_unresolved < floor_after_round1;

            if !done_after_round1 {
                let boundary_count = self
                    .resolve_scratch
                    .batch
                    .iter()
                    .filter(|&&(cnt, _, _)| cnt == max_remaining_unresolved)
                    .count();
                if boundary_count > 0 {
                    self.resolve_scratch
                        .ensure_boundary_hashes_capacity(boundary_count)?;
                    let scratch = &mut self.resolve_scratch;
                    for &(cnt, hash, _) in &scratch.batch {
                        if cnt == max_remaining_unresolved {
                            scratch.round1_boundary_hashes.insert(hash);
                        }
                    }
                }

                #[cfg(test)]
                {
                    self.resolve_slot_scans = self.resolve_slot_scans.saturating_add(1);
                }
                for (slot_idx, bucket) in self.slots.iter().enumerate() {
                    if (slot_idx & RADIX_CANCEL_POLL_MASK) == 0
                        && cancel.is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if bucket.generation != current_gen {
                        continue;
                    }
                    let cnt = bucket.total_count;
                    if cnt < floor_after_round1 || cnt > max_remaining_unresolved {
                        continue;
                    }
                    if cnt == max_remaining_unresolved
                        && self
                            .resolve_scratch
                            .round1_boundary_hashes
                            .contains(&bucket.hash)
                    {
                        continue;
                    }
                    self.resolve_scratch
                        .push_remaining((cnt, bucket.hash, slot_idx))?;
                }
                self.resolve_scratch
                    .remaining
                    .sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

                let base_bytes = self.resolve_scratch.base_allocated_bytes();
                let total_remaining = self.resolve_scratch.remaining.len();
                let mut cursor = 0_usize;
                while cursor < total_remaining {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    if self.resolve_scratch.remaining[cursor].0 < cand_state.effective_floor() {
                        break;
                    }
                    batch_size = batch_size.saturating_mul(2).min(total_remaining - cursor);
                    let end = cursor.saturating_add(batch_size).min(total_remaining);
                    let proved = {
                        let scratch = &mut self.resolve_scratch;
                        let scratch_res = scratch.reservation.as_mut().ok_or_else(|| {
                            DataFusionError::Internal(
                                "missing compact resolve scratch reservation".into(),
                            )
                        })?;
                        let mut multi = CompactMultiSourceScratch {
                            multi_map: &mut scratch.multi_map,
                            multi_contribs: &mut scratch.multi_contribs,
                            multi_contrib_cap_bytes: &mut scratch.multi_contrib_cap_bytes,
                            block_buf: &mut scratch.block_buf,
                            exec_ctx: ctx.exec_ctx.as_deref_mut(),
                            base_scratch_bytes: base_bytes,
                            scratch_res,
                        };
                        Self::extract_candidate_slice(
                            &input,
                            &scratch.remaining[cursor..end],
                            &mut multi,
                            cand_state,
                            #[cfg(test)]
                            ctx.render_metrics,
                        )?
                    };
                    #[cfg(test)]
                    {
                        self.resolve_rounds = self.resolve_rounds.saturating_add(1);
                    }
                    if proved {
                        break;
                    }
                    cursor = end;
                }
            }
        }
        Ok(())
    }

    /// Processes one descending slice of `(total_count, hash, slot_idx)`
    /// buckets into lightweight [`CompactTopKCandidate`]s via Phase A (inline
    /// single-source provenance with zero rescan and zero string decoding) and
    /// Phase B (single pass over `part_chunks` with unified 128-bit `Fp128`
    /// disambiguation and zero owned string payload allocation).
    ///
    /// Returns `Ok(true)` when early floor pruning proves no lower-count
    /// bucket can enter the Top-K.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation,
    /// [`DataFusionError::ResourcesExhausted`] if scratch or candidate storage
    /// exceeds the memory pool, or [`DataFusionError::Internal`] if dictionary
    /// lookup fails.
    fn extract_candidate_slice(
        input: &CompactResolveSliceInput<'_>,
        candidates: &[(u64, u64, usize)],
        multi: &mut CompactMultiSourceScratch<'_>,
        cand_state: &mut CandidateCountState<'_>,
        #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
    ) -> DataFusionResult<bool> {
        let slots = input.slots;
        let part_chunks = input.part_chunks;
        let workers = input.workers;
        let cancel = input.cancel;
        let multi_map = &mut *multi.multi_map;
        let multi_contribs = &mut *multi.multi_contribs;
        let multi_contrib_cap_bytes = &mut *multi.multi_contrib_cap_bytes;
        let block_buf = &mut *multi.block_buf;
        let mut exec_ctx = multi.exec_ctx.as_deref_mut();
        let base_scratch_bytes = multi.base_scratch_bytes;
        let scratch_res = &mut *multi.scratch_res;
        let poll_chunk = RADIX_CANCEL_POLL_MASK.saturating_add(1);

        let phase_a_other_bytes = base_scratch_bytes
            .saturating_add(estimate_compact_hash_table_bytes(
                multi_map.capacity(),
                size_of::<(u64, usize)>(),
            ))
            .saturating_add(
                multi_contribs
                    .capacity()
                    .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
            )
            .saturating_add(*multi_contrib_cap_bytes);

        // Phase A: leading single-source (`contrib_count == 1`) buckets emit
        // lightweight representatives directly with ZERO rescan and ZERO string
        // resolution.
        let mut proved_done = false;
        let mut next_idx = 0_usize;
        while next_idx < candidates.len() {
            let (bucket_total_count, _, slot_idx) = candidates[next_idx];
            if bucket_total_count < cand_state.effective_floor() {
                proved_done = true;
                break;
            }
            let bucket = &slots[slot_idx];
            if bucket.contrib_count != 1 {
                break;
            }
            let cand = CompactTopKCandidate {
                count: bucket.total_count,
                worker_idx: u32::from(bucket.first_worker_idx),
                dict_slot: bucket.first_dict_slot,
                code: bucket.first_code,
            };
            let mut pressure = CandidatePressureCtx {
                workers,
                block_buf,
                exec_ctx: exec_ctx.as_deref_mut(),
                scratch_res,
                scratch_other_bytes: phase_a_other_bytes,
                #[cfg(test)]
                render_metrics,
            };
            cand_state.push_candidate(cand, &mut pressure)?;
            next_idx += 1;
        }

        if proved_done || next_idx >= candidates.len() {
            return Ok(proved_done);
        }

        // Phase B: collect multi-source contributions for remaining buckets at
        // or above the current floor.
        let cur_threshold = cand_state.effective_floor();
        let mut multi_count = 0_usize;
        let mut single_multi_hash = 0_u64;
        for &(bucket_total_count, bucket_hash, slot_idx) in &candidates[next_idx..] {
            if bucket_total_count < cur_threshold {
                break;
            }
            if slots[slot_idx].contrib_count > 1 {
                single_multi_hash = bucket_hash;
                multi_count += 1;
            }
        }

        if multi_count > 0 {
            multi_map.clear();
            for v in multi_contribs.iter_mut() {
                v.clear();
            }

            if multi_count > 1 && multi_map.capacity() < multi_count {
                let target_cap = multi_count.max(16).next_power_of_two();
                let add_peak =
                    estimate_compact_hash_table_bytes(target_cap, size_of::<(u64, usize)>());
                let cur_total = base_scratch_bytes
                    .saturating_add(block_buf.capacity())
                    .saturating_add(estimate_compact_hash_table_bytes(
                        multi_map.capacity(),
                        size_of::<(u64, usize)>(),
                    ))
                    .saturating_add(
                        multi_contribs
                            .capacity()
                            .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
                    )
                    .saturating_add(*multi_contrib_cap_bytes);
                scratch_res.sync_exact(cur_total.saturating_add(add_peak))?;
                multi_map.reserve(target_cap);
            }
            if multi_contribs.len() < multi_count {
                if multi_contribs.capacity() < multi_count {
                    let add_peak =
                        multi_count.saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>());
                    let cur_total = base_scratch_bytes
                        .saturating_add(block_buf.capacity())
                        .saturating_add(estimate_compact_hash_table_bytes(
                            multi_map.capacity(),
                            size_of::<(u64, usize)>(),
                        ))
                        .saturating_add(
                            multi_contribs
                                .capacity()
                                .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
                        )
                        .saturating_add(*multi_contrib_cap_bytes);
                    scratch_res.sync_exact(cur_total.saturating_add(add_peak))?;
                    multi_contribs
                        .try_reserve_exact(multi_count - multi_contribs.len())
                        .map_err(|e| {
                            DataFusionError::ResourcesExhausted(format!(
                                "compact multi-contrib spine allocation failed: {e}"
                            ))
                        })?;
                }
                multi_contribs.resize_with(multi_count, Vec::new);
            }

            let multi_fixed_bytes = base_scratch_bytes
                .saturating_add(block_buf.capacity())
                .saturating_add(estimate_compact_hash_table_bytes(
                    multi_map.capacity(),
                    size_of::<(u64, usize)>(),
                ))
                .saturating_add(
                    multi_contribs
                        .capacity()
                        .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
                );
            scratch_res.sync_exact(multi_fixed_bytes.saturating_add(*multi_contrib_cap_bytes))?;

            let mut bloom = [0_u64; 4];
            if multi_count > 1 {
                let mut m_idx = 0_usize;
                for &(bucket_total_count, bucket_hash, slot_idx) in &candidates[next_idx..] {
                    if bucket_total_count < cur_threshold {
                        break;
                    }
                    if slots[slot_idx].contrib_count > 1 {
                        multi_map.insert(bucket_hash, m_idx);
                        let bit1 = usize::try_from(bucket_hash & 255).unwrap_or(0);
                        let bit2 = usize::try_from((bucket_hash >> 16) & 255).unwrap_or(0);
                        bloom[bit1 >> 6] |= 1_u64 << (bit1 & 63);
                        bloom[bit2 >> 6] |= 1_u64 << (bit2 & 63);
                        m_idx += 1;
                    }
                }
            }

            if multi_count == 1 {
                let slot_vec = &mut multi_contribs[0];
                for &(worker_idx, ref part_blocks) in part_chunks {
                    for block in part_blocks.blocks() {
                        for chunk in block.chunks(poll_chunk) {
                            if cancel.is_some_and(CancellationToken::is_cancelled) {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            for &rec in chunk {
                                if rec.hash != single_multi_hash {
                                    continue;
                                }
                                if slot_vec.len() == slot_vec.capacity() {
                                    let old_cap = slot_vec.capacity();
                                    let new_cap = if old_cap == 0 {
                                        4
                                    } else {
                                        old_cap.saturating_mul(2)
                                    };
                                    let peak_add =
                                        new_cap.saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                    scratch_res.sync_exact(
                                        multi_fixed_bytes
                                            .saturating_add(*multi_contrib_cap_bytes)
                                            .saturating_add(peak_add),
                                    )?;
                                    slot_vec.try_reserve_exact(new_cap - old_cap).map_err(|e| {
                                        DataFusionError::ResourcesExhausted(format!(
                                            "compact contribution list allocation failed: {e}"
                                        ))
                                    })?;
                                    let delta_bytes = slot_vec
                                        .capacity()
                                        .saturating_sub(old_cap)
                                        .saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                    *multi_contrib_cap_bytes =
                                        multi_contrib_cap_bytes.saturating_add(delta_bytes);
                                    scratch_res.sync_exact(
                                        multi_fixed_bytes.saturating_add(*multi_contrib_cap_bytes),
                                    )?;
                                }
                                slot_vec.push((worker_idx, rec.dict_slot, rec.code, rec.count));
                            }
                        }
                    }
                }
            } else {
                for &(worker_idx, ref part_blocks) in part_chunks {
                    for block in part_blocks.blocks() {
                        for chunk in block.chunks(poll_chunk) {
                            if cancel.is_some_and(CancellationToken::is_cancelled) {
                                return Err(DataFusionError::Execution(
                                    "query cancelled".to_owned(),
                                ));
                            }
                            for &rec in chunk {
                                let bit1 = usize::try_from(rec.hash & 255).unwrap_or(0);
                                let bit2 = usize::try_from((rec.hash >> 16) & 255).unwrap_or(0);
                                if (bloom[bit1 >> 6] & (1_u64 << (bit1 & 63))) == 0
                                    || (bloom[bit2 >> 6] & (1_u64 << (bit2 & 63))) == 0
                                {
                                    continue;
                                }
                                if let Some(&target_idx) = multi_map.get(&rec.hash) {
                                    let slot_vec = &mut multi_contribs[target_idx];
                                    if slot_vec.len() == slot_vec.capacity() {
                                        let old_cap = slot_vec.capacity();
                                        let new_cap = if old_cap == 0 {
                                            4
                                        } else {
                                            old_cap.saturating_mul(2)
                                        };
                                        let peak_add =
                                            new_cap
                                                .saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                        scratch_res.sync_exact(
                                            multi_fixed_bytes
                                                .saturating_add(*multi_contrib_cap_bytes)
                                                .saturating_add(peak_add),
                                        )?;
                                        slot_vec.try_reserve_exact(new_cap - old_cap).map_err(
                                            |e| {
                                                DataFusionError::ResourcesExhausted(format!(
                                                    "compact contribution list allocation failed: {e}"
                                                ))
                                            },
                                        )?;
                                        let delta_bytes = slot_vec
                                            .capacity()
                                            .saturating_sub(old_cap)
                                            .saturating_mul(size_of::<(u32, u32, u32, u64)>());
                                        *multi_contrib_cap_bytes =
                                            multi_contrib_cap_bytes.saturating_add(delta_bytes);
                                        scratch_res.sync_exact(
                                            multi_fixed_bytes
                                                .saturating_add(*multi_contrib_cap_bytes),
                                        )?;
                                    }
                                    slot_vec.push((worker_idx, rec.dict_slot, rec.code, rec.count));
                                }
                            }
                        }
                    }
                }
            }
        }

        let current_scratch_bytes = base_scratch_bytes
            .saturating_add(estimate_compact_hash_table_bytes(
                multi_map.capacity(),
                size_of::<(u64, usize)>(),
            ))
            .saturating_add(
                multi_contribs
                    .capacity()
                    .saturating_mul(size_of::<Vec<(u32, u32, u32, u64)>>()),
            )
            .saturating_add(*multi_contrib_cap_bytes);

        for &(bucket_total_count, bucket_hash, slot_idx) in &candidates[next_idx..] {
            if bucket_total_count < cand_state.effective_floor() {
                proved_done = true;
                break;
            }
            let bucket = &slots[slot_idx];
            if bucket.contrib_count == 1 {
                let mut pressure = CandidatePressureCtx {
                    workers,
                    block_buf,
                    exec_ctx: exec_ctx.as_deref_mut(),
                    scratch_res,
                    scratch_other_bytes: current_scratch_bytes,
                    #[cfg(test)]
                    render_metrics,
                };
                cand_state.push_candidate(
                    CompactTopKCandidate {
                        count: bucket.total_count,
                        worker_idx: u32::from(bucket.first_worker_idx),
                        dict_slot: bucket.first_dict_slot,
                        code: bucket.first_code,
                    },
                    &mut pressure,
                )?;
                continue;
            }
            let target_idx = if multi_count == 1 {
                0
            } else {
                multi_map[&bucket_hash]
            };
            let contribs = &multi_contribs[target_idx];
            if contribs.len() == 1 {
                let (w_idx, dict_slot, code, cnt) = contribs[0];
                let mut pressure = CandidatePressureCtx {
                    workers,
                    block_buf,
                    exec_ctx: exec_ctx.as_deref_mut(),
                    scratch_res,
                    scratch_other_bytes: current_scratch_bytes,
                    #[cfg(test)]
                    render_metrics,
                };
                cand_state.push_candidate(
                    CompactTopKCandidate {
                        count: cnt,
                        worker_idx: w_idx,
                        dict_slot,
                        code,
                    },
                    &mut pressure,
                )?;
            } else {
                let fp128_of = |w_idx: u32,
                                dict_slot: u32,
                                code: u32|
                 -> DataFusionResult<([u64; 2], bool)> {
                    if dict_slot == COMPACT_FALLBACK_DICT_SLOT {
                        let mut inline_buf = [0_u8; INLINE_STR_MAX];
                        let mut unused_block = Vec::new();
                        let bytes = workers[w_idx as usize].resolve_bytes_into(
                            dict_slot,
                            code,
                            &mut inline_buf,
                            &mut unused_block,
                            None,
                            &mut |_| Ok(()),
                        )?;
                        return Ok((crate::oracle::vortex_scan::fp128_bytes(bytes), false));
                    }
                    let dict = workers[w_idx as usize]
                        .registry
                        .dicts()
                        .get(dict_slot as usize)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "compact dict_slot {dict_slot} out of bounds for len={}",
                                workers[w_idx as usize].registry.dicts().len()
                            ))
                        })?;
                    match dict {
                        DictValuesSlice::FrontCodedFingerprints(entry) => {
                            let fp = entry.table.fp128(code).ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "compact front-coded fingerprint ({dict_slot}, {code}) is NULL or OOB"
                                ))
                            })?;
                            Ok((fp, true))
                        }
                        DictValuesSlice::Flat(_) | DictValuesSlice::VarBinView { .. } => {
                            let bytes = dict.get_opt_bytes(code)?.ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "compact dict record ({dict_slot}, {code}) resolved to NULL"
                                ))
                            })?;
                            Ok((crate::oracle::vortex_scan::fp128_bytes(bytes), false))
                        }
                    }
                };

                let (first_w, first_slot, first_code, first_cnt) = contribs[0];
                let (first_fp, mut rep_is_fp) = fp128_of(first_w, first_slot, first_code)?;
                let mut rep = (first_w, first_slot, first_code);
                let mut all_same_fp128 = true;
                let mut summed_cnt = first_cnt;
                for &(w_idx, dict_slot, code, cnt) in &contribs[1..] {
                    let (fp, is_fp) = fp128_of(w_idx, dict_slot, code)?;
                    if fp != first_fp {
                        all_same_fp128 = false;
                        break;
                    }
                    if rep_is_fp && !is_fp {
                        rep = (w_idx, dict_slot, code);
                        rep_is_fp = false;
                    }
                    summed_cnt = summed_cnt.saturating_add(cnt);
                }

                if all_same_fp128 {
                    if summed_cnt >= cand_state.effective_floor() {
                        let mut pressure = CandidatePressureCtx {
                            workers,
                            block_buf,
                            exec_ctx: exec_ctx.as_deref_mut(),
                            scratch_res,
                            scratch_other_bytes: current_scratch_bytes,
                            #[cfg(test)]
                            render_metrics,
                        };
                        cand_state.push_candidate(
                            CompactTopKCandidate {
                                count: summed_cnt,
                                worker_idx: rep.0,
                                dict_slot: rep.1,
                                code: rep.2,
                            },
                            &mut pressure,
                        )?;
                    }
                } else {
                    let fp_map_bytes = estimate_compact_hash_table_bytes(
                        contribs.len(),
                        size_of::<([u64; 2], (u32, u32, u32, u64, bool))>(),
                    );
                    scratch_res.sync_exact(
                        current_scratch_bytes
                            .saturating_add(block_buf.capacity())
                            .saturating_add(fp_map_bytes),
                    )?;
                    let mut fp_groups: HashMap<[u64; 2], (u32, u32, u32, u64, bool)> =
                        HashMap::with_capacity(contribs.len());
                    for &(w_idx, dict_slot, code, cnt) in contribs {
                        let (fp, is_fp) = fp128_of(w_idx, dict_slot, code)?;
                        fp_groups
                            .entry(fp)
                            .and_modify(|e| {
                                e.3 = e.3.saturating_add(cnt);
                                if e.4 && !is_fp {
                                    e.0 = w_idx;
                                    e.1 = dict_slot;
                                    e.2 = code;
                                    e.4 = false;
                                }
                            })
                            .or_insert((w_idx, dict_slot, code, cnt, is_fp));
                    }
                    let fp_scratch_bytes = current_scratch_bytes.saturating_add(fp_map_bytes);
                    for (_, (rep_w, rep_slot, rep_code, exact_cnt, _)) in fp_groups {
                        if exact_cnt < cand_state.effective_floor() {
                            continue;
                        }
                        let mut pressure = CandidatePressureCtx {
                            workers,
                            block_buf,
                            exec_ctx: exec_ctx.as_deref_mut(),
                            scratch_res,
                            scratch_other_bytes: fp_scratch_bytes,
                            #[cfg(test)]
                            render_metrics,
                        };
                        cand_state.push_candidate(
                            CompactTopKCandidate {
                                count: exact_cnt,
                                worker_idx: rep_w,
                                dict_slot: rep_slot,
                                code: rep_code,
                            },
                            &mut pressure,
                        )?;
                    }
                    scratch_res
                        .sync_exact(current_scratch_bytes.saturating_add(block_buf.capacity()))?;
                }
            }
        }

        Ok(proved_done)
    }
}

/// Borrowed execution context for
/// [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`].
pub(crate) struct CompactCandidateExtractCtx<'a> {
    /// Worker-partitioned compact record blocks for one owner radix partition.
    pub(crate) part_chunks: &'a [(u32, CompactPartitionBlocks)],
    /// Per-worker dictionary/fallback registries.
    pub(crate) workers: &'a [CompactWorkerRegistry],
    /// Validated count-descending Top-K specification.
    pub(crate) spec: DictTopKSpec,
    /// Optional shared global `K`-th count lower bound across radix partitions.
    pub(crate) global_floor: Option<&'a CompactGlobalCountFloor>,
    /// Optional cooperative cancellation token.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Query memory pool.
    pub(crate) pool: &'a Arc<dyn MemoryPool>,
    /// Optional caller-owned Vortex execution context.
    pub(crate) exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Optional test-only render and tie-decoding metrics.
    #[cfg(test)]
    pub(crate) render_metrics: Option<&'a CompactTopKRenderMetrics>,
}

/// Borrowed resources used only when [`CandidateCountState::push_tied`] must
/// compact an oversized partition tie tail under memory-pool pressure.
struct CandidatePressureCtx<'a> {
    /// Per-worker dictionary/fallback registries.
    workers: &'a [CompactWorkerRegistry],
    /// Reusable governed byte buffer for single-block front-coded decoding.
    block_buf: &'a mut Vec<u8>,
    /// Optional Vortex execution context.
    exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Scratch reservation covering `block_buf`.
    scratch_res: &'a mut FusedReservation,
    /// Fixed byte total of non-`block_buf` scratch containers.
    scratch_other_bytes: usize,
    /// Optional test-only render and tie-decoding metrics.
    #[cfg(test)]
    render_metrics: Option<&'a CompactTopKRenderMetrics>,
}

/// Bounded worst-first heap entry pairing owned tie-break key bytes with its
/// lightweight [`CompactTopKCandidate`] during memory-pressure local tie
/// compaction.
struct CompactTieHeapEntry {
    /// Owned key bytes used strictly for `O(log K)` lexical tie comparison.
    key_bytes: Vec<u8>,
    /// Underlying lightweight candidate representative.
    candidate: CompactTopKCandidate,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
}

impl CompactTieHeapEntry {
    /// Orders entries so the **worst** retained tie candidate compares greatest
    /// and sits at `BinaryHeap::peek`.
    #[inline]
    fn cmp_worst_first(&self, other: &Self) -> Ordering {
        if self.key_descending {
            other.key_bytes.cmp(&self.key_bytes)
        } else {
            self.key_bytes.cmp(&other.key_bytes)
        }
    }
}

impl PartialEq for CompactTieHeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_worst_first(other) == Ordering::Equal
    }
}

impl Eq for CompactTieHeapEntry {}

impl PartialOrd for CompactTieHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CompactTieHeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_worst_first(other)
    }
}

/// Bounded per-partition count-only Top-K collector retaining all candidates
/// strictly above the partition's `K`-th count (`above`, size `< limit`) plus
/// candidates tied at the partition's `K`-th count (`tied`, strictly bounded
/// to `max(2 * limit, 64)`).
///
/// While `tied.len() < max(2 * limit, 64)` and within the memory pool, tied
/// candidates are carried without string decoding into global count reduction.
/// Once `tied.len()` reaches `max(2 * limit, 64)` (or if the memory pool
/// rejects growth earlier), [`Self::push_tied`] performs bounded `O(log K)`
/// local lexical tie compaction via a worst-first binary heap with every heap,
/// payload, overlap, and scratch allocation pre-admitted on the memory
/// reservation before allocating.
struct CandidateCountState<'a> {
    /// Min-heap of candidates strictly above `floor_count` (or all candidates
    /// before `have_full_k` is reached).
    above: BinaryHeap<ReverseCountCandidate>,
    /// Candidates tied at `floor_count` once `have_full_k == true`.
    tied: Vec<CompactTopKCandidate>,
    /// Pre-admitted backing byte charge for [`Self::above`].
    above_bytes: usize,
    /// Partition-local `K`-th largest count once `have_full_k == true`.
    floor_count: u64,
    /// Whether at least `limit` candidates have been observed in this partition.
    have_full_k: bool,
    /// Maximum winners to retain (`spec.limit`).
    limit: usize,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`), used
    /// when local `O(log K)` tie compaction triggers at `max(2 * limit, 64)`
    /// or under memory-pool pressure.
    key_descending: bool,
    /// Optional shared global count floor across parallel partitions.
    global_floor: Option<&'a CompactGlobalCountFloor>,
    /// Continuous memory reservation covering [`Self::above`] and [`Self::tied`].
    reservation: &'a mut FusedReservation,
}

impl CandidateCountState<'_> {
    /// Returns the tightest sound lower bound on surviving counts: the maximum
    /// of the partition-local `K`-th count (once full) and the shared global
    /// `K`-th count lower bound.
    #[inline]
    fn effective_floor(&self) -> u64 {
        let local = if self.have_full_k {
            self.floor_count
        } else {
            0
        };
        let global = self.global_floor.map_or(0, CompactGlobalCountFloor::floor);
        local.max(global)
    }

    /// Returns the exact reserved byte total for [`Self::above`] plus
    /// [`Self::tied`].
    #[inline]
    fn total_bytes(&self) -> usize {
        self.above_bytes.saturating_add(
            self.tied
                .capacity()
                .saturating_mul(size_of::<CompactTopKCandidate>()),
        )
    }

    /// Inserts one exact `(count, worker_idx, dict_slot, code)` candidate into
    /// this partition's count-only state.
    ///
    /// Candidates strictly above or below `floor_count` perform zero string
    /// decoding. Candidates tied at `floor_count` are appended to [`Self::tied`]
    /// up to `max(2 * limit, 64)` (when within the memory pool), and otherwise
    /// compacted via bounded `O(log K)` local lexical tie compaction in
    /// `block_buf`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission
    /// fails, or propagates dictionary lookup errors during bounded tie
    /// compaction.
    fn push_candidate(
        &mut self,
        cand: CompactTopKCandidate,
        pressure: &mut CandidatePressureCtx<'_>,
    ) -> DataFusionResult<()> {
        if cand.count < self.effective_floor() {
            return Ok(());
        }

        if !self.have_full_k {
            self.ensure_above_slot()?;
            self.above.push(ReverseCountCandidate(cand));
            if self.above.len() == self.limit {
                self.have_full_k = true;
                self.floor_count = self.above.peek().map_or(0, |e| e.0.count);
                self.drain_floor_from_above()?;
            }
            return Ok(());
        }

        match cand.count.cmp(&self.floor_count) {
            Ordering::Less => Ok(()),
            Ordering::Equal => self.push_tied(cand, pressure),
            Ordering::Greater => {
                self.ensure_above_slot()?;
                self.above.push(ReverseCountCandidate(cand));
                if self.above.len() == self.limit {
                    self.tied.clear();
                    self.floor_count = self.above.peek().map_or(0, |e| e.0.count);
                    self.drain_floor_from_above()?;
                }
                Ok(())
            }
        }
    }

    /// Ensures [`Self::above`] has capacity for one additional entry (bounded
    /// by `limit + 1`), pre-admitting reallocation overlap
    /// (`self.above_bytes + next_above_bytes + tied_bytes`) on
    /// [`Self::reservation`] BEFORE calling `try_reserve_exact`, then settling
    /// back to exact allocated capacity afterward.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission or
    /// fallible allocation fails.
    fn ensure_above_slot(&mut self) -> DataFusionResult<()> {
        if self.above.len() < self.above.capacity() {
            return Ok(());
        }
        let target_cap = self
            .above
            .capacity()
            .saturating_mul(2)
            .max(self.above.len().saturating_add(1))
            .min(self.limit.saturating_add(1));
        let next_above_bytes = target_cap.saturating_mul(size_of::<ReverseCountCandidate>());
        let tied_bytes = self
            .tied
            .capacity()
            .saturating_mul(size_of::<CompactTopKCandidate>());
        self.reservation.sync_exact(
            self.above_bytes
                .saturating_add(next_above_bytes)
                .saturating_add(tied_bytes),
        )?;
        let mut buf = std::mem::take(&mut self.above).into_vec();
        let additional = target_cap.saturating_sub(buf.len());
        if let Err(e) = buf.try_reserve_exact(additional) {
            self.above = BinaryHeap::from(buf);
            let _ = self.reservation.sync_exact(self.total_bytes());
            return Err(DataFusionError::ResourcesExhausted(format!(
                "CompactTopKCandidate above heap allocation failed: {e}"
            )));
        }
        self.above = BinaryHeap::from(buf);
        self.above_bytes = self
            .above
            .capacity()
            .saturating_mul(size_of::<ReverseCountCandidate>());
        self.reservation.sync_exact(self.total_bytes())?;
        Ok(())
    }

    /// Moves all candidates in [`Self::above`] whose count equals
    /// [`Self::floor_count`] into [`Self::tied`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving [`Self::tied`]
    /// fails.
    fn drain_floor_from_above(&mut self) -> DataFusionResult<()> {
        let mut to_move = 0_usize;
        for entry in &self.above {
            if entry.0.count == self.floor_count {
                to_move = to_move.saturating_add(1);
            }
        }
        if to_move == 0 {
            return Ok(());
        }
        let needed_cap = self.tied.len().saturating_add(to_move);
        if needed_cap > self.tied.capacity() {
            let old_tied_bytes = self
                .tied
                .capacity()
                .saturating_mul(size_of::<CompactTopKCandidate>());
            let next_cap = needed_cap.max(self.tied.capacity().saturating_mul(2));
            let next_tied_bytes = next_cap.saturating_mul(size_of::<CompactTopKCandidate>());
            self.reservation.sync_exact(
                self.above_bytes
                    .saturating_add(old_tied_bytes)
                    .saturating_add(next_tied_bytes),
            )?;
            self.tied
                .try_reserve_exact(next_cap - self.tied.len())
                .map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact tied candidate allocation failed: {e}"
                    ))
                })?;
            self.reservation.sync_exact(self.total_bytes())?;
        }
        while self
            .above
            .peek()
            .is_some_and(|e| e.0.count == self.floor_count)
        {
            if let Some(entry) = self.above.pop() {
                self.tied.push(entry.0);
            }
        }
        Ok(())
    }

    /// Appends one `count == floor_count` candidate into [`Self::tied`],
    /// strictly bounding retained tie state to `max(2 * limit, 64)` (`O(K)`)
    /// by compacting through a governed `O(log K)` worst-first binary heap
    /// whenever the tie tail reaches that bound or the memory pool rejects
    /// growth.
    ///
    /// Every heap, payload, overlap, and scratch allocation is pre-admitted on
    /// [`Self::reservation`] and `pressure.scratch_res` BEFORE allocating; any
    /// refusal returns [`DataFusionError::ResourcesExhausted`] cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory admission
    /// fails even for bounded local compaction, or propagates lookup errors.
    fn push_tied(
        &mut self,
        cand: CompactTopKCandidate,
        pressure: &mut CandidatePressureCtx<'_>,
    ) -> DataFusionResult<()> {
        let max_tied_len = self.limit.saturating_mul(2).max(64);
        if self.tied.len() < max_tied_len {
            if self.tied.len() < self.tied.capacity() {
                self.tied.push(cand);
                return Ok(());
            }
            let old_cap = self.tied.capacity();
            let next_cap = if old_cap == 0 {
                self.limit.max(16).min(max_tied_len)
            } else {
                old_cap.saturating_mul(2).min(max_tied_len)
            };
            let old_tied_bytes = old_cap.saturating_mul(size_of::<CompactTopKCandidate>());
            let next_tied_bytes = next_cap.saturating_mul(size_of::<CompactTopKCandidate>());
            // Pre-admit reallocation overlap (`old_tied_bytes + next_tied_bytes`)
            // before growing `self.tied`.
            if self
                .reservation
                .sync_exact(
                    self.above_bytes
                        .saturating_add(old_tied_bytes)
                        .saturating_add(next_tied_bytes),
                )
                .is_ok()
            {
                self.tied
                    .try_reserve_exact(next_cap - self.tied.len())
                    .map_err(|e| {
                        DataFusionError::ResourcesExhausted(format!(
                            "compact tied candidate allocation failed: {e}"
                        ))
                    })?;
                self.tied.push(cand);
                self.reservation.sync_exact(self.total_bytes())?;
                return Ok(());
            }
        }

        // Memory pressure fallback: compact `tied` down to at most
        // `limit - above.len()` lexically best candidates using a governed
        // worst-first binary heap (`O(log K)` replacement).
        let needed = self.limit.saturating_sub(self.above.len());
        if needed == 0 {
            self.tied.clear();
            self.tied.shrink_to_fit();
            self.reservation.sync_exact(self.total_bytes())?;
            return Ok(());
        }
        if self.tied.len() <= needed {
            return Err(DataFusionError::ResourcesExhausted(
                "compact tied candidate buffer exceeded memory pool".to_owned(),
            ));
        }

        let old_tied = std::mem::take(&mut self.tied);
        let old_tied_live_bytes = old_tied
            .capacity()
            .saturating_mul(size_of::<CompactTopKCandidate>());
        let heap_cap = needed.saturating_add(1);
        let heap_bytes = heap_cap.saturating_mul(size_of::<CompactTieHeapEntry>());
        let fixed_bytes = self
            .above_bytes
            .saturating_add(old_tied_live_bytes)
            .saturating_add(heap_bytes);
        self.reservation.sync_exact(fixed_bytes)?;
        let mut heap_buf: Vec<CompactTieHeapEntry> = Vec::new();
        heap_buf.try_reserve_exact(heap_cap).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact local tie heap allocation failed: {e}"
            ))
        })?;
        let mut heap: BinaryHeap<CompactTieHeapEntry> = BinaryHeap::from(heap_buf);
        let mut payload_bytes = 0_usize;
        let key_desc = self.key_descending;

        for c in old_tied.iter().copied().chain(std::iter::once(cand)) {
            let mut inline_buf = [0_u8; INLINE_STR_MAX];
            let old_block_cap = pressure.block_buf.capacity();
            let scratch_other = pressure.scratch_other_bytes;
            let bytes = pressure.workers[c.worker_idx as usize].resolve_bytes_into(
                c.dict_slot,
                c.code,
                &mut inline_buf,
                pressure.block_buf,
                pressure.exec_ctx.as_deref_mut(),
                &mut |peak_block_bytes| {
                    pressure
                        .scratch_res
                        .sync_exact(scratch_other.saturating_add(peak_block_bytes))
                },
            )?;
            #[cfg(test)]
            if let Some(m) = pressure.render_metrics {
                m.tie_comparison_decodes
                    .fetch_add(1, AtomicOrdering::Relaxed);
                record_front_coded_restart_metric(pressure.workers, c.worker_idx, c.dict_slot, m);
            }
            let should_insert = if heap.len() < needed {
                true
            } else if let Some(worst) = heap.peek() {
                if key_desc {
                    bytes > worst.key_bytes.as_slice()
                } else {
                    bytes < worst.key_bytes.as_slice()
                }
            } else {
                false
            };
            if should_insert {
                // Pre-admit replacement payload overlap BEFORE allocating `key_bytes`.
                self.reservation.sync_exact(
                    fixed_bytes
                        .saturating_add(payload_bytes)
                        .saturating_add(bytes.len()),
                )?;
                let mut key_bytes = Vec::new();
                key_bytes.try_reserve_exact(bytes.len()).map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact local tie key allocation failed: {e}"
                    ))
                })?;
                key_bytes.extend_from_slice(bytes);
                let added_cap = key_bytes.capacity();
                if heap.len() == needed
                    && let Some(evicted) = heap.pop()
                {
                    payload_bytes = payload_bytes.saturating_sub(evicted.key_bytes.capacity());
                }
                payload_bytes = payload_bytes.saturating_add(added_cap);
                heap.push(CompactTieHeapEntry {
                    key_bytes,
                    candidate: c,
                    key_descending: key_desc,
                });
                self.reservation
                    .sync_exact(fixed_bytes.saturating_add(payload_bytes))?;
            }
            if pressure.block_buf.capacity() != old_block_cap {
                pressure
                    .scratch_res
                    .sync_exact(scratch_other.saturating_add(pressure.block_buf.capacity()))?;
            }
        }

        // Admit simultaneous overlap of `old_tied`, `heap`, and compacted `self.tied`
        // BEFORE allocating the compacted vector.
        let new_tied_len = heap.len();
        let new_tied_bytes = new_tied_len.saturating_mul(size_of::<CompactTopKCandidate>());
        self.reservation.sync_exact(
            fixed_bytes
                .saturating_add(payload_bytes)
                .saturating_add(new_tied_bytes),
        )?;
        let mut compacted = Vec::new();
        compacted.try_reserve_exact(new_tied_len).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact local tie output allocation failed: {e}"
            ))
        })?;
        for entry in heap {
            compacted.push(entry.candidate);
        }
        drop(old_tied);
        self.tied = compacted;
        self.reservation.sync_exact(self.total_bytes())?;
        Ok(())
    }

    /// Consumes this collector and returns the surviving lightweight
    /// [`CompactTopKCandidate`]s, pruning any entries that fell below
    /// [`CompactGlobalCountFloor`] while this partition ran.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if allocating the output
    /// candidate vector fails.
    fn into_candidates(
        mut self,
        #[cfg(test)] render_metrics: Option<&CompactTopKRenderMetrics>,
    ) -> DataFusionResult<Vec<CompactTopKCandidate>> {
        let g_floor = self.global_floor.map_or(0, CompactGlobalCountFloor::floor);
        if self.have_full_k && self.floor_count < g_floor {
            #[cfg(test)]
            if let Some(m) = render_metrics {
                m.globally_eliminated_candidates
                    .fetch_add(self.tied.len(), AtomicOrdering::Relaxed);
            }
            self.tied.clear();
        }
        let mut out = self.tied;
        let above_len = self.above.len();
        if above_len > 0 {
            let new_len = out.len().saturating_add(above_len);
            if new_len > out.capacity() {
                let old_out_bytes = out
                    .capacity()
                    .saturating_mul(size_of::<CompactTopKCandidate>());
                let next_out_bytes = new_len.saturating_mul(size_of::<CompactTopKCandidate>());
                // Pre-admit reallocation overlap (`old_out_bytes + next_out_bytes`)
                // before growing `out`, then settle to exact capacity afterward.
                self.reservation.sync_exact(
                    self.above_bytes
                        .saturating_add(old_out_bytes)
                        .saturating_add(next_out_bytes),
                )?;
                out.try_reserve_exact(new_len - out.len()).map_err(|e| {
                    DataFusionError::ResourcesExhausted(format!(
                        "compact partition candidate output allocation failed: {e}"
                    ))
                })?;
                self.reservation.sync_exact(
                    self.above_bytes
                        .saturating_add(compact_candidates_allocated_bytes(&out)),
                )?;
            }
            for entry in self.above {
                if entry.0.count >= g_floor {
                    out.push(entry.0);
                } else {
                    #[cfg(test)]
                    if let Some(m) = render_metrics {
                        m.globally_eliminated_candidates
                            .fetch_add(1, AtomicOrdering::Relaxed);
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Records the maximum compressed restart-block entries decoded for a touched
/// [`DictValuesSlice::FrontCodedFingerprints`] dictionary in test metrics.
#[cfg(test)]
fn record_front_coded_restart_metric(
    workers: &[CompactWorkerRegistry],
    worker_idx: u32,
    dict_slot: u32,
    metrics: &CompactTopKRenderMetrics,
) {
    if dict_slot == COMPACT_FALLBACK_DICT_SLOT {
        return;
    }
    if let Some(DictValuesSlice::FrontCodedFingerprints(entry)) = workers
        .get(worker_idx as usize)
        .and_then(|w| w.registry.dicts().get(dict_slot as usize))
    {
        metrics.max_compressed_restart_entries.fetch_max(
            entry.max_decoded_compressed_views_per_call(),
            AtomicOrdering::Relaxed,
        );
    }
}

/// Borrowed execution context for [`reduce_and_emit_compact_top_k_candidates`].
pub(crate) struct CompactLateReduceCtx<'a> {
    /// Per-worker dictionary/fallback registries kept alive until after global
    /// survivor rendering completes.
    pub(crate) workers: &'a [CompactWorkerRegistry],
    /// Output emission options (null counts, aggregates, Top-K spec, schema).
    pub(crate) opts: &'a CompactEmitOpts<'a>,
    /// Optional caller-owned Vortex execution context for deferred single-block
    /// front-coded dictionary decoding.
    pub(crate) exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Optional cooperative cancellation token.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Query memory pool.
    pub(crate) pool: &'a Arc<dyn MemoryPool>,
    /// Optional test-only render and tie-decoding metrics.
    #[cfg(test)]
    pub(crate) render_metrics: Option<&'a CompactTopKRenderMetrics>,
}

/// Computes the exact global `k`-th largest count threshold across
/// `candidates` and the optional `NULL` group (`null_sort_count`) in O(N) time
/// with zero string decoding.
fn resolve_global_threshold(
    candidates: &mut [CompactTopKCandidate],
    k: usize,
    has_null: bool,
    null_sort_count: u64,
) -> u64 {
    if !has_null {
        candidates.select_nth_unstable_by(k - 1, |a, b| b.count.cmp(&a.count));
        return candidates[k - 1].count;
    }
    if k == 1 {
        let max_non_null = candidates.iter().map(|c| c.count).max().unwrap_or(0);
        return max_non_null.max(null_sort_count);
    }
    candidates.select_nth_unstable_by(k - 1, |a, b| b.count.cmp(&a.count));
    let c_k = candidates[k - 1].count;
    let c_km1 = candidates[..k - 1]
        .iter()
        .map(|c| c.count)
        .min()
        .unwrap_or(u64::MAX);
    null_sort_count.clamp(c_k, c_km1)
}

/// Selects the lexically best `needed` candidates from `boundary_ties` (all
/// sharing `count == threshold`) using a bounded max-heap and reusable
/// `block_buf`, allocating owned `Vec<u8>` bytes only for entries that enter
/// the bounded heap.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] if memory admission fails, or
/// propagates dictionary lookup errors.
fn select_boundary_tie_winners(
    boundary_ties: &[CompactTopKCandidate],
    needed: usize,
    key_descending: bool,
    ctx: &mut CompactLateReduceCtx<'_>,
    block_buf: &mut Vec<u8>,
    render_res: &mut FusedReservation,
) -> DataFusionResult<(Vec<CompactConfirmedWinner>, usize)> {
    let heap_cap = needed.saturating_add(1);
    let heap_bytes = heap_cap.saturating_mul(size_of::<CompactWinnerHeapEntry>());
    render_res.sync_exact(heap_bytes.saturating_add(block_buf.capacity()))?;
    let mut heap_buf: Vec<CompactWinnerHeapEntry> = Vec::new();
    heap_buf.try_reserve_exact(heap_cap).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!(
            "compact boundary tie heap allocation failed: {e}"
        ))
    })?;
    let mut heap: BinaryHeap<CompactWinnerHeapEntry> = BinaryHeap::from(heap_buf);
    let mut payload_bytes = 0_usize;

    for (idx, &cand) in boundary_ties.iter().enumerate() {
        if (idx & RADIX_CANCEL_POLL_MASK) == 0
            && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut inline_buf = [0_u8; INLINE_STR_MAX];
        let old_block_cap = block_buf.capacity();
        let mut block_cap_bound = old_block_cap;
        let base_bytes = heap_bytes.saturating_add(payload_bytes);
        let bytes = ctx.workers[cand.worker_idx as usize].resolve_bytes_into(
            cand.dict_slot,
            cand.code,
            &mut inline_buf,
            block_buf,
            ctx.exec_ctx.as_deref_mut(),
            &mut |peak_block_bytes| {
                block_cap_bound = block_cap_bound.max(peak_block_bytes);
                render_res.sync_exact(base_bytes.saturating_add(peak_block_bytes))
            },
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.tie_comparison_decodes
                .fetch_add(1, AtomicOrdering::Relaxed);
            record_front_coded_restart_metric(ctx.workers, cand.worker_idx, cand.dict_slot, m);
        }

        let should_insert = if heap.len() < needed {
            true
        } else if let Some(worst) = heap.peek() {
            if key_descending {
                bytes > worst.winner.key_bytes.as_slice()
            } else {
                bytes < worst.winner.key_bytes.as_slice()
            }
        } else {
            false
        };
        if !should_insert {
            if block_buf.capacity() != old_block_cap {
                render_res.sync_exact(base_bytes.saturating_add(block_buf.capacity()))?;
            }
            continue;
        }

        render_res.sync_exact(
            base_bytes
                .saturating_add(block_cap_bound)
                .saturating_add(bytes.len()),
        )?;
        let mut key_bytes = Vec::new();
        key_bytes.try_reserve_exact(bytes.len()).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact boundary winner key allocation failed: {e}"
            ))
        })?;
        key_bytes.extend_from_slice(bytes);
        let added_cap = key_bytes.capacity();
        if heap.len() == needed
            && let Some(evicted) = heap.pop()
        {
            payload_bytes = payload_bytes.saturating_sub(evicted.winner.key_bytes.capacity());
        }
        payload_bytes = payload_bytes.saturating_add(added_cap);
        heap.push(CompactWinnerHeapEntry {
            winner: CompactConfirmedWinner {
                key_bytes,
                count: cand.count,
            },
            key_descending,
        });
        render_res.sync_exact(
            heap_bytes
                .saturating_add(payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
    }

    // Admit simultaneous overlap of `heap` and output `out` vector BEFORE
    // allocating `out`.
    let out_len = heap.len();
    let out_vec_bytes = out_len.saturating_mul(size_of::<CompactConfirmedWinner>());
    render_res.sync_exact(
        heap_bytes
            .saturating_add(payload_bytes)
            .saturating_add(block_buf.capacity())
            .saturating_add(out_vec_bytes),
    )?;
    let mut out = Vec::new();
    out.try_reserve_exact(out_len).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!(
            "compact boundary winner output allocation failed: {e}"
        ))
    })?;
    for entry in heap {
        out.push(entry.winner);
    }
    render_res.sync_exact(
        out.capacity()
            .saturating_mul(size_of::<CompactConfirmedWinner>())
            .saturating_add(payload_bytes)
            .saturating_add(block_buf.capacity()),
    )?;
    Ok((out, payload_bytes))
}

/// Reduces key-disjoint [`CompactTopKCandidate`]s globally by count first,
/// eliminating every candidate strictly below the global `K`-th count
/// threshold with zero string decoding, resolves lexical ties only on the
/// `K`-th count boundary when required, renders output string payloads only
/// for the `<= K` final global survivors, and emits the final [`RecordBatch`]
/// in exact `(count DESC, key_tie_break)` order.
///
/// Consumes `all_candidates` and releases `all_candidates_res` as soon as
/// global survivor rendering completes, retaining emitted batch bytes on
/// `output_res`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation,
/// [`DataFusionError::ResourcesExhausted`] on memory-pool refusal, or
/// propagates dictionary decode / Arrow batch errors.
pub(crate) fn reduce_and_emit_compact_top_k_candidates(
    mut all_candidates: Vec<CompactTopKCandidate>,
    all_candidates_res: FusedReservation,
    mut ctx: CompactLateReduceCtx<'_>,
    output_res: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    let top_k = ctx.opts.top_k;
    let k = top_k.limit;
    if k == 0 {
        drop(all_candidates);
        drop(all_candidates_res);
        return Ok(RecordBatch::new_empty(Arc::clone(ctx.opts.output_schema)));
    }
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let has_null = ctx.opts.has_null_group || ctx.opts.total_null_count > 0;
    if all_candidates.is_empty() && !has_null {
        drop(all_candidates);
        drop(all_candidates_res);
        return Ok(RecordBatch::new_empty(Arc::clone(ctx.opts.output_schema)));
    }
    let null_sort_count = if has_null {
        match ctx.opts.aggs.get(top_k.count_agg_idx) {
            Some(DictGroupAggKind::CountStar) => ctx.opts.total_null_count,
            Some(DictGroupAggKind::CountSameCol) => 0,
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "compact Top-K count_agg_idx={} is not a COUNT aggregate",
                    top_k.count_agg_idx
                )));
            }
        }
    } else {
        0
    };
    let (key_descending, key_nulls_first) = top_k.key_tie_break.unwrap_or((false, false));

    // Step 1: Global count-only reduction (ZERO string resolution).
    let total_groups = all_candidates.len().saturating_add(usize::from(has_null));
    let (strict_end, boundary_non_null_needed, global_threshold) = if total_groups <= k {
        (all_candidates.len(), 0_usize, None)
    } else {
        let threshold = resolve_global_threshold(&mut all_candidates, k, has_null, null_sort_count);
        let before_len = all_candidates.len();
        all_candidates.retain(|c| c.count >= threshold);
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.globally_eliminated_candidates.fetch_add(
                before_len.saturating_sub(all_candidates.len()),
                AtomicOrdering::Relaxed,
            );
        }
        #[cfg(not(test))]
        let _ = before_len;

        // Partition remaining candidates in-place into `[0..strict_end]`
        // (`count > threshold`) and `[strict_end..]` (`count == threshold`).
        let mut strict_end = 0_usize;
        for idx in 0..all_candidates.len() {
            if all_candidates[idx].count > threshold {
                all_candidates.swap(strict_end, idx);
                strict_end += 1;
            }
        }
        let boundary_len = all_candidates.len() - strict_end;
        let null_strict = has_null && null_sort_count > threshold;
        let null_on_boundary = has_null && null_sort_count == threshold;
        let slots_left = k
            .saturating_sub(strict_end)
            .saturating_sub(usize::from(null_strict));

        let boundary_needed = if null_on_boundary {
            if key_nulls_first {
                slots_left.saturating_sub(1).min(boundary_len)
            } else {
                slots_left.min(boundary_len)
            }
        } else {
            slots_left.min(boundary_len)
        };

        if boundary_len <= boundary_needed {
            // All boundary candidates survive without lexical tie-breaking.
            (all_candidates.len(), 0_usize, Some(threshold))
        } else {
            (strict_end, boundary_needed, Some(threshold))
        }
    };
    #[cfg(not(test))]
    let _ = global_threshold;

    // Step 2: Late survivor rendering + boundary tie-breaking ONLY where needed.
    let mut render_res = FusedReservation::new("FusedDictGroupExec[compact_late_render]", ctx.pool);
    let mut block_buf: Vec<u8> = Vec::new();

    let (mut final_winners, mut winners_payload_bytes) = if boundary_non_null_needed > 0 {
        let (boundary_winners, boundary_payload) = select_boundary_tie_winners(
            &all_candidates[strict_end..],
            boundary_non_null_needed,
            key_descending,
            &mut ctx,
            &mut block_buf,
            &mut render_res,
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            for w in &boundary_winners {
                m.output_payload_renderings
                    .fetch_add(1, AtomicOrdering::Relaxed);
                if global_threshold.is_some_and(|t| w.count < t) {
                    m.eliminated_output_renderings
                        .fetch_add(1, AtomicOrdering::Relaxed);
                }
            }
        }
        (boundary_winners, boundary_payload)
    } else {
        (Vec::new(), 0_usize)
    };

    let target_winners_len = final_winners.len().saturating_add(strict_end);
    if target_winners_len > final_winners.capacity() {
        let old_vec_bytes = final_winners
            .capacity()
            .saturating_mul(size_of::<CompactConfirmedWinner>());
        let next_vec_bytes = target_winners_len.saturating_mul(size_of::<CompactConfirmedWinner>());
        // Admit old + new vector overlap before reallocating `final_winners`.
        render_res.sync_exact(
            old_vec_bytes
                .saturating_add(next_vec_bytes)
                .saturating_add(winners_payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
        final_winners
            .try_reserve_exact(target_winners_len - final_winners.len())
            .map_err(|e| {
                DataFusionError::ResourcesExhausted(format!(
                    "compact surviving winners allocation failed: {e}"
                ))
            })?;
    }
    let winners_vec_bytes = final_winners
        .capacity()
        .saturating_mul(size_of::<CompactConfirmedWinner>());
    render_res.sync_exact(
        winners_vec_bytes
            .saturating_add(winners_payload_bytes)
            .saturating_add(block_buf.capacity()),
    )?;

    for (idx, &cand) in all_candidates[..strict_end].iter().enumerate() {
        if (idx & RADIX_CANCEL_POLL_MASK) == 0
            && ctx.cancel.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let mut inline_buf = [0_u8; INLINE_STR_MAX];
        let mut block_cap_bound = block_buf.capacity();
        let base_bytes = winners_vec_bytes.saturating_add(winners_payload_bytes);
        let bytes = ctx.workers[cand.worker_idx as usize].resolve_bytes_into(
            cand.dict_slot,
            cand.code,
            &mut inline_buf,
            &mut block_buf,
            ctx.exec_ctx.as_deref_mut(),
            &mut |peak_block_bytes| {
                block_cap_bound = block_cap_bound.max(peak_block_bytes);
                render_res.sync_exact(base_bytes.saturating_add(peak_block_bytes))
            },
        )?;
        #[cfg(test)]
        if let Some(m) = ctx.render_metrics {
            m.output_payload_renderings
                .fetch_add(1, AtomicOrdering::Relaxed);
            if global_threshold.is_some_and(|t| cand.count < t) {
                m.eliminated_output_renderings
                    .fetch_add(1, AtomicOrdering::Relaxed);
            }
            record_front_coded_restart_metric(ctx.workers, cand.worker_idx, cand.dict_slot, m);
        }
        render_res.sync_exact(
            base_bytes
                .saturating_add(block_cap_bound)
                .saturating_add(bytes.len()),
        )?;
        let mut key_bytes = Vec::new();
        key_bytes.try_reserve_exact(bytes.len()).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!(
                "compact surviving winner key allocation failed: {e}"
            ))
        })?;
        key_bytes.extend_from_slice(bytes);
        winners_payload_bytes = winners_payload_bytes.saturating_add(key_bytes.capacity());
        final_winners.push(CompactConfirmedWinner {
            key_bytes,
            count: cand.count,
        });
        render_res.sync_exact(
            winners_vec_bytes
                .saturating_add(winners_payload_bytes)
                .saturating_add(block_buf.capacity()),
        )?;
    }

    // Release raw candidate list and temporary block decode scratch BEFORE
    // materializing the final output Arrow RecordBatch.
    drop(all_candidates);
    drop(all_candidates_res);
    drop(block_buf);
    render_res.sync_exact(compact_winners_allocated_bytes(&final_winners))?;

    let batch = merge_and_emit_compact_top_k(final_winners, ctx.opts, output_res)?;
    drop(render_res);
    Ok(batch)
}

/// Borrowed read-only inputs for
/// [`CompactHashBucketTable::extract_candidate_slice`].
struct CompactResolveSliceInput<'a> {
    /// Partition hash-bucket slot table.
    slots: &'a [CompactHashBucket],
    /// Worker-partitioned compact record blocks.
    part_chunks: &'a [(u32, CompactPartitionBlocks)],
    /// Per-worker dictionary/fallback registries.
    workers: &'a [CompactWorkerRegistry],
    /// Optional query cancellation token.
    cancel: Option<&'a CancellationToken>,
}

/// Borrowed mutable Phase B multi-source scratch views split out of
/// [`CompactResolveScratch`] so candidate slices can be borrowed simultaneously.
struct CompactMultiSourceScratch<'a> {
    /// Reusable `hash -> multi_contribs index` lookup table.
    multi_map: &'a mut HashMap<u64, usize>,
    /// Reusable per-candidate contribution lists.
    multi_contribs: &'a mut Vec<Vec<(u32, u32, u32, u64)>>,
    /// Incremental byte capacity sum across inner vectors of [`Self::multi_contribs`].
    multi_contrib_cap_bytes: &'a mut usize,
    /// Reusable governed byte buffer for deferred single-block front-coded
    /// dictionary resolution.
    block_buf: &'a mut Vec<u8>,
    /// Optional Vortex execution context for deferred single-block decoding.
    exec_ctx: Option<&'a mut vortex::array::ExecutionCtx>,
    /// Fixed byte total of non-Phase-B scratch containers held during the slice.
    base_scratch_bytes: usize,
    /// Continuous memory reservation covering all scratch containers.
    scratch_res: &'a mut FusedReservation,
}

/// Borrowed output emission options for [`merge_and_emit_compact_top_k`].
pub(crate) struct CompactEmitOpts<'a> {
    /// Total `NULL` row count across all workers (`0` when `CountSameCol`-only
    /// or no `NULL`s).
    pub(crate) total_null_count: u64,
    /// Whether at least one SQL `NULL` key was observed (tracked independently
    /// of [`Self::total_null_count`] so `COUNT(key)` emits `(NULL, 0)`).
    pub(crate) has_null_group: bool,
    /// Ordered grouped count aggregates matching `output_schema` columns `1..`.
    pub(crate) aggs: &'a [DictGroupAggKind],
    /// Count-descending Top-K specification.
    pub(crate) top_k: DictTopKSpec,
    /// Exact Arrow output schema.
    pub(crate) output_schema: &'a SchemaRef,
    /// Exact Arrow output [`DataType`] of the group key column.
    pub(crate) key_output_type: &'a DataType,
}

/// Merges key-disjoint exact [`CompactConfirmedWinner`]s from all owner
/// partitions plus the optional global `NULL` group (`opts.has_null_group ||
/// opts.total_null_count > 0`) into the final Top-`opts.top_k.limit`
/// [`RecordBatch`] in exact `(count DESC, key_tie_break)` order, pre-admitting
/// and retaining emitted batch bytes on `output_res`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on memory-pool refusal, UTF-8 validation error,
/// unsupported key output type, or `RecordBatch::try_new` failure.
pub(crate) fn merge_and_emit_compact_top_k(
    partition_winners: Vec<CompactConfirmedWinner>,
    opts: &CompactEmitOpts<'_>,
    output_res: &mut FusedReservation,
) -> DataFusionResult<RecordBatch> {
    let top_k = opts.top_k;
    let aggs = opts.aggs;
    let output_schema = opts.output_schema;
    let key_output_type = opts.key_output_type;
    let total_null_count = opts.total_null_count;
    let has_null_group = opts.has_null_group;

    if top_k.limit == 0 {
        return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
    }
    let (key_descending, key_nulls_first) = top_k.key_tie_break.unwrap_or((false, false));

    // Pre-admit candidate sorting vector header before allocating.
    let cand_cap = partition_winners.len().saturating_add(1);
    let cand_vec_bytes = cand_cap.saturating_mul(size_of::<(Option<Vec<u8>>, u64, u64)>());
    output_res.sync_exact(cand_vec_bytes)?;

    // Represent global candidates with `Option<Vec<u8>>` (`None` = SQL NULL)
    // and primary sort count derived from `aggs[top_k.count_agg_idx]`.
    let mut candidates: Vec<(Option<Vec<u8>>, u64, u64)> = Vec::with_capacity(cand_cap);
    for w in partition_winners {
        // For any non-null key, both `CountStar` and `CountSameCol` equal `w.count`.
        candidates.push((Some(w.key_bytes), w.count, w.count));
    }
    if has_null_group || total_null_count > 0 {
        let null_sort_count = match aggs.get(top_k.count_agg_idx) {
            Some(DictGroupAggKind::CountStar) => total_null_count,
            Some(DictGroupAggKind::CountSameCol) => 0,
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "compact Top-K count_agg_idx={} is not a COUNT aggregate",
                    top_k.count_agg_idx
                )));
            }
        };
        candidates.push((None, null_sort_count, total_null_count));
    }

    if candidates.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
    }

    candidates.sort_unstable_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| match (&a.0, &b.0) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => {
                if key_nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(_), None) => {
                if key_nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(ka), Some(kb)) => {
                if key_descending {
                    kb.cmp(ka)
                } else {
                    ka.cmp(kb)
                }
            }
        })
    });
    candidates.truncate(top_k.limit);

    let num_rows = candidates.len();
    let payload_bytes: usize = candidates
        .iter()
        .map(|(k, _, _)| k.as_ref().map_or(0, Vec::len))
        .sum();
    let est_bytes = payload_bytes
        .saturating_add(num_rows.saturating_mul(16 + aggs.len().saturating_mul(8)))
        .saturating_add(num_rows.div_ceil(8))
        .saturating_add(256);
    output_res.sync_exact(cand_vec_bytes.saturating_add(est_bytes))?;

    let key_col: ArrayRef = match key_output_type {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(num_rows);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        builder.append_value(s);
                    }
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(num_rows, payload_bytes);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(num_rows);
            for (k, _, _) in &candidates {
                match k {
                    Some(bytes) => builder.append_value(bytes),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        other => {
            return Err(DataFusionError::NotImplemented(format!(
                "unsupported compact Top-K key output type: {other:?}"
            )));
        }
    };

    let mut columns: Vec<ArrayRef> = Vec::with_capacity(1 + aggs.len());
    columns.push(key_col);
    for kind in aggs {
        let mut builder = Int64Builder::with_capacity(num_rows);
        for (key_opt, _, raw_count) in &candidates {
            let val = match (key_opt.is_some(), kind) {
                (true, DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol)
                | (false, DictGroupAggKind::CountStar) => *raw_count,
                (false, DictGroupAggKind::CountSameCol) => 0,
                _ => {
                    return Err(DataFusionError::Internal(
                        "non-COUNT aggregate in compact Top-K emission".to_owned(),
                    ));
                }
            };
            builder.append_value(i64::try_from(val).unwrap_or(i64::MAX));
        }
        columns.push(Arc::new(builder.finish()));
    }

    let batch = RecordBatch::try_new(Arc::clone(output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    output_res.sync_exact(batch.get_array_memory_size())?;
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    use super::{
        COMPACT_PARTITION_BLOCK_BYTES, CompactHashRecord, CompactPartitionBlocks,
        DictGroupAccumulator, DictGroupAggKind, DictTopKSpec, DictValuesSlice,
    };
    use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
    use crate::oracle::fused::spec::AggregateOutputMode;

    /// Class C proof: nullable `VarBinView` dictionary checks validity via
    /// bitmap (`is_valid`) and borrows zero-copy bytes without reading or
    /// copying bytes on null dictionary codes.
    #[test]
    fn nullable_varbinview_dict_validity_and_zero_copy_countwalk() {
        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let vbv = VarBinViewArray::from_iter_nullable_str([
            Some("https://a.example/long-url-one"),
            None,
            Some("https://b.example/long-url-two"),
            None,
        ]);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("validity mask");
        let dict_slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };

        assert!(dict_slice.is_valid(0).expect("valid 0"));
        assert!(!dict_slice.is_valid(1).expect("null 1"));
        assert!(dict_slice.is_valid(2).expect("valid 2"));
        assert!(!dict_slice.is_valid(3).expect("null 3"));
        assert!(dict_slice.get_opt_bytes(1).expect("null bytes").is_none());
        assert_eq!(
            dict_slice.get_opt_bytes(0).expect("valid bytes"),
            Some(b"https://a.example/long-url-one".as_slice())
        );

        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(4);
        let codes = [0u32, 1, 2, 3, 0, 1];
        counter
            .consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");

        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        let mut acc = DictGroupAccumulator::new(&[
            DictGroupAggKind::CountStar,
            DictGroupAggKind::CountSameCol,
        ]);
        acc.consume_live_codes(dict_slice, &counter, &source_field, None, None, None)
            .expect("consume live codes");

        let schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c_star", DataType::Int64, false),
            Field::new("c_col", DataType::Int64, false),
        ]));
        let batch = acc
            .emit_batch(
                &schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit");
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let c_star = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c_star");
        let c_col = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c_col");

        let mut got: BTreeMap<Option<String>, (i64, i64)> = BTreeMap::new();
        for r in 0..batch.num_rows() {
            let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
            got.insert(k, (c_star.value(r), c_col.value(r)));
        }
        assert_eq!(
            got.get(&Some("https://a.example/long-url-one".to_owned())),
            Some(&(2, 2))
        );
        assert_eq!(
            got.get(&Some("https://b.example/long-url-two".to_owned())),
            Some(&(1, 1))
        );
        assert_eq!(got.get(&None), Some(&(3, 0)));

        // Also exercise the `key_expr = Some(...)` bitmap-filtering path on the
        // same nullable VarBinView dictionary (using Column(0) physical expr).
        let expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(
            datafusion::physical_expr::expressions::Column::new("url", 0),
        );
        let vbv2 = VarBinViewArray::from_iter_nullable_str([
            Some("https://a.example/long-url-one"),
            None,
            Some("https://b.example/long-url-two"),
            None,
        ]);
        let validity2 = vbv2
            .validity()
            .and_then(|v| v.execute_mask(vbv2.len(), &mut ctx))
            .expect("validity mask");
        let dict_slice2 = DictValuesSlice::VarBinView {
            values: vbv2,
            validity: validity2,
        };
        let mut expr_acc = DictGroupAccumulator::new(&[
            DictGroupAggKind::CountStar,
            DictGroupAggKind::CountSameCol,
        ]);
        expr_acc
            .consume_live_codes(
                dict_slice2,
                &counter,
                &source_field,
                Some(&expr),
                None,
                None,
            )
            .expect("consume live codes with key_expr");
        let expr_batch = expr_acc
            .emit_batch(
                &schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit expr");
        let e_keys = expr_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("e_keys");
        let e_star = expr_batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("e_star");
        let e_col = expr_batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("e_col");
        let mut expr_got: BTreeMap<Option<String>, (i64, i64)> = BTreeMap::new();
        for r in 0..expr_batch.num_rows() {
            let k = (!e_keys.is_null(r)).then(|| e_keys.value(r).to_owned());
            expr_got.insert(k, (e_star.value(r), e_col.value(r)));
        }
        assert_eq!(expr_got, got);
    }

    /// Class C proof: `DictGroupAccumulator::merge_from` and
    /// `merge_selected_from` reuse precomputed 64-bit hashes with ZERO
    /// re-hashing (`merge_rehash_count == 0`).
    #[test]
    fn cached_hash_accumulator_merge_zero_rehashes() {
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        let make_acc = |prefix: &str, range: std::ops::Range<usize>| {
            let values: Vec<String> = range
                .map(|i| format!("https://example.com/{prefix}/item/{i:05}"))
                .collect();
            let arrow_arr: arrow::array::ArrayRef = Arc::new(StringArray::from(values));
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            acc.consume_fallback_arrow(&arrow_arr, None, &source_field, None, None)
                .expect("consume");
            acc
        };

        let mut a = make_acc("shared", 0..100);
        let b = make_acc("shared", 50..150);
        let hashes_before = a.keys().hash_computations();
        a.merge_from(b).expect("merge_from");
        assert_eq!(
            a.keys().hash_computations(),
            hashes_before,
            "merge_from must perform zero re-hashes"
        );
        assert_eq!(a.len(), 150);

        // Also verify radix-partitioned merge_selected_from performs zero re-hashes.
        let src0 = make_acc("radix", 0..80);
        let src1 = make_acc("radix", 40..120);
        let sources = vec![src0, src1];
        let mut selected = Vec::new();
        for (s_idx, src) in sources.iter().enumerate() {
            for g_idx in 0..src.len() {
                selected.push((
                    u32::try_from(s_idx).expect("src idx fits u32"),
                    u32::try_from(g_idx).expect("grp idx fits u32"),
                ));
            }
        }
        let mut part = DictGroupAccumulator::with_capacity(&[DictGroupAggKind::CountStar], 120);
        part.merge_selected_from(&sources, &selected)
            .expect("merge_selected_from");
        assert_eq!(
            part.keys().hash_computations(),
            0,
            "merge_selected_from must perform zero re-hashes"
        );
        assert_eq!(part.len(), 120);

        // Verify `estimate_radix_dest_bytes` bounds actual `allocated_bytes()`
        // even when `total_dicts` is 1 or 2 (covering `Vec` min_non_zero_cap = 4).
        let vx_session = vortex::session::VortexSession::empty();
        let mut vx_ctx = vx_session.create_execution_ctx();
        let ext_aggs = [DictGroupAggKind::MinSameCol {
            data_type: DataType::Utf8,
        }];
        let mut ext_sources = Vec::new();
        for dict_idx in 0..2_usize {
            let vbv = VarBinViewArray::from_iter_str([
                format!("https://example.com/dict-{dict_idx}/alpha"),
                format!("https://example.com/dict-{dict_idx}/beta"),
            ]);
            let validity = vbv
                .validity()
                .and_then(|v| v.execute_mask(vbv.len(), &mut vx_ctx))
                .expect("validity");
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(2);
            counter
                .consume_tile(PrimitiveTile {
                    values: &[0u32, 1],
                    validity: TileValidity::AllValid,
                })
                .expect("tile");
            let mut ext_acc = DictGroupAccumulator::new(&ext_aggs);
            ext_acc
                .consume_live_codes(
                    DictValuesSlice::VarBinView {
                        values: vbv,
                        validity,
                    },
                    &counter,
                    &source_field,
                    None,
                    None,
                    None,
                )
                .expect("live codes");
            ext_sources.push(ext_acc);
        }
        for count in [1_usize, 2] {
            let slice = &ext_sources[..count];
            let sel: Vec<(u32, u32)> = slice
                .iter()
                .enumerate()
                .flat_map(|(s, a)| {
                    (0..a.len()).map(move |g| {
                        (
                            u32::try_from(s).expect("s fits u32"),
                            u32::try_from(g).expect("g fits u32"),
                        )
                    })
                })
                .collect();
            let (est, arena_hint) = DictGroupAccumulator::estimate_radix_dest_bytes_cancellable(
                slice, &sel, &ext_aggs, None,
            )
            .expect("estimate");
            let mut dst =
                DictGroupAccumulator::with_capacity_and_arena(&ext_aggs, sel.len(), arena_hint);
            dst.merge_selected_from(slice, &sel).expect("merge ext");
            assert!(
                est >= dst.allocated_bytes(),
                "estimate_radix_dest_bytes ({est}) must cover actual allocated_bytes ({}) for total_dicts={count}",
                dst.allocated_bytes()
            );
        }
    }

    /// Class C proof: `top_k_bound` selects winning groups BEFORE materializing
    /// output Arrow strings (`emitted_string_rows <= limit + offset`),
    /// preserves exact `(count DESC, key ASC)` tie-breaking, NEVER prunes in
    /// `Partial` mode, and matches `emit_top_k_from_partitions`.
    #[test]
    fn top_k_pre_materialization_selects_winning_groups_with_exact_tie_breaking() {
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        let mut rows: Vec<String> = Vec::new();
        // 500 distinct keys:
        // - "k_top_00" .. "k_top_04": count = 100 - i (100, 99, 98, 97, 96)
        // - "k_tie_00" .. "k_tie_19": all tied at count = 50
        // - "k_low_000" .. "k_low_474": count = 1
        for i in 0..5 {
            for _ in 0..(100 - i) {
                rows.push(format!("https://example.com/k_top_{i:02}"));
            }
        }
        for i in 0..20 {
            for _ in 0..50 {
                rows.push(format!("https://example.com/k_tie_{i:02}"));
            }
        }
        for i in 0..475 {
            rows.push(format!("https://example.com/k_low_{i:03}"));
        }

        let arrow_arr: arrow::array::ArrayRef = Arc::new(StringArray::from(rows));
        // Put COUNT(*) at agg_idx = 1 (after MIN) to prove `count_agg_idx` is honored.
        let aggs = vec![
            DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8,
            },
            DictGroupAggKind::CountStar,
        ];
        let mut acc = DictGroupAccumulator::new(&aggs);
        acc.consume_fallback_arrow(&arrow_arr, None, &source_field, None, None)
            .expect("consume");
        assert_eq!(acc.len(), 500);

        let schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("min_url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));

        // Single mode with top_k limit = 15 (e.g. LIMIT 10 OFFSET 5),
        // count_agg_idx = 1, key ASC NULLS LAST:
        // must materialize and emit ONLY 15 string rows (5 top + 10 smallest ties).
        let asc_spec = DictTopKSpec {
            limit: 15,
            count_agg_idx: 1,
            key_tie_break: Some((false, false)),
        };
        let top_batch = acc
            .emit_batch(
                &schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                Some(asc_spec),
                None,
            )
            .expect("emit top-k");
        assert_eq!(top_batch.num_rows(), 15);
        let top_keys = top_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let expected_top_bytes: usize = (0..15).map(|i| top_keys.value(i).len()).sum();
        assert_eq!(
            top_keys.value_data().len(),
            expected_top_bytes,
            "Arrow string buffer must contain ONLY the 15 winning strings (pre-materialization Top-K)"
        );
        let top_counts = top_batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");

        for i in 0..5 {
            assert_eq!(
                top_keys.value(i),
                format!("https://example.com/k_top_{i:02}")
            );
            assert_eq!(
                top_counts.value(i),
                i64::try_from(100 - i).expect("count fits i64")
            );
        }
        for i in 0..10 {
            assert_eq!(
                top_keys.value(5 + i),
                format!("https://example.com/k_tie_{i:02}")
            );
            assert_eq!(top_counts.value(5 + i), 50);
        }

        // Verify DESC tie-breaking (`key_tie_break = Some((true, true))`) picks
        // the 10 lexicographically LARGEST ties (`k_tie_19` down to `k_tie_10`).
        let desc_spec = DictTopKSpec {
            limit: 15,
            count_agg_idx: 1,
            key_tie_break: Some((true, true)),
        };
        let desc_batch = acc
            .emit_batch(
                &schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                Some(desc_spec),
                None,
            )
            .expect("emit top-k desc");
        let desc_keys = desc_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("desc_keys");
        let expected_desc_bytes: usize = (0..15).map(|i| desc_keys.value(i).len()).sum();
        assert_eq!(desc_keys.value_data().len(), expected_desc_bytes);
        for i in 0..10 {
            assert_eq!(
                desc_keys.value(5 + i),
                format!("https://example.com/k_tie_{:02}", 19 - i)
            );
        }

        // Partial mode MUST NOT prune groups even when top_k is Some.
        let partial_batch = acc
            .emit_batch(
                &schema,
                &DataType::Utf8,
                AggregateOutputMode::Partial,
                Some(asc_spec),
                None,
            )
            .expect("emit partial");
        assert_eq!(partial_batch.num_rows(), 500);

        // Partitioned radix merge Top-K must match single-accumulator Top-K exactly.
        let mut buckets: Vec<Vec<(u32, u32)>> = (0..4).map(|_| Vec::new()).collect();
        for (g_idx, &h) in acc.keys().hashes().iter().enumerate() {
            buckets[((h >> 56) as usize) & 3]
                .push((0, u32::try_from(g_idx).expect("grp idx fits u32")));
        }
        let sources = vec![acc];
        let mut parts = Vec::new();
        for bucket in buckets {
            let mut p = DictGroupAccumulator::with_capacity(&aggs, bucket.len());
            p.merge_selected_from(&sources, &bucket)
                .expect("radix merge");
            parts.push(p);
        }
        let part_top = DictGroupAccumulator::emit_top_k_from_partitions(
            &parts,
            &super::EmitBatchOpts {
                output_schema: &schema,
                key_output_type: &DataType::Utf8,
                output_mode: AggregateOutputMode::Final,
                top_k: Some(asc_spec),
                having_count_floor: None,
                work_diag: None,
            },
            None,
            None,
        )
        .expect("emit_top_k_from_partitions");
        assert_eq!(part_top.num_rows(), 15);
        let p_keys = part_top
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("p_keys");
        assert_eq!(p_keys.value_data().len(), expected_top_bytes);
        let p_counts = part_top
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("p_counts");
        for r in 0..15 {
            assert_eq!(p_keys.value(r), top_keys.value(r));
            assert_eq!(p_counts.value(r), top_counts.value(r));
        }
    }

    /// Non-cheatable proof (a): dictionary-origin `GROUP BY` keys (>12 B long
    /// URLs) allocate ZERO `StringArena` bytes across multi-file workers,
    /// cross-worker radix merge, and Top-K compaction — and preserve exact byte
    /// equality under forced identical 64-bit hash collisions.
    #[test]
    fn zero_copy_dict_keys_allocate_zero_string_arena_bytes_and_survive_forced_hash_collisions() {
        use arrow::datatypes::Field;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool as _};
        use vortex::array::arrays::VarBinViewArray;
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
        use vortex::mask::Mask;

        use super::DictRegistry;
        use crate::oracle::fused::keys::GroupKeyTable;
        use crate::oracle::fused::memory::FusedReservation;
        use crate::oracle::fused::test_support::PeakTrackingPool;

        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        let out_schema = Arc::new(Schema::new(vec![
            Arc::clone(&source_field),
            Arc::new(Field::new("c", DataType::Int64, false)),
        ]));
        let aggs = vec![DictGroupAggKind::CountStar];

        // File 0 and File 1 carry long (>12 B) URLs with DIFFERENT local codes
        // for the same URL strings.
        let dict0_vals: Vec<Option<String>> = (0..64)
            .map(|i| {
                Some(format!(
                    "https://zero-copy.example.com/multi-file/path/segment/{i:04}"
                ))
            })
            .collect();
        let dict1_vals: Vec<Option<String>> = (0..64)
            .rev()
            .map(|i| {
                Some(format!(
                    "https://zero-copy.example.com/multi-file/path/segment/{i:04}"
                ))
            })
            .collect();
        let slice0 = DictValuesSlice::VarBinView {
            values: VarBinViewArray::from_iter_nullable_str(dict0_vals),
            validity: Mask::new_true(64),
        };
        let slice1 = DictValuesSlice::VarBinView {
            values: VarBinViewArray::from_iter_nullable_str(dict1_vals),
            validity: Mask::new_true(64),
        };

        // Worker 0 counts codes 0..64 (1 + code rows each).
        let mut c0 = SliceCodeCounter::default();
        c0.prepare_for_dict(64);
        let mut codes0: Vec<u32> = Vec::new();
        for code in 0..64_u32 {
            for _ in 0..=(code % 7) {
                codes0.push(code);
            }
        }
        c0.consume_tile(PrimitiveTile {
            values: &codes0,
            validity: TileValidity::AllValid,
        })
        .expect("consume c0");
        let mut w0 = DictGroupAccumulator::new(&aggs);
        w0.consume_live_codes(slice0.clone(), &c0, &source_field, None, None, None)
            .expect("w0 consume");
        assert_eq!(
            w0.keys().arena().allocated_bytes(),
            0,
            "worker 0 must allocate ZERO StringArena bytes for dictionary-origin long keys"
        );

        // Worker 1 counts reversed dictionary codes (so code `63 - i` is URL `i`).
        let mut c1 = SliceCodeCounter::default();
        c1.prepare_for_dict(64);
        let mut codes1: Vec<u32> = Vec::new();
        for code in 0..64_u32 {
            for _ in 0..2 {
                codes1.push(code);
            }
        }
        c1.consume_tile(PrimitiveTile {
            values: &codes1,
            validity: TileValidity::AllValid,
        })
        .expect("consume c1");
        let mut w1 = DictGroupAccumulator::new(&aggs);
        w1.consume_live_codes(slice1.clone(), &c1, &source_field, None, None, None)
            .expect("w1 consume");
        assert_eq!(
            w1.keys().arena().allocated_bytes(),
            0,
            "worker 1 must allocate ZERO StringArena bytes for dictionary-origin long keys"
        );

        // Cross-worker radix merge into `merged`: still ZERO StringArena bytes!
        let sources = vec![w0, w1];
        let mut selected: Vec<(u32, u32)> = Vec::new();
        for (s_idx, src) in sources.iter().enumerate() {
            for g in 0..src.len() {
                selected.push((
                    u32::try_from(s_idx).expect("s_idx"),
                    u32::try_from(g).expect("g"),
                ));
            }
        }
        let mut merged = DictGroupAccumulator::new(&aggs);
        merged
            .merge_selected_from(&sources, &selected)
            .expect("merge_selected_from");
        assert_eq!(merged.len(), 64, "cross-file identical URLs must coalesce");
        assert_eq!(
            merged.keys().arena().allocated_bytes(),
            0,
            "merge destination must allocate ZERO StringArena bytes for dictionary-origin long keys"
        );

        // Top-K compaction: still ZERO StringArena bytes!
        let pool = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
            16 * 1024 * 1024,
        ))));
        let pool_dyn: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
            Arc::clone(&pool) as Arc<_>;
        let mut res = FusedReservation::new("test_compact", &pool_dyn);
        let tk = DictTopKSpec {
            limit: 5,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let compact = merged
            .compact_to_top_k(tk, None, Some(&pool_dyn), &mut res)
            .expect("compact_to_top_k");
        assert_eq!(compact.len(), 5);
        assert_eq!(
            compact.keys().arena().allocated_bytes(),
            0,
            "Top-K compacted accumulator must allocate ZERO StringArena bytes"
        );
        drop(res);
        assert_eq!(pool.reserved(), 0);

        // Emit only winning 5 strings and verify exact URLs and counts.
        let batch = compact
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                Some(tk),
                None,
            )
            .expect("emit batch");
        assert_eq!(batch.num_rows(), 5);
        let emitted_counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");
        // Top URLs had `(code % 7 == 6) => 7` rows in w0 + `2` rows in w1 = 9.
        for r in 0..5 {
            assert_eq!(emitted_counts.value(r), 9);
        }

        // Forced identical 64-bit hash collision on two distinct >12 B dict
        // strings sharing the same 4-byte prefix must stay distinct with 0
        // StringArena bytes!
        let mut col_reg = DictRegistry::default();
        let col_slot = col_reg.register(slice0);
        let mut col_table = GroupKeyTable::new();
        let forced_hash = 0xDEAD_BEEF_CAFE_BABE_u64;
        let bytes_a = col_reg.bytes_of(col_slot, 10);
        let bytes_b = col_reg.bytes_of(col_slot, 11);
        assert_ne!(bytes_a, bytes_b);
        assert_eq!(&bytes_a[..4], &bytes_b[..4]);
        let (ga, new_a) =
            col_table
                .intern_dict_str_with_hash_lazy(bytes_a, forced_hash, 10, &col_reg, || col_slot);
        let (gb, new_b) =
            col_table
                .intern_dict_str_with_hash_lazy(bytes_b, forced_hash, 11, &col_reg, || col_slot);
        let (ga2, new_a2) =
            col_table
                .intern_dict_str_with_hash_lazy(bytes_a, forced_hash, 10, &col_reg, || col_slot);
        assert!(new_a && new_b && !new_a2);
        assert_ne!(
            ga, gb,
            "forced hash collision must never merge distinct dict keys"
        );
        assert_eq!(ga, ga2);
        assert_eq!(col_table.arena().allocated_bytes(), 0);
        let emitted_col = col_table
            .emit_arrow_column_selected(&DataType::Utf8, &[ga, gb], &col_reg)
            .expect("emit colliding dict keys");
        let emitted_str = emitted_col
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("StringArray");
        assert_eq!(emitted_str.value(0).as_bytes(), bytes_a);
        assert_eq!(emitted_str.value(1).as_bytes(), bytes_b);

        // Mixed DictStr vs Str forced hash collisions:
        // 1. Probing an existing DictStr with identical bytes as raw Str
        //    coalesces without allocating StringArena bytes.
        let (ga_raw, new_a_raw) = col_table.intern_bytes_with_hash(bytes_a, forced_hash, &col_reg);
        assert!(!new_a_raw && ga_raw == ga);
        assert_eq!(col_table.arena().allocated_bytes(), 0);
        // 2. Probing an existing DictStr with DIFFERENT bytes sharing the same
        //    forced hash inserts a distinct Str without coalescing.
        let bytes_c = b"https://zero-copy.example.com/raw-fallback/colliding-distinct-string";
        assert_eq!(&bytes_c[..4], &bytes_a[..4]);
        let (gc, new_c) = col_table.intern_bytes_with_hash(bytes_c, forced_hash, &col_reg);
        assert!(new_c && gc != ga && gc != gb);
        // 3. Probing an existing Str with identical bytes as DictStr coalesces.
        let dict_c_slice = DictValuesSlice::VarBinView {
            values: VarBinViewArray::from_iter_nullable_str([Some(
                std::str::from_utf8(bytes_c).expect("utf8"),
            )]),
            validity: Mask::new_true(1),
        };
        let slot_c = col_reg.register(dict_c_slice);
        let (gc_dict, new_c_dict) =
            col_table.intern_dict_str_with_hash_lazy(bytes_c, forced_hash, 0, &col_reg, || slot_c);
        assert!(!new_c_dict && gc_dict == gc);
        assert_eq!(col_table.len(), 3);
    }

    /// Non-cheatable proof (c): adaptive `front_light` chooses sparse vs dense
    /// ordered walk by touched density (`>= 25%`), and `countwalk` collapses
    /// adjacent equal derived-expression keys into single hash-table interns
    /// while preserving exact counts and deferred `MIN`/`MAX`.
    #[test]
    fn adaptive_front_light_sparse_vs_dense_walk_and_derived_key_run_collapse() {
        use std::collections::BTreeMap;

        use arrow::array::StringBuilder;
        use arrow::datatypes::Field;
        use arrow::record_batch::RecordBatch;
        use datafusion::error::Result as DataFusionResult;
        use datafusion::logical_expr::ColumnarValue;
        use datafusion::physical_expr::PhysicalExpr;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};
        use vortex::mask::Mask;

        /// Minimal deterministic prefix-extracting `PhysicalExpr` (`url[..22]`)
        /// to test adjacent equal-derived-key run collapse cleanly.
        #[derive(Debug, PartialEq, Eq, Hash)]
        struct Prefix22Expr;

        impl std::fmt::Display for Prefix22Expr {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "prefix22(col0)")
            }
        }

        impl PhysicalExpr for Prefix22Expr {
            fn data_type(&self, _input_schema: &Schema) -> DataFusionResult<DataType> {
                Ok(DataType::Utf8)
            }

            fn nullable(&self, _input_schema: &Schema) -> DataFusionResult<bool> {
                Ok(true)
            }

            fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
                let arr = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("StringArray");
                let mut builder = StringBuilder::with_capacity(arr.len(), arr.len() * 22);
                for i in 0..arr.len() {
                    if arr.is_null(i) {
                        builder.append_null();
                    } else {
                        let s = arr.value(i);
                        builder.append_value(&s[..s.len().min(22)]);
                    }
                }
                Ok(ColumnarValue::Array(Arc::new(builder.finish())))
            }

            fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
                Vec::new()
            }

            fn with_new_children(
                self: Arc<Self>,
                _children: Vec<Arc<dyn PhysicalExpr>>,
            ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
                Ok(self)
            }

            fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "prefix22(col0)")
            }
        }

        // Build a sorted 200-entry dictionary: 5 hosts × 40 paths each.
        // Every URL under host `h` shares the exact 22-byte prefix
        // `"https://host-0{h}.com/"`.
        let mut entries: Vec<Option<String>> = Vec::with_capacity(200);
        for h in 0..5_usize {
            for p in 0..40_usize {
                entries.push(Some(format!(
                    "https://host-{h:02}.com/path/{p:04}/resource"
                )));
            }
        }
        let dict_slice = DictValuesSlice::VarBinView {
            values: VarBinViewArray::from_iter_nullable_str(entries),
            validity: Mask::new_true(200),
        };
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        let aggs = vec![
            DictGroupAggKind::CountStar,
            DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8,
            },
            DictGroupAggKind::MaxSameCol {
                data_type: DataType::Utf8,
            },
        ];

        // 1. Sparse pass: touch only 10 of 200 codes (5% < 25%).
        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(200);
        let sparse_codes: Vec<u32> = (0..10_u32).map(|i| i * 20).collect();
        counter
            .consume_tile(PrimitiveTile {
                values: &sparse_codes,
                validity: TileValidity::AllValid,
            })
            .expect("sparse consume");
        assert_eq!(counter.active_dict_len(), 200);
        assert!(!counter.is_dense(), "5% density must stay in sparse mode");
        assert_eq!(counter.touched().len(), 10);

        let mut direct_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        direct_acc
            .consume_live_codes(
                dict_slice.clone(),
                &counter,
                &source_field,
                None,
                None,
                None,
            )
            .expect("sparse flush");
        assert_eq!(direct_acc.walk_mode_counts(), (0, 1));
        counter.clear_touched();

        // 2. Dense pass with derived `Prefix22Expr`: touch 160 of 200 codes
        // (80% >= 25%, 32 codes per host). Dense ordered walk visits codes in
        // sorted order, so all 32 codes per host collapse into 1 run -> 5
        // total hash-table interns instead of 160!
        let mut dense_codes: Vec<u32> = Vec::new();
        for h in 0..5_u32 {
            for p in 0..32_u32 {
                let code = h * 40 + p;
                dense_codes.push(code);
                dense_codes.push(code); // 2 rows per live code
            }
        }
        counter
            .consume_tile(PrimitiveTile {
                values: &dense_codes,
                validity: TileValidity::AllValid,
            })
            .expect("dense consume");
        assert!(counter.is_dense(), "80% density must activate dense mode");
        assert_eq!(counter.live_code_count(), 160);
        assert!(
            counter.touched().len() < 160,
            "dense mode must stop pushing to touched list once threshold is crossed"
        );

        let expr: Arc<dyn PhysicalExpr> = Arc::new(Prefix22Expr);
        let mut derived_acc = DictGroupAccumulator::new(&aggs);
        derived_acc
            .consume_live_codes(dict_slice, &counter, &source_field, Some(&expr), None, None)
            .expect("dense derived flush");
        assert_eq!(derived_acc.walk_mode_counts(), (1, 0));
        assert_eq!(
            derived_acc.derived_key_interns(),
            5,
            "160 live codes across 5 contiguous host prefixes must collapse to exactly 5 hash-table interns"
        );
        counter.clear_touched();
        assert!(!counter.has_pending());
        // Verify dense clear zeroed every slot cleanly.
        assert!(counter.counts().iter().all(|&c| c == 0));

        // Verify exact counts and deferred MIN/MAX per host group.
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("host", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
            Field::new("mn", DataType::Utf8, true),
            Field::new("mx", DataType::Utf8, true),
        ]));
        let batch = derived_acc
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit derived");
        assert_eq!(batch.num_rows(), 5);
        let host_col = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("host");
        let cnt_col = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");
        let min_col = batch
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("min");
        let max_col = batch
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("max");
        let mut results: BTreeMap<String, (i64, String, String)> = BTreeMap::new();
        for r in 0..batch.num_rows() {
            results.insert(
                host_col.value(r).to_owned(),
                (
                    cnt_col.value(r),
                    min_col.value(r).to_owned(),
                    max_col.value(r).to_owned(),
                ),
            );
        }
        for h in 0..5_usize {
            let prefix = format!("https://host-{h:02}.com/pa");
            let (cnt, mn, mx) = results.get(&prefix).expect("host group present");
            assert_eq!(*cnt, 64);
            assert_eq!(mn, &format!("https://host-{h:02}.com/path/0000/resource"));
            assert_eq!(mx, &format!("https://host-{h:02}.com/path/0031/resource"));
        }
    }

    /// Proves that both `consume_live_codes_with_reservation` and
    /// `consume_fallback_arrow_with_reservation` use expression-aware
    /// [`DerivedExprChunkEstimator`] on `concat(col, <64 KiB literal>)` under a
    /// 2 MiB pool to:
    /// 1. Dynamically bound `chunk_rows` so every `evaluate` call stays
    ///    strictly within the 2 MiB pool (`max_eval_bytes <= 2 MiB`,
    ///    `max_batch_rows < DERIVED_EXPR_CHUNK_ROWS`) rather than overrunning
    ///    with a 256-row (16 MiB) chunk 0; and
    /// 2. Reject with `ResourcesExhausted` BEFORE `evaluate` is ever invoked
    ///    (`eval_calls == 0`) when remaining pool headroom cannot admit even a
    ///    single 64 KiB expanded row + arena slab, settling `pool.reserved()`
    ///    to `0`.
    #[test]
    fn expanding_derived_concat_evaluates_in_bounded_chunks_and_rejects_before_unbounded_eval() {
        use std::fmt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use arrow::array::ArrayRef;
        use arrow::record_batch::RecordBatch;
        use datafusion::error::{DataFusionError, Result as DataFusionResult};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::logical_expr::{ColumnarValue, ScalarUDF};
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;
        use vortex::mask::Mask;

        use super::DERIVED_EXPR_CHUNK_ROWS;
        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;

        #[derive(Debug)]
        struct BoundedEvalProbeExpr {
            inner: Arc<dyn PhysicalExpr>,
            eval_calls: Arc<AtomicUsize>,
            max_batch_rows: Arc<AtomicUsize>,
            total_evaluated_rows: Arc<AtomicUsize>,
            max_eval_bytes: Arc<AtomicUsize>,
        }

        impl fmt::Display for BoundedEvalProbeExpr {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "probe({})", self.inner)
            }
        }

        impl PartialEq for BoundedEvalProbeExpr {
            fn eq(&self, other: &Self) -> bool {
                Arc::ptr_eq(&self.inner, &other.inner)
            }
        }
        impl Eq for BoundedEvalProbeExpr {}
        impl std::hash::Hash for BoundedEvalProbeExpr {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                Arc::as_ptr(&self.inner).hash(state);
            }
        }

        impl PhysicalExpr for BoundedEvalProbeExpr {
            fn data_type(&self, input_schema: &Schema) -> DataFusionResult<DataType> {
                self.inner.data_type(input_schema)
            }

            fn nullable(&self, input_schema: &Schema) -> DataFusionResult<bool> {
                self.inner.nullable(input_schema)
            }

            fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
                let rows = batch.num_rows();
                self.eval_calls.fetch_add(1, Ordering::Relaxed);
                self.max_batch_rows.fetch_max(rows, Ordering::Relaxed);
                self.total_evaluated_rows.fetch_add(rows, Ordering::Relaxed);
                let out = self.inner.evaluate(batch)?;
                if let ColumnarValue::Array(ref arr) = out {
                    self.max_eval_bytes
                        .fetch_max(arr.get_array_memory_size(), Ordering::Relaxed);
                }
                Ok(out)
            }

            fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
                vec![&self.inner]
            }

            fn with_new_children(
                self: Arc<Self>,
                children: Vec<Arc<dyn PhysicalExpr>>,
            ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
                Ok(Arc::new(Self {
                    inner: Arc::clone(&children[0]),
                    eval_calls: Arc::clone(&self.eval_calls),
                    max_batch_rows: Arc::clone(&self.max_batch_rows),
                    total_evaluated_rows: Arc::clone(&self.total_evaluated_rows),
                    max_eval_bytes: Arc::clone(&self.max_eval_bytes),
                }))
            }

            fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.inner.fmt_sql(f)
            }
        }

        let total_rows = 2_048_usize;
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        // 64 KiB literal suffix: an expression-unaware 256-row chunk 0 would
        // allocate ~16 MiB in a single `evaluate` call under a 2 MiB pool.
        let suffix = "x".repeat(64 * 1024);
        let concat_udf: Arc<ScalarUDF> = datafusion::functions::string::concat();
        let concat_inner: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "concat",
            concat_udf,
            vec![
                Arc::new(Column::new("url", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(suffix)))),
            ],
            Arc::new(Field::new("concat_url", DataType::Utf8, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));

        let tight_limit = 2 * 1024 * 1024;
        // Leaves 512 KiB of headroom in the 2 MiB pool: enough for an
        // expression-unaware estimator (~7 KiB) to erroneously invoke
        // `evaluate`, while expression-aware pre-admission knows >= 64 KiB/row
        // + initial arena slab exceeds headroom even for 1 row (`eval_calls == 0`).
        let zero_eval_external_bytes = 1_536 * 1024;

        let make_dict_fixture = || {
            let dict_vals =
                VarBinViewArray::from_iter_str((0..total_rows).map(|i| format!("{i:04}")));
            let dict_slice = DictValuesSlice::VarBinView {
                values: dict_vals,
                validity: Mask::new_true(total_rows),
            };
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(total_rows);
            let codes: Vec<u32> = (0..total_rows)
                .map(|i| u32::try_from(i).expect("code fits u32"))
                .collect();
            counter
                .consume_tile(PrimitiveTile {
                    values: &codes,
                    validity: TileValidity::AllValid,
                })
                .expect("consume tile");
            (dict_slice, counter)
        };

        let source_array: ArrayRef = Arc::new(StringArray::from(
            (0..total_rows)
                .map(|i| format!("{i:04}"))
                .collect::<Vec<_>>(),
        ));

        // 1a. Dictionary live-code path under 2 MiB pool (zero overrun).
        {
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let max_rows = Arc::new(AtomicUsize::new(0));
            let eval_rows = Arc::new(AtomicUsize::new(0));
            let max_eval_bytes = Arc::new(AtomicUsize::new(0));
            let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
                inner: Arc::clone(&concat_inner),
                eval_calls: Arc::clone(&eval_calls),
                max_batch_rows: Arc::clone(&max_rows),
                total_evaluated_rows: Arc::clone(&eval_rows),
                max_eval_bytes: Arc::clone(&max_eval_bytes),
            });
            let (dict_slice, counter) = make_dict_fixture();
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
            {
                let mut res = FusedReservation::new("test-chunked-dict-concat-64k", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let ctx = DictFlushCtx {
                    source_field: &source_field,
                    key_expr: Some(&probe_expr),
                    work_diag: None,
                    cancel: None,
                };
                let err = acc
                    .consume_live_codes_with_reservation(
                        dict_slice,
                        &counter,
                        &ctx,
                        Some((&mut res, 0)),
                    )
                    .expect_err("64 KiB concat over 2,048 live codes must hit 2 MiB pool");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted, got {err:?}"
                );
            }
            assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
            assert!(
                max_rows.load(Ordering::Relaxed) < DERIVED_EXPR_CHUNK_ROWS,
                "expression-aware dynamic chunking must shrink chunk_rows below {DERIVED_EXPR_CHUNK_ROWS}, got {}",
                max_rows.load(Ordering::Relaxed)
            );
            assert!(
                max_eval_bytes.load(Ordering::Relaxed) <= tight_limit,
                "single live-code evaluate output ({}) exceeded 2 MiB pool ({tight_limit})",
                max_eval_bytes.load(Ordering::Relaxed)
            );
            assert!(
                eval_rows.load(Ordering::Relaxed) < total_rows,
                "pre-eval chunk admission must stop before evaluating all {total_rows} live codes (evaluated={})",
                eval_rows.load(Ordering::Relaxed)
            );
        }

        // 1b. Dictionary live-code path: chunk-0 pre-admission rejects BEFORE
        // `evaluate` is ever invoked (`eval_calls == 0`).
        {
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let max_rows = Arc::new(AtomicUsize::new(0));
            let eval_rows = Arc::new(AtomicUsize::new(0));
            let max_eval_bytes = Arc::new(AtomicUsize::new(0));
            let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
                inner: Arc::clone(&concat_inner),
                eval_calls: Arc::clone(&eval_calls),
                max_batch_rows: Arc::clone(&max_rows),
                total_evaluated_rows: Arc::clone(&eval_rows),
                max_eval_bytes: Arc::clone(&max_eval_bytes),
            });
            let (dict_slice, counter) = make_dict_fixture();
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
            {
                let mut res = FusedReservation::new("test-chunk0-reject-dict-64k", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let ctx = DictFlushCtx {
                    source_field: &source_field,
                    key_expr: Some(&probe_expr),
                    work_diag: None,
                    cancel: None,
                };
                let err = acc
                    .consume_live_codes_with_reservation(
                        dict_slice,
                        &counter,
                        &ctx,
                        Some((&mut res, zero_eval_external_bytes)),
                    )
                    .expect_err("tight headroom must reject chunk 0 before evaluate");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted, got {err:?}"
                );
            }
            assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
            assert_eq!(
                eval_calls.load(Ordering::Relaxed),
                0,
                "live-code chunk-0 pre-admission must fire BEFORE evaluate is invoked"
            );
            assert_eq!(eval_rows.load(Ordering::Relaxed), 0);
        }

        // 2a. Fallback Arrow path under 2 MiB pool (zero overrun).
        {
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let max_rows = Arc::new(AtomicUsize::new(0));
            let eval_rows = Arc::new(AtomicUsize::new(0));
            let max_eval_bytes = Arc::new(AtomicUsize::new(0));
            let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
                inner: Arc::clone(&concat_inner),
                eval_calls: Arc::clone(&eval_calls),
                max_batch_rows: Arc::clone(&max_rows),
                total_evaluated_rows: Arc::clone(&eval_rows),
                max_eval_bytes: Arc::clone(&max_eval_bytes),
            });
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
            {
                let mut res = FusedReservation::new("test-chunked-fallback-concat-64k", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let ctx = DictFlushCtx {
                    source_field: &source_field,
                    key_expr: Some(&probe_expr),
                    work_diag: None,
                    cancel: None,
                };
                let err = acc
                    .consume_fallback_arrow_with_reservation(
                        &source_array,
                        None,
                        &ctx,
                        Some((&mut res, 0)),
                    )
                    .expect_err("64 KiB concat over 2,048 fallback rows must hit 2 MiB pool");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted, got {err:?}"
                );
            }
            assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
            assert!(
                max_rows.load(Ordering::Relaxed) < DERIVED_EXPR_CHUNK_ROWS,
                "expression-aware dynamic chunking must shrink fallback chunk_rows below {DERIVED_EXPR_CHUNK_ROWS}, got {}",
                max_rows.load(Ordering::Relaxed)
            );
            assert!(
                max_eval_bytes.load(Ordering::Relaxed) <= tight_limit,
                "single fallback evaluate output ({}) exceeded 2 MiB pool ({tight_limit})",
                max_eval_bytes.load(Ordering::Relaxed)
            );
            assert!(
                eval_rows.load(Ordering::Relaxed) < total_rows,
                "pre-eval chunk admission must stop before evaluating all {total_rows} fallback rows (evaluated={})",
                eval_rows.load(Ordering::Relaxed)
            );
        }

        // 2b. Fallback Arrow path: chunk-0 pre-admission rejects BEFORE
        // `evaluate` is ever invoked (`eval_calls == 0`).
        {
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let max_rows = Arc::new(AtomicUsize::new(0));
            let eval_rows = Arc::new(AtomicUsize::new(0));
            let max_eval_bytes = Arc::new(AtomicUsize::new(0));
            let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(BoundedEvalProbeExpr {
                inner: Arc::clone(&concat_inner),
                eval_calls: Arc::clone(&eval_calls),
                max_batch_rows: Arc::clone(&max_rows),
                total_evaluated_rows: Arc::clone(&eval_rows),
                max_eval_bytes: Arc::clone(&max_eval_bytes),
            });
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
            {
                let mut res = FusedReservation::new("test-chunk0-reject-fallback-64k", &pool);
                let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                let ctx = DictFlushCtx {
                    source_field: &source_field,
                    key_expr: Some(&probe_expr),
                    work_diag: None,
                    cancel: None,
                };
                let err = acc
                    .consume_fallback_arrow_with_reservation(
                        &source_array,
                        None,
                        &ctx,
                        Some((&mut res, zero_eval_external_bytes)),
                    )
                    .expect_err("tight headroom must reject fallback chunk 0 before evaluate");
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted, got {err:?}"
                );
            }
            assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
            assert_eq!(
                eval_calls.load(Ordering::Relaxed),
                0,
                "fallback chunk-0 pre-admission must fire BEFORE evaluate is invoked"
            );
            assert_eq!(eval_rows.load(Ordering::Relaxed), 0);
        }
    }

    /// Verifies that `expr_static_row_bound` scales `lpad`/`rpad` character
    /// target lengths by the fill literal's maximum UTF-8 character byte width
    /// (and conservatively `4` bytes/char when the fill argument is
    /// non-constant), and that both live-code and fallback paths reject
    /// `lpad(col, 1_048_576, '😀')` and `rpad(col, 1_048_576, '😀')` under a
    /// 3 MiB pool BEFORE invoking `evaluate` (`eval_calls == 0`).
    #[test]
    fn multibyte_lpad_and_rpad_reject_before_eval_on_live_code_and_fallback_paths() {
        use std::fmt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use arrow::array::ArrayRef;
        use arrow::record_batch::RecordBatch;
        use datafusion::error::{DataFusionError, Result as DataFusionResult};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::logical_expr::{ColumnarValue, ScalarUDF};
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;
        use vortex::mask::Mask;

        use super::expr_static_row_bound;
        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;

        #[derive(Debug)]
        struct EvalCountProbeExpr {
            inner: Arc<dyn PhysicalExpr>,
            eval_calls: Arc<AtomicUsize>,
        }

        impl fmt::Display for EvalCountProbeExpr {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "probe({})", self.inner)
            }
        }

        impl PartialEq for EvalCountProbeExpr {
            fn eq(&self, other: &Self) -> bool {
                Arc::ptr_eq(&self.inner, &other.inner)
            }
        }
        impl Eq for EvalCountProbeExpr {}
        impl std::hash::Hash for EvalCountProbeExpr {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                Arc::as_ptr(&self.inner).hash(state);
            }
        }

        impl PhysicalExpr for EvalCountProbeExpr {
            fn data_type(&self, input_schema: &Schema) -> DataFusionResult<DataType> {
                self.inner.data_type(input_schema)
            }

            fn nullable(&self, input_schema: &Schema) -> DataFusionResult<bool> {
                self.inner.nullable(input_schema)
            }

            fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
                self.eval_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.evaluate(batch)
            }

            fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
                vec![&self.inner]
            }

            fn with_new_children(
                self: Arc<Self>,
                children: Vec<Arc<dyn PhysicalExpr>>,
            ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
                Ok(Arc::new(Self {
                    inner: Arc::clone(&children[0]),
                    eval_calls: Arc::clone(&self.eval_calls),
                }))
            }

            fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.inner.fmt_sql(f)
            }
        }

        let target_chars: i64 = 1_048_576;
        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));

        let build_pad_expr = |name: &str,
                              udf: Arc<ScalarUDF>,
                              fill: Arc<dyn PhysicalExpr>|
         -> Arc<dyn PhysicalExpr> {
            Arc::new(ScalarFunctionExpr::new(
                name,
                udf,
                vec![
                    Arc::new(Column::new("url", 0)),
                    Arc::new(Literal::new(ScalarValue::Int64(Some(target_chars)))),
                    fill,
                ],
                Arc::new(Field::new(name, DataType::Utf8, true)),
                Arc::new(datafusion::config::ConfigOptions::default()),
            ))
        };

        let lpad_emoji = build_pad_expr(
            "lpad",
            datafusion::functions::unicode::lpad(),
            Arc::new(Literal::new(ScalarValue::Utf8(Some("😀".to_owned())))),
        );
        let rpad_emoji = build_pad_expr(
            "rpad",
            datafusion::functions::unicode::rpad(),
            Arc::new(Literal::new(ScalarValue::Utf8(Some("😀".to_owned())))),
        );
        let lpad_ascii = build_pad_expr(
            "lpad",
            datafusion::functions::unicode::lpad(),
            Arc::new(Literal::new(ScalarValue::Utf8(Some("x".to_owned())))),
        );
        let lpad_dynamic_fill = build_pad_expr(
            "lpad",
            datafusion::functions::unicode::lpad(),
            Arc::new(Column::new("url", 0)),
        );

        let (_, emoji_lpad_const) = expr_static_row_bound(lpad_emoji.as_ref());
        let (_, emoji_rpad_const) = expr_static_row_bound(rpad_emoji.as_ref());
        let (_, ascii_lpad_const) = expr_static_row_bound(lpad_ascii.as_ref());
        let (_, dynamic_lpad_const) = expr_static_row_bound(lpad_dynamic_fill.as_ref());
        assert!(
            emoji_lpad_const >= 4 * 1024 * 1024,
            "lpad(col, 1_048_576, '😀') must estimate >= 4 MiB, got {emoji_lpad_const}"
        );
        assert!(
            emoji_rpad_const >= 4 * 1024 * 1024,
            "rpad(col, 1_048_576, '😀') must estimate >= 4 MiB, got {emoji_rpad_const}"
        );
        assert_eq!(
            ascii_lpad_const, 1_048_576,
            "ASCII fill lpad(col, 1_048_576, 'x') must stay exact at 1 MiB"
        );
        assert!(
            dynamic_lpad_const >= 4 * 1024 * 1024,
            "non-constant fill lpad(col, 1_048_576, col) must conservatively estimate >= 4 MiB, got {dynamic_lpad_const}"
        );

        // 3 MiB pool sits strictly above the naive 1 MiB ASCII char-count bound
        // and strictly below the actual 4 MiB UTF-8 byte expansion.
        let pool_limit = 3 * 1024 * 1024;
        let source_array: ArrayRef = Arc::new(StringArray::from(vec!["a", "b"]));

        for (label, inner) in [
            ("lpad_emoji", lpad_emoji),
            ("rpad_emoji", rpad_emoji),
            ("lpad_dynamic_fill", lpad_dynamic_fill),
        ] {
            // Live-code path: must refuse BEFORE invoking `evaluate`.
            {
                let eval_calls = Arc::new(AtomicUsize::new(0));
                let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(EvalCountProbeExpr {
                    inner: Arc::clone(&inner),
                    eval_calls: Arc::clone(&eval_calls),
                });
                let dict_vals = VarBinViewArray::from_iter_str(["a", "b"]);
                let dict_slice = DictValuesSlice::VarBinView {
                    values: dict_vals,
                    validity: Mask::new_true(2),
                };
                let mut counter = SliceCodeCounter::default();
                counter.prepare_for_dict(2);
                let codes = [0_u32, 1_u32];
                counter
                    .consume_tile(PrimitiveTile {
                        values: &codes,
                        validity: TileValidity::AllValid,
                    })
                    .expect("consume tile");

                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
                {
                    let mut res = FusedReservation::new("test-multibyte-pad-live", &pool);
                    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                    let ctx = DictFlushCtx {
                        source_field: &source_field,
                        key_expr: Some(&probe_expr),
                        work_diag: None,
                        cancel: None,
                    };
                    let err = acc
                        .consume_live_codes_with_reservation(
                            dict_slice,
                            &counter,
                            &ctx,
                            Some((&mut res, 0)),
                        )
                        .expect_err("3 MiB pool must refuse 4 MiB multibyte pad on live-code path");
                    assert!(
                        matches!(err, DataFusionError::ResourcesExhausted(_)),
                        "{label} live-code: expected ResourcesExhausted, got {err:?}"
                    );
                }
                assert_eq!(
                    pool.reserved(),
                    0,
                    "{label} live-code pool must settle to 0"
                );
                assert_eq!(
                    eval_calls.load(Ordering::Relaxed),
                    0,
                    "{label} live-code must reject BEFORE invoking evaluate"
                );
            }

            // Fallback Arrow path: must refuse BEFORE invoking `evaluate`.
            {
                let eval_calls = Arc::new(AtomicUsize::new(0));
                let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(EvalCountProbeExpr {
                    inner: Arc::clone(&inner),
                    eval_calls: Arc::clone(&eval_calls),
                });
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pool_limit));
                {
                    let mut res = FusedReservation::new("test-multibyte-pad-fallback", &pool);
                    let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
                    let ctx = DictFlushCtx {
                        source_field: &source_field,
                        key_expr: Some(&probe_expr),
                        work_diag: None,
                        cancel: None,
                    };
                    let err = acc
                        .consume_fallback_arrow_with_reservation(
                            &source_array,
                            None,
                            &ctx,
                            Some((&mut res, 0)),
                        )
                        .expect_err("3 MiB pool must refuse 4 MiB multibyte pad on fallback path");
                    assert!(
                        matches!(err, DataFusionError::ResourcesExhausted(_)),
                        "{label} fallback: expected ResourcesExhausted, got {err:?}"
                    );
                }
                assert_eq!(pool.reserved(), 0, "{label} fallback pool must settle to 0");
                assert_eq!(
                    eval_calls.load(Ordering::Relaxed),
                    0,
                    "{label} fallback must reject BEFORE invoking evaluate"
                );
            }
        }
    }

    /// Verifies that `consume_null_rows` applies [`DerivedExprChunkEstimator`]
    /// pre-evaluation admission BEFORE calling `evaluate` on an all-NULL
    /// dictionary with `concat(col, <large literal>)`, rejecting with
    /// `ResourcesExhausted` and `eval_calls == 0` while settling the pool to `0`.
    #[test]
    fn all_null_dictionary_derived_concat_rejects_before_eval() {
        use std::fmt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use arrow::record_batch::RecordBatch;
        use datafusion::error::{DataFusionError, Result as DataFusionResult};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::logical_expr::{ColumnarValue, ScalarUDF};
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;
        use vortex::mask::Mask;

        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;

        #[derive(Debug)]
        struct NullEvalProbeExpr {
            inner: Arc<dyn PhysicalExpr>,
            eval_calls: Arc<AtomicUsize>,
        }

        impl fmt::Display for NullEvalProbeExpr {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "probe({})", self.inner)
            }
        }

        impl PartialEq for NullEvalProbeExpr {
            fn eq(&self, other: &Self) -> bool {
                Arc::ptr_eq(&self.inner, &other.inner)
            }
        }
        impl Eq for NullEvalProbeExpr {}
        impl std::hash::Hash for NullEvalProbeExpr {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                Arc::as_ptr(&self.inner).hash(state);
            }
        }

        impl PhysicalExpr for NullEvalProbeExpr {
            fn data_type(&self, input_schema: &Schema) -> DataFusionResult<DataType> {
                self.inner.data_type(input_schema)
            }

            fn nullable(&self, input_schema: &Schema) -> DataFusionResult<bool> {
                self.inner.nullable(input_schema)
            }

            fn evaluate(&self, batch: &RecordBatch) -> DataFusionResult<ColumnarValue> {
                self.eval_calls.fetch_add(1, Ordering::Relaxed);
                self.inner.evaluate(batch)
            }

            fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
                vec![&self.inner]
            }

            fn with_new_children(
                self: Arc<Self>,
                children: Vec<Arc<dyn PhysicalExpr>>,
            ) -> DataFusionResult<Arc<dyn PhysicalExpr>> {
                Ok(Arc::new(Self {
                    inner: Arc::clone(&children[0]),
                    eval_calls: Arc::clone(&self.eval_calls),
                }))
            }

            fn fmt_sql(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.inner.fmt_sql(f)
            }
        }

        let source_field = Arc::new(Field::new("url", DataType::Utf8, true));
        // 2 MiB literal suffix: `concat(NULL, <2 MiB literal>)` returns the
        // 2 MiB literal, so evaluating before pre-admission would allocate 2 MiB
        // past the 1 MiB pool.
        let large_literal = "z".repeat(2 * 1024 * 1024);
        let concat_udf: Arc<ScalarUDF> = datafusion::functions::string::concat();
        let concat_inner: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "concat",
            concat_udf,
            vec![
                Arc::new(Column::new("url", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(large_literal)))),
            ],
            Arc::new(Field::new("concat_url", DataType::Utf8, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));

        let eval_calls = Arc::new(AtomicUsize::new(0));
        let probe_expr: Arc<dyn PhysicalExpr> = Arc::new(NullEvalProbeExpr {
            inner: concat_inner,
            eval_calls: Arc::clone(&eval_calls),
        });

        // All-NULL dictionary slice: 0 live non-null codes, 16 NULL rows.
        let dict_vals = VarBinViewArray::from_iter_nullable_str([None::<&str>; 2]);
        let dict_slice = DictValuesSlice::VarBinView {
            values: dict_vals,
            validity: Mask::new_false(2),
        };
        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(2);
        let codes = [0_u32; 16];
        counter
            .consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllNull,
            })
            .expect("consume all-null tile");

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        {
            let mut res = FusedReservation::new("test-all-null-dict-concat", &pool);
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            let ctx = DictFlushCtx {
                source_field: &source_field,
                key_expr: Some(&probe_expr),
                work_diag: None,
                cancel: None,
            };
            let err = acc
                .consume_live_codes_with_reservation(
                    dict_slice,
                    &counter,
                    &ctx,
                    Some((&mut res, 0)),
                )
                .expect_err("1 MiB pool must refuse 2 MiB concat on all-NULL dictionary");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(pool.reserved(), 0, "pool must settle to 0 on drop");
        assert_eq!(
            eval_calls.load(Ordering::Relaxed),
            0,
            "consume_null_rows must pre-admit and reject BEFORE invoking evaluate"
        );
    }

    /// Verifies dense and sparse live-code flushes over a cache-resident
    /// `RetainedFlatDict::Cached` reuse cached `entry_hashes()` with ZERO
    /// `GroupKeyTable::hash_computations()` while producing exact group counts.
    #[test]
    fn cached_flat_dict_reuses_entry_hashes_with_zero_rehash_dense_and_sparse() {
        use crate::storage::file_cache::{
            CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, ObjectIdentity,
            RetainedFlatDict,
        };

        let cache = ImmutableFileCache::new(4 << 20, None);
        let key = FlatDictKey {
            tenant_id: wyrd_spec::DataTenantId::new_v7(),
            object: ObjectIdentity::from_path("warehouse/hits/rehash_test.vortex", None),
            col_id: 7,
            dict_slice_id: 0,
        };
        let n = 64_usize;
        let strings: Vec<String> = (0..n)
            .map(|i| format!("https://zero-rehash.example.com/page/{i:04}"))
            .collect();
        let mut offsets = vec![0_u32];
        let mut bytes = Vec::new();
        for s in &strings {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
        }
        let CacheOutcome::Cached(entry) = cache
            .get_or_insert_flat_dict_cancellable(key, 8192, None, || {
                Ok::<_, ()>(FlatDict {
                    offsets: vortex::buffer::Buffer::from(offsets),
                    bytes,
                    is_sorted: true,
                    empty_code: None,
                    is_binary: false,
                })
            })
            .expect("cache flat dict")
        else {
            panic!("expected cached FlatDict");
        };
        let slice = DictValuesSlice::Flat(RetainedFlatDict::Cached(entry));
        let source_field = Arc::new(Field::new("url", DataType::Utf8, false));

        // 1. Dense flush (all 64 codes touched -> dense path).
        let mut dense_counter = SliceCodeCounter::default();
        dense_counter.prepare_for_dict(n);
        let all_codes: Vec<u32> = (0..n)
            .map(|i| u32::try_from(i).expect("code fits u32"))
            .collect();
        dense_counter
            .consume_tile(PrimitiveTile {
                values: &all_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume dense tile");
        let mut dense_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        dense_acc
            .consume_live_codes(
                slice.clone(),
                &dense_counter,
                &source_field,
                None,
                None,
                None,
            )
            .expect("dense flush");
        assert_eq!(dense_acc.len(), n);
        assert_eq!(
            dense_acc.keys().hash_computations(),
            0,
            "dense flush over cached FlatDict must perform zero per-query re-hashes"
        );

        // 2. Sparse flush (only 3 codes touched -> sparse path).
        let mut sparse_counter = SliceCodeCounter::default();
        sparse_counter.prepare_for_dict(n);
        let sparse_codes = [2_u32, 17, 63, 17];
        sparse_counter
            .consume_tile(PrimitiveTile {
                values: &sparse_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume sparse tile");
        let mut sparse_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        sparse_acc
            .consume_live_codes(slice, &sparse_counter, &source_field, None, None, None)
            .expect("sparse flush");
        assert_eq!(sparse_acc.len(), 3);
        assert_eq!(
            sparse_acc.keys().hash_computations(),
            0,
            "sparse flush over cached FlatDict must perform zero per-query re-hashes"
        );
    }

    /// Verifies [`MergeSlotRemapScratch`] reuses one flat allocation across
    /// multiple partition merges and `estimate_reused_dest_bytes_cancellable`
    /// sizes registry footprint from participating dictionaries only.
    #[test]
    fn merge_slot_remap_scratch_reuses_allocation_and_sizes_participating_dicts_only() {
        use vortex::mask::Mask;

        use super::MergeSlotRemapScratch;

        let source_field = Arc::new(Field::new("url", DataType::Utf8, false));
        let make_dict_acc = |prefix: &str, count: usize| {
            let vals: Vec<Option<String>> = (0..count)
                .map(|i| Some(format!("{prefix}-{i:04}-{}", "x".repeat(64))))
                .collect();
            let slice = DictValuesSlice::VarBinView {
                values: VarBinViewArray::from_iter_nullable_str(vals),
                validity: Mask::new_true(count),
            };
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(count);
            let codes: Vec<u32> = (0..count)
                .map(|i| u32::try_from(i).expect("code fits u32"))
                .collect();
            counter
                .consume_tile(PrimitiveTile {
                    values: &codes,
                    validity: TileValidity::AllValid,
                })
                .expect("consume codes");
            let mut acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
            acc.consume_live_codes(slice, &counter, &source_field, None, None, None)
                .expect("consume live codes");
            acc
        };

        // Two sources: source 0 has a small dict (8 entries), source 1 has a
        // much larger VarBinView dict (512 entries).
        let src0 = make_dict_acc("small", 8);
        let src1 = make_dict_acc("large", 512);
        let large_dict_bytes = src1.registry().varbinview_bytes();
        assert!(large_dict_bytes > 32_000);
        let sources = [src0, src1];

        let mut scratch = MergeSlotRemapScratch::default();
        scratch.prepare(&sources);
        let scratch_ptr_before = scratch.slots.as_ptr();
        let scratch_bytes_before = scratch.allocated_bytes();

        let mut dest = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);

        // Partition 1 touches ONLY source 0 -> estimate must NOT charge source 1's large dict.
        let part0: Vec<(u32, u32)> = (0..8).map(|g| (0, g)).collect();
        let (est_part0, _) = dest
            .estimate_reused_dest_bytes_cancellable(&sources, &part0, &mut scratch, None)
            .expect("estimate part0");
        assert!(
            est_part0 < large_dict_bytes,
            "partition touching only src0 ({est_part0} B) must not charge src1's unreferenced dict ({large_dict_bytes} B)"
        );
        dest.merge_selected_from_cancellable_with_scratch(&sources, &part0, &mut scratch, None)
            .expect("merge part0");
        assert_eq!(dest.len(), 8);
        dest.clear_retain_capacity();

        // Partition 2 touches source 1 -> reuses exact same scratch buffer.
        let part1: Vec<(u32, u32)> = (0..8).map(|g| (1, g)).collect();
        let (est_part1, _) = dest
            .estimate_reused_dest_bytes_cancellable(&sources, &part1, &mut scratch, None)
            .expect("estimate part1");
        assert!(
            est_part1 >= large_dict_bytes,
            "partition touching src1 ({est_part1} B) must include src1's participating dict ({large_dict_bytes} B)"
        );
        dest.merge_selected_from_cancellable_with_scratch(&sources, &part1, &mut scratch, None)
            .expect("merge part1");
        assert_eq!(dest.len(), 8);

        assert_eq!(
            scratch.slots.as_ptr(),
            scratch_ptr_before,
            "MergeSlotRemapScratch must reuse its single flat allocation across partitions"
        );
        assert_eq!(scratch.allocated_bytes(), scratch_bytes_before);
    }

    /// Extracts Top-K candidates from one ingested [`CompactHashBucketTable`]
    /// partition and reduces/renders final winners through the live
    /// [`reduce_and_emit_compact_top_k_candidates`] pipeline.
    fn resolve_single_partition_live(
        table: &mut super::CompactHashBucketTable,
        part_chunks: &[(u32, super::CompactPartitionBlocks)],
        workers: &[super::CompactWorkerRegistry],
        spec: DictTopKSpec,
        pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ) -> datafusion::error::Result<Vec<(Vec<u8>, u64)>> {
        use super::{
            CompactCandidateExtractCtx, CompactEmitOpts, CompactLateReduceCtx,
            reduce_and_emit_compact_top_k_candidates,
        };
        use crate::oracle::fused::memory::FusedReservation;

        let (cands, cands_res) =
            table.extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks,
                workers,
                spec,
                global_floor: None,
                cancel: None,
                pool,
                exec_ctx: None,
                render_metrics: None,
            })?;
        let aggs = [DictGroupAggKind::CountStar];
        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut out_res = FusedReservation::new("test_live_out", pool);
        let batch = reduce_and_emit_compact_top_k_candidates(
            cands,
            cands_res,
            CompactLateReduceCtx {
                workers,
                opts: &CompactEmitOpts {
                    total_null_count: 0,
                    has_null_group: false,
                    aggs: &aggs,
                    top_k: spec,
                    output_schema: &schema,
                    key_output_type: &DataType::Utf8,
                },
                exec_ctx: None,
                cancel: None,
                pool,
                render_metrics: None,
            },
            &mut out_res,
        )?;
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let rows = (0..batch.num_rows())
            .map(|i| {
                (
                    keys.value(i).as_bytes().to_vec(),
                    u64::try_from(counts.value(i)).expect("non-negative count"),
                )
            })
            .collect();
        drop(batch);
        drop(out_res);
        Ok(rows)
    }

    /// Compact fingerprint-count Top-K exactness across multiple dictionary
    /// slices and multiple workers with duplicate strings and NULLs.
    #[test]
    fn compact_fingerprint_top_k_multi_slice_duplicates_exact() {
        use super::{
            CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
            CompactHashBucketTable, CompactLateReduceCtx, CompactWorkerRegistry,
            compact_candidates_allocated_bytes, reduce_and_emit_compact_top_k_candidates,
        };
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        let make_slice = |vals: &[Option<&str>], ctx: &mut vortex::array::ExecutionCtx| {
            let vbv = VarBinViewArray::from_iter_nullable_str(vals.iter().copied());
            let validity = vbv
                .validity()
                .and_then(|v| v.execute_mask(vbv.len(), ctx))
                .expect("validity mask");
            DictValuesSlice::VarBinView {
                values: vbv,
                validity,
            }
        };

        // Worker 0 sees slice A and slice B with overlapping keys and NULLs.
        let slice_a = make_slice(
            &[Some("url_a"), Some("url_b"), Some("url_c"), None],
            &mut ctx,
        );
        let slice_b = make_slice(&[Some("url_b"), Some("url_d"), Some("url_a")], &mut ctx);
        // Worker 1 sees slice C with overlapping keys ("url_a", "url_c", "url_e").
        let slice_c = make_slice(&[Some("url_c"), Some("url_e"), Some("url_a")], &mut ctx);

        let aggs = vec![DictGroupAggKind::CountStar];
        let num_parts = 4;

        let mut w0 = CompactFingerprintCollector::new(&aggs, num_parts);
        let mut w0_res = FusedReservation::new("w0", &pool);
        {
            let mut c = SliceCodeCounter::default();
            c.prepare_for_dict(4);
            // url_a: 10, url_b: 7, url_c: 5, NULL: 12
            let codes: Vec<u32> = std::iter::repeat_n(0, 10)
                .chain(std::iter::repeat_n(1, 7))
                .chain(std::iter::repeat_n(2, 5))
                .chain(std::iter::repeat_n(3, 12))
                .collect();
            c.consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");
            w0.consume_live_codes_with_reservation(slice_a, &c, None, Some((&mut w0_res, 0)))
                .expect("w0 slice_a");
        }
        {
            let mut c = SliceCodeCounter::default();
            c.prepare_for_dict(3);
            // url_b: 8, url_d: 15, url_a: 4
            let codes: Vec<u32> = std::iter::repeat_n(0, 8)
                .chain(std::iter::repeat_n(1, 15))
                .chain(std::iter::repeat_n(2, 4))
                .collect();
            c.consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");
            w0.consume_live_codes_with_reservation(slice_b, &c, None, Some((&mut w0_res, 0)))
                .expect("w0 slice_b");
        }

        let mut w1 = CompactFingerprintCollector::new(&aggs, num_parts);
        let mut w1_res = FusedReservation::new("w1", &pool);
        {
            let mut c = SliceCodeCounter::default();
            c.prepare_for_dict(3);
            // url_c: 10, url_e: 15, url_a: 6
            let codes: Vec<u32> = std::iter::repeat_n(0, 10)
                .chain(std::iter::repeat_n(1, 15))
                .chain(std::iter::repeat_n(2, 6))
                .collect();
            c.consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");
            w1.consume_live_codes_with_reservation(slice_c, &c, None, Some((&mut w1_res, 0)))
                .expect("w1 slice_c");
        }

        // Exact totals:
        // url_a = 10 + 4 + 6 = 20
        // url_b = 7 + 8 = 15
        // url_c = 5 + 10 = 15
        // url_d = 15
        // url_e = 15
        // NULL  = 12
        let (reg0, parts0, null0, has_null0) = w0.into_parts();
        let (reg1, parts1, null1, has_null1) = w1.into_parts();
        let registries: Vec<CompactWorkerRegistry> = vec![reg0, reg1];
        let total_nulls = null0 + null1;
        let has_null_group = has_null0 || has_null1;
        assert_eq!(total_nulls, 12);
        assert!(has_null_group);

        let top_k = DictTopKSpec {
            limit: 3,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)), // key ASC NULLS LAST
        };
        let mut table = CompactHashBucketTable::new();
        let mut table_res = FusedReservation::new("merge", &pool);
        let mut all_cands = Vec::new();
        let mut all_cands_res = FusedReservation::new("all_cands", &pool);
        for (p0, p1) in parts0.into_iter().zip(parts1) {
            let mut chunks = Vec::new();
            if !p0.is_empty() {
                chunks.push((0_u32, p0));
            }
            if !p1.is_empty() {
                chunks.push((1_u32, p1));
            }
            if chunks.is_empty() {
                continue;
            }
            table
                .ingest_partition(&chunks, &mut table_res, 0, None)
                .expect("ingest");
            let (mut c, c_res) = table
                .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                    part_chunks: &chunks,
                    workers: &registries,
                    spec: top_k,
                    global_floor: None,
                    cancel: None,
                    pool: &pool,
                    exec_ctx: None,
                    render_metrics: None,
                })
                .expect("extract");
            all_cands.append(&mut c);
            all_cands_res
                .sync_exact(compact_candidates_allocated_bytes(&all_cands))
                .expect("sync cands");
            drop(c_res);
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut out_res = FusedReservation::new("out", &pool);
        let batch = reduce_and_emit_compact_top_k_candidates(
            all_cands,
            all_cands_res,
            CompactLateReduceCtx {
                workers: &registries,
                opts: &CompactEmitOpts {
                    total_null_count: total_nulls,
                    has_null_group,
                    aggs: &aggs,
                    top_k,
                    output_schema: &schema,
                    key_output_type: &DataType::Utf8,
                },
                exec_ctx: None,
                cancel: None,
                pool: &pool,
                render_metrics: None,
            },
            &mut out_res,
        )
        .expect("emit");
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let rows: Vec<(Option<&str>, i64)> = (0..batch.num_rows())
            .map(|i| ((!keys.is_null(i)).then(|| keys.value(i)), counts.value(i)))
            .collect();
        assert_eq!(
            rows,
            vec![
                (Some("url_a"), 20),
                (Some("url_b"), 15),
                (Some("url_c"), 15),
            ]
        );
        drop(batch);
        drop(out_res);
        drop(table);
        drop(table_res);
        drop(w0_res);
        drop(w1_res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Deliberate 64-bit hash-collision test proving that two distinct strings
    /// sharing the exact same 64-bit hash are split by exact byte equality and
    /// that the unresolved-bucket upper-bound loop continues across multiple
    /// candidate batches until the true Top-K (including key tie-breaking) is
    /// mathematically proven exact.
    #[test]
    fn compact_fingerprint_top_k_deliberate_hash_collision_exact_and_upper_bound_loop() {
        use super::{
            CompactHashBucketTable, CompactHashRecord, CompactWorkerRegistry, DictRegistry,
        };
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        // Build two dictionary slices containing distinct strings that will be
        // forced onto identical 64-bit hashes.
        let mut dict_vals: Vec<String> = vec![
            "collide_alpha".to_owned(), // code 0
            "collide_beta".to_owned(),  // code 1
            "true_winner".to_owned(),   // code 2
            "collide_aaa".to_owned(),   // code 3
        ];
        // Add 40 pairs of colliding strings (total_count = 60 each, split 30+30)
        // plus one uncollided string "deep_real_winner" (count = 50) to force
        // the upper-bound loop across multiple candidate batches!
        for i in 0..40 {
            dict_vals.push(format!("pair_{i:02}_left"));
            dict_vals.push(format!("pair_{i:02}_right"));
        }
        dict_vals.push("deep_real_winner".to_owned());
        let deep_winner_code = u32::try_from(dict_vals.len() - 1).expect("fits u32");

        let refs: Vec<Option<&str>> = dict_vals.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };
        let mut reg = DictRegistry::default();
        let slot = reg.register(slice);
        let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

        // Case 1: Colliding bucket (total=100: alpha=45 across 2 records, beta=55
        // across 2 records) vs true_winner (80) vs collide_aaa (55).
        let collided_hash: u64 = 0xDEAD_BEEF_0000_0001;
        let chunks_case1 = vec![(
            0_u32,
            CompactPartitionBlocks::from(vec![
                CompactHashRecord {
                    hash: collided_hash,
                    count: 20,
                    dict_slot: slot,
                    code: 0, // collide_alpha (+20)
                },
                CompactHashRecord {
                    hash: collided_hash,
                    count: 25,
                    dict_slot: slot,
                    code: 0, // collide_alpha (+25 = 45)
                },
                CompactHashRecord {
                    hash: collided_hash,
                    count: 30,
                    dict_slot: slot,
                    code: 1, // collide_beta (+30)
                },
                CompactHashRecord {
                    hash: collided_hash,
                    count: 25,
                    dict_slot: slot,
                    code: 1, // collide_beta (+25 = 55)
                },
                CompactHashRecord {
                    hash: 0xDEAD_BEEF_0000_0002,
                    count: 80,
                    dict_slot: slot,
                    code: 2, // true_winner (80)
                },
                CompactHashRecord {
                    hash: 0xDEAD_BEEF_0000_0003,
                    count: 55,
                    dict_slot: slot,
                    code: 3, // collide_aaa (55)
                },
            ]),
        )];

        let mut table = CompactHashBucketTable::new();
        let mut table_res = FusedReservation::new("collision_table", &pool);
        table
            .ingest_partition(&chunks_case1, &mut table_res, 0, None)
            .expect("ingest case1");

        // ASC tie-break: true_winner (80), collide_aaa (55) beats collide_beta (55).
        let asc_winners = resolve_single_partition_live(
            &mut table,
            &chunks_case1,
            &workers,
            DictTopKSpec {
                limit: 2,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            &pool,
        )
        .expect("resolve asc");
        assert_eq!(
            asc_winners
                .iter()
                .map(|(k, c)| (String::from_utf8_lossy(k).into_owned(), *c))
                .collect::<Vec<_>>(),
            vec![
                ("true_winner".to_owned(), 80),
                ("collide_aaa".to_owned(), 55),
            ]
        );

        // DESC tie-break: true_winner (80), collide_beta (55) beats collide_aaa (55).
        let desc_winners = resolve_single_partition_live(
            &mut table,
            &chunks_case1,
            &workers,
            DictTopKSpec {
                limit: 2,
                count_agg_idx: 0,
                key_tie_break: Some((true, false)),
            },
            &pool,
        )
        .expect("resolve desc");
        assert_eq!(
            desc_winners
                .iter()
                .map(|(k, c)| (String::from_utf8_lossy(k).into_owned(), *c))
                .collect::<Vec<_>>(),
            vec![
                ("true_winner".to_owned(), 80),
                ("collide_beta".to_owned(), 55),
            ]
        );

        // Case 2: 40 colliding buckets (each total=60 = 30+30) sit above
        // `deep_real_winner` (count=50). Initial batch size for limit=1 is 32,
        // so batch 1 resolves 32 colliding buckets (all max exact count 30) and
        // MUST continue to batch 2 to discover `deep_real_winner` (50)!
        let mut records_case2 = Vec::new();
        for i in 0..40_u32 {
            let h = 0xCAFE_0000_0000_0000_u64 + u64::from(i);
            let left_code = 4 + i * 2;
            let right_code = left_code + 1;
            records_case2.push(CompactHashRecord {
                hash: h,
                count: 30,
                dict_slot: slot,
                code: left_code,
            });
            records_case2.push(CompactHashRecord {
                hash: h,
                count: 30,
                dict_slot: slot,
                code: right_code,
            });
        }
        records_case2.push(CompactHashRecord {
            hash: 0xCAFE_FFFF_FFFF_FFFF,
            count: 50,
            dict_slot: slot,
            code: deep_winner_code,
        });
        let chunks_case2 = vec![(0_u32, CompactPartitionBlocks::from(records_case2))];
        table
            .ingest_partition(&chunks_case2, &mut table_res, 0, None)
            .expect("ingest case2");
        let deep_winners = resolve_single_partition_live(
            &mut table,
            &chunks_case2,
            &workers,
            DictTopKSpec {
                limit: 1,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            &pool,
        )
        .expect("resolve case2");
        assert_eq!(deep_winners.len(), 1);
        assert_eq!(deep_winners[0].0, b"deep_real_winner");
        assert_eq!(deep_winners[0].1, 50);

        drop(table);
        drop(table_res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Regression test for `SELECT key, COUNT(key) ... GROUP BY key ORDER BY c DESC LIMIT 10`
    /// on `[NULL, 'a']` via the non-dictionary fallback path: NULL-group presence
    /// must be tracked independently of `COUNT(key) == 0` so `(NULL, 0)` is
    /// preserved alongside `("a", 1)`.
    #[test]
    fn compact_fingerprint_top_k_fallback_count_same_col_preserves_null_group() {
        use super::{
            CompactCandidateExtractCtx, CompactEmitOpts, CompactFingerprintCollector,
            CompactHashBucketTable, CompactLateReduceCtx, compact_candidates_allocated_bytes,
            reduce_and_emit_compact_top_k_candidates,
        };
        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let aggs = vec![DictGroupAggKind::CountSameCol];
        let mut collector = CompactFingerprintCollector::new(&aggs, 4);
        let mut res = FusedReservation::new("fallback_null_count_same_col", &pool);

        let source_field = Arc::new(Field::new("k", DataType::Utf8, true));
        let fallback_col: arrow::array::ArrayRef =
            Arc::new(StringArray::from(vec![None, Some("a")]));
        let flush_ctx = DictFlushCtx {
            source_field: &source_field,
            key_expr: None,
            work_diag: None,
            cancel: None,
        };
        collector
            .consume_fallback_arrow_with_reservation(
                &fallback_col,
                None,
                &flush_ctx,
                Some((&mut res, 0)),
            )
            .expect("consume fallback");
        collector
            .finalize_fallback_into_partitions(&mut res)
            .expect("finalize fallback");

        let (reg, parts, null_cnt, has_null_group) = collector.into_parts();
        assert!(has_null_group, "NULL group must be tracked for COUNT(key)");
        assert_eq!(null_cnt, 0);

        let top_k = DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let registries = vec![reg];
        let mut table = CompactHashBucketTable::new();
        let mut table_res = FusedReservation::new("merge", &pool);
        let mut all_cands = Vec::new();
        let mut all_cands_res = FusedReservation::new("all_cands", &pool);
        for p in parts {
            if p.is_empty() {
                continue;
            }
            let chunks = vec![(0_u32, p)];
            table
                .ingest_partition(&chunks, &mut table_res, 0, None)
                .expect("ingest");
            let (mut c, c_res) = table
                .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                    part_chunks: &chunks,
                    workers: &registries,
                    spec: top_k,
                    global_floor: None,
                    cancel: None,
                    pool: &pool,
                    exec_ctx: None,
                    render_metrics: None,
                })
                .expect("extract");
            all_cands.append(&mut c);
            all_cands_res
                .sync_exact(compact_candidates_allocated_bytes(&all_cands))
                .expect("sync cands");
            drop(c_res);
        }

        let schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let mut out_res = FusedReservation::new("out", &pool);
        let batch = reduce_and_emit_compact_top_k_candidates(
            all_cands,
            all_cands_res,
            CompactLateReduceCtx {
                workers: &registries,
                opts: &CompactEmitOpts {
                    total_null_count: null_cnt,
                    has_null_group,
                    aggs: &aggs,
                    top_k,
                    output_schema: &schema,
                    key_output_type: &DataType::Utf8,
                },
                exec_ctx: None,
                cancel: None,
                pool: &pool,
                render_metrics: None,
            },
            &mut out_res,
        )
        .expect("emit");

        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let rows: Vec<(Option<&str>, i64)> = (0..batch.num_rows())
            .map(|i| ((!keys.is_null(i)).then(|| keys.value(i)), counts.value(i)))
            .collect();
        assert_eq!(rows, vec![(Some("a"), 1), (None, 0)]);

        drop(batch);
        drop(out_res);
        drop(table);
        drop(table_res);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Tight `MemoryPool` rejection test for the live compact Top-K candidate
    /// extraction + late reduction pipeline: proves winner-rendering
    /// reservations reject BEFORE allocating an oversized payload and settle to
    /// zero reserved bytes on error.
    #[test]
    fn compact_fingerprint_top_k_tight_pool_rejects_before_allocation_and_settles_to_zero() {
        use super::{
            CompactHashBucketTable, CompactHashRecord, CompactWorkerRegistry, DictRegistry,
        };
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let big_str = "x".repeat(8 * 1024);
        let vbv = VarBinViewArray::from_iter_nullable_str([Some(big_str.as_str())]);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let mut reg = DictRegistry::default();
        let slot = reg.register(DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        });
        let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

        let ingest_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let mut table = CompactHashBucketTable::new();
        let mut table_res = FusedReservation::new("table", &ingest_pool);
        let chunks = vec![(
            0_u32,
            CompactPartitionBlocks::from(vec![CompactHashRecord {
                hash: 0x1234_5678,
                count: 5,
                dict_slot: slot,
                code: 0,
            }]),
        )];
        table
            .ingest_partition(&chunks, &mut table_res, 0, None)
            .expect("ingest");

        // Tight pool (4 KiB): smaller than the 8 KiB winner key payload, so
        // late survivor rendering MUST return `ResourcesExhausted` BEFORE
        // allocating and release all reservations back to 0.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
        let err = resolve_single_partition_live(
            &mut table,
            &chunks,
            &workers,
            DictTopKSpec {
                limit: 1,
                count_agg_idx: 0,
                key_tie_break: None,
            },
            &tight_pool,
        )
        .expect_err("tight pool must reject oversized rendered winner payload");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got: {err}"
        );
        drop(table);
        drop(table_res);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies that [`CompactFingerprintCollector::consume_live_codes_with_reservation`]
    /// pre-sizes partition buffers in one pre-admitted step on a large dictionary
    /// flush and settles `pool.reserved()` back to `0` on drop.
    #[test]
    fn compact_collector_presizes_partitions_on_large_flush() {
        use super::CompactFingerprintCollector;
        use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let num_parts = 8_usize;
        let dict_len = 4_096_usize;

        let strings: Vec<String> = (0..dict_len)
            .map(|i| format!("https://example.test/p/{i}"))
            .collect();
        let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };

        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(dict_len);
        let codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
        counter
            .consume_tile(PrimitiveTile {
                values: &codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume");

        let aggs = vec![DictGroupAggKind::CountStar];
        let mut collector = CompactFingerprintCollector::new(&aggs, num_parts);
        let mut res = FusedReservation::new("presize_test", &pool);
        collector
            .consume_live_codes_with_reservation(slice, &counter, None, Some((&mut res, 0)))
            .expect("flush into collector");

        let (_reg, parts, null_cnt, has_null) = collector.into_parts();
        assert_eq!(null_cnt, 0);
        assert!(!has_null);
        let total: usize = parts.iter().map(CompactPartitionBlocks::len).sum();
        assert_eq!(total, dict_len);
        // Every non-empty partition is backed by fixed-size 64 KiB depot blocks.
        for part in &parts {
            assert!(!part.blocks().is_empty());
            for block in part.blocks() {
                assert_eq!(
                    block
                        .capacity()
                        .saturating_mul(size_of::<CompactHashRecord>()),
                    COMPACT_PARTITION_BLOCK_BYTES,
                    "expected fixed 64 KiB depot block capacity"
                );
            }
        }

        drop(parts);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that multi-slice flushes into [`CompactFingerprintCollector`]
    /// store records in fixed-size 64 KiB depot-backed blocks with zero
    /// geometric doubling, pre-admit exact growth on `FusedReservation`, and
    /// settle `pool.reserved()` back to `0` on drop.
    #[test]
    fn compact_collector_multi_slice_flush_avoids_speculative_doubling_and_preserves_memory_accounting()
     {
        use super::CompactFingerprintCollector;
        use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let num_parts = 8_usize;
        let dict_len = 2_048_usize;
        let num_slices = 8_usize;

        let aggs = vec![DictGroupAggKind::CountStar];
        let mut collector = CompactFingerprintCollector::new(&aggs, num_parts);
        let mut res = FusedReservation::new("multi_slice_presize_test", &pool);

        let codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
        let mut counter = SliceCodeCounter::default();

        for slice_idx in 0..num_slices {
            let strings: Vec<String> = (0..dict_len)
                .map(|i| format!("https://example.test/s{slice_idx}/p/{i}"))
                .collect();
            let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
            let vbv = VarBinViewArray::from_iter_nullable_str(refs);
            let validity = vbv
                .validity()
                .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
                .expect("mask");
            let slice = DictValuesSlice::VarBinView {
                values: vbv,
                validity,
            };

            counter.prepare_for_dict(dict_len);
            counter
                .consume_tile(PrimitiveTile {
                    values: &codes,
                    validity: TileValidity::AllValid,
                })
                .expect("consume");

            let reg_growth = collector
                .registry_growth_bytes(1)
                .saturating_add(slice.owned_heap_bytes());
            res.sync(collector.allocated_bytes().saturating_add(reg_growth))
                .expect("pre-admit registry growth");
            collector
                .consume_live_codes_with_reservation(slice, &counter, None, Some((&mut res, 0)))
                .expect("multi-slice flush into collector");
            counter.clear_touched();

            assert!(
                res.reserved() >= collector.allocated_bytes(),
                "reservation ({}) must cover allocated_bytes ({}) after slice {slice_idx}",
                res.reserved(),
                collector.allocated_bytes()
            );
        }

        let (_reg, parts, null_cnt, has_null) = collector.into_parts();
        assert_eq!(null_cnt, 0);
        assert!(!has_null);
        let total: usize = parts.iter().map(CompactPartitionBlocks::len).sum();
        assert_eq!(total, dict_len * num_slices);
        for part in &parts {
            assert!(!part.blocks().is_empty());
            for block in part.blocks() {
                assert_eq!(
                    block
                        .capacity()
                        .saturating_mul(size_of::<CompactHashRecord>()),
                    COMPACT_PARTITION_BLOCK_BYTES,
                    "every block must stay at the fixed 64 KiB depot class with zero geometric doubling"
                );
            }
        }

        drop(parts);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies demand-driven growth in [`CompactHashBucketTable::ingest_partition`]:
    /// - high-cardinality partitions (2,500 distinct keys) grow strictly by
    ///   occupied distinct hashes to 4,096 slots,
    /// - reusing the table across partitions (`big -> small`) retains capacity
    ///   with zero additional grows and clears stale buckets cleanly,
    /// - tight `MemoryPool` (48 KiB) succeeds on a low-cardinality 2,500-record
    ///   partition (4 distinct hashes) at 1,024 slots (32 KiB) without
    ///   over-allocating for duplicate records, and settles to
    ///   `pool.reserved() == 0` on both success and OOM.
    #[test]
    fn compact_hash_bucket_table_presizing_avoids_rehashes_and_handles_tight_pool() {
        use super::{
            CompactHashBucketTable, CompactHashRecord, CompactPartitionBlocks,
            CompactWorkerRegistry, DictRegistry,
        };
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        let n_keys = 2_500_usize;
        let vals: Vec<String> = (0..n_keys).map(|i| format!("url_{i:05}")).collect();
        let refs: Vec<Option<&str>> = vals.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let mut reg = DictRegistry::default();
        let slot = reg.register(DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        });
        let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

        let mut records = Vec::with_capacity(n_keys);
        for i in 0..u32::try_from(n_keys).expect("fits u32") {
            records.push(CompactHashRecord {
                hash: 0xAA00_0000_0000_0000 + u64::from(i).wrapping_mul(0x9E37_79B9),
                count: u64::from(i) + 1,
                dict_slot: slot,
                code: i,
            });
        }
        let big_chunks = vec![(0_u32, CompactPartitionBlocks::from(records))];

        let mut table = CompactHashBucketTable::new();
        let mut res = FusedReservation::new("presize_big", &pool);
        table
            .ingest_partition(&big_chunks, &mut res, 0, None)
            .expect("ingest big");
        assert_eq!(table.slots.len(), 4_096);
        assert_eq!(table.occupied, n_keys);
        assert_eq!(res.reserved(), table.allocated_bytes());
        let grows_after_big = table.grow_count;

        let winners = resolve_single_partition_live(
            &mut table,
            &big_chunks,
            &workers,
            DictTopKSpec {
                limit: 5,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            &pool,
        )
        .expect("resolve big");
        assert_eq!(winners.len(), 5);
        assert_eq!(winners[0].0, b"url_02499");
        assert_eq!(winners[0].1, 2_500);

        // Reuse on a tiny 2-key partition retains capacity and clears stale buckets.
        let small_chunks = vec![(
            0_u32,
            CompactPartitionBlocks::from(vec![
                CompactHashRecord {
                    hash: 0x1111,
                    count: 7,
                    dict_slot: slot,
                    code: 0,
                },
                CompactHashRecord {
                    hash: 0x2222,
                    count: 19,
                    dict_slot: slot,
                    code: 1,
                },
            ]),
        )];
        table
            .ingest_partition(&small_chunks, &mut res, 0, None)
            .expect("ingest small");
        assert_eq!(table.grow_count, grows_after_big);
        assert_eq!(table.occupied, 2);
        let small_w = resolve_single_partition_live(
            &mut table,
            &small_chunks,
            &workers,
            DictTopKSpec {
                limit: 5,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            &pool,
        )
        .expect("resolve small");
        assert_eq!(small_w.len(), 2);
        assert_eq!(small_w[0].0, b"url_00001");
        assert_eq!(small_w[0].1, 19);
        assert_eq!(small_w[1].0, b"url_00000");
        assert_eq!(small_w[1].1, 7);
        drop(table);
        drop(res);

        // Tight pool (48 KiB): cannot fit 4,096 slots (128 KiB), but CAN fit
        // 1,024 slots (32 KiB) for a low-cardinality partition with 2,500
        // duplicate records pointing at only 4 distinct hashes.
        let tight_ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(48 * 1024));
        let low_card_chunks = vec![(
            0_u32,
            CompactPartitionBlocks::from(
                (0..2_500_u32)
                    .map(|i| CompactHashRecord {
                        hash: 0xCC00 + u64::from(i % 4),
                        count: 1,
                        dict_slot: slot,
                        code: i % 4,
                    })
                    .collect::<Vec<_>>(),
            ),
        )];
        let mut tight_ok_table = CompactHashBucketTable::new();
        let mut tight_ok_res = FusedReservation::new("tight_ok", &tight_ok_pool);
        tight_ok_table
            .ingest_partition(&low_card_chunks, &mut tight_ok_res, 0, None)
            .expect("low-cardinality partition must succeed under 48 KiB pool");
        assert_eq!(tight_ok_table.occupied, 4);
        assert_eq!(tight_ok_table.slots.len(), 1_024);
        drop(tight_ok_table);
        drop(tight_ok_res);
        assert_eq!(tight_ok_pool.reserved(), 0);

        // Too-tiny pool (64 B): fails cleanly with ResourcesExhausted and 0 reserved.
        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let mut tiny_table = CompactHashBucketTable::new();
        let mut tiny_res = FusedReservation::new("tiny", &tiny_pool);
        let err = tiny_table
            .ingest_partition(&small_chunks, &mut tiny_res, 0, None)
            .expect_err("64-byte pool must reject table allocation");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got: {err}"
        );
        drop(tiny_table);
        drop(tiny_res);
        assert_eq!(tiny_pool.reserved(), 0);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that:
    /// 1. High-duplication input across multiple partitions (many repeated
    ///    records across slices pointing at few distinct hashes) does NOT
    ///    over-allocate [`CompactHashBucketTable`] slots based on total record
    ///    count (stays at 1,024 slots instead of scaling with total records).
    /// 2. [`CompactFingerprintCollector`] chains fixed-size 64 KiB
    ///    [`oracle_region_depot`]-backed blocks with zero geometric reallocation
    ///    (first block's heap buffer address stays stable as additional blocks
    ///    are chained), parks blocks back to the depot on drop, and reuses those
    ///    parked blocks on a second run (`pool.reserved() == 0` on both success
    ///    and tight-pool OOM).
    #[test]
    fn compact_collector_block_backed_depot_reuse_and_no_oversized_presize() {
        use super::{
            COMPACT_PARTITION_BLOCK_BYTES, CompactFingerprintCollector, CompactHashBucketTable,
            CompactHashRecord, CompactPartitionBlocks,
        };
        use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
        use crate::oracle::fused::memory::FusedReservation;
        use crate::oracle::memory::oracle_region_depot;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let aggs = vec![DictGroupAggKind::CountStar];

        // Part 1: High-duplication input across 4 partitions (18 repeated
        // slices x 32 distinct strings = 576 records per slice? Make 20,000
        // records pointing at 32 distinct hashes across 4 partitions = ~5,000
        // records / ~8 distinct hashes per partition). Without pre_size_for_records,
        // CompactHashBucketTable must stay at 1,024 slots instead of 8,192+.
        let distinct_keys = 32_usize;
        let slices_count = 1_000_usize; // 1,000 * 32 = 32,000 total records
        let strings: Vec<String> = (0..distinct_keys)
            .map(|i| format!("https://example.test/dup/{i:03}"))
            .collect();
        let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let base_slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };
        let mut dup_counter = SliceCodeCounter::default();
        dup_counter.prepare_for_dict(distinct_keys);
        let dup_codes: Vec<u32> = (0..u32::try_from(distinct_keys).expect("fits u32")).collect();
        dup_counter
            .consume_tile(PrimitiveTile {
                values: &dup_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume dup codes");

        let mut dup_collector = CompactFingerprintCollector::new(&aggs, 4);
        let mut dup_res = FusedReservation::new("dup_collector", &pool);
        for _ in 0..slices_count {
            dup_collector
                .consume_live_codes_with_reservation(
                    base_slice.clone(),
                    &dup_counter,
                    None,
                    Some((&mut dup_res, 0)),
                )
                .expect("flush dup slice");
        }
        let (dup_reg, dup_parts, _, _) = dup_collector.into_parts();
        let total_dup_records: usize = dup_parts.iter().map(CompactPartitionBlocks::len).sum();
        assert_eq!(total_dup_records, distinct_keys * slices_count);

        let mut table = CompactHashBucketTable::new();
        let mut table_res = FusedReservation::new("dup_table", &pool);
        let dup_workers = vec![dup_reg];
        let mut total_occupied = 0_usize;
        for part in dup_parts {
            if part.is_empty() {
                continue;
            }
            let part_len = part.len();
            assert!(
                part_len > 2_000,
                "expected high-duplication partition with > 2,000 records, got {part_len}"
            );
            let chunks = vec![(0_u32, part)];
            table
                .ingest_partition(&chunks, &mut table_res, 0, None)
                .expect("ingest high-duplication partition");
            assert_eq!(
                table.slots.len(),
                1_024,
                "table must NOT over-allocate slots from total record count ({part_len})"
            );
            total_occupied += table.occupied;
            let winners = resolve_single_partition_live(
                &mut table,
                &chunks,
                &dup_workers,
                DictTopKSpec {
                    limit: 4,
                    count_agg_idx: 0,
                    key_tie_break: Some((false, false)),
                },
                &pool,
            )
            .expect("resolve dup partition");
            assert!(!winners.is_empty());
            for (_, cnt) in &winners {
                assert_eq!(*cnt, u64::try_from(slices_count).expect("fits u64"));
            }
            drop(chunks);
        }
        assert_eq!(total_occupied, distinct_keys);
        drop(table);
        drop(table_res);
        drop(dup_workers);
        drop(dup_res);
        assert_eq!(pool.reserved(), 0);

        // Part 2: Verify block chaining with ZERO geometric reallocation and
        // depot block reuse across two consecutive runs.
        // 1 partition with 6,000 records => ceil(6,000 / 2,731) = 3 blocks of 64 KiB.
        let dict_len = 6_000_usize;
        let big_strings: Vec<String> = (0..dict_len)
            .map(|i| format!("https://example.test/chain/{i:05}"))
            .collect();
        let big_refs: Vec<Option<&str>> = big_strings.iter().map(|s| Some(s.as_str())).collect();
        let big_vbv = VarBinViewArray::from_iter_nullable_str(big_refs);
        let big_val = big_vbv
            .validity()
            .and_then(|v| v.execute_mask(big_vbv.len(), &mut ctx))
            .expect("mask");
        let big_slice = DictValuesSlice::VarBinView {
            values: big_vbv,
            validity: big_val,
        };
        let mut big_counter = SliceCodeCounter::default();
        big_counter.prepare_for_dict(dict_len);
        let big_codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits u32")).collect();
        big_counter
            .consume_tile(PrimitiveTile {
                values: &big_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume big codes");

        // Run 1: chain 3 fixed-size 64 KiB blocks, verify zero reallocation on
        // block 0 when additional blocks are appended, then drop to park blocks.
        let mut run1 = CompactFingerprintCollector::new(&aggs, 1);
        let mut run1_res = FusedReservation::new("depot_run1", &pool);
        run1.consume_live_codes_with_reservation(
            big_slice.clone(),
            &big_counter,
            None,
            Some((&mut run1_res, 0)),
        )
        .expect("run 1 flush");
        assert_eq!(run1.partitions[0].blocks().len(), 3);
        let first_block_ptr = run1.partitions[0].blocks()[0].as_ptr();
        // Flush a second slice into the same collector and confirm block 0 was
        // NEVER reallocated or moved.
        run1.consume_live_codes_with_reservation(
            big_slice.clone(),
            &big_counter,
            None,
            Some((&mut run1_res, 0)),
        )
        .expect("run 1 second flush");
        assert_eq!(
            run1.partitions[0].blocks()[0].as_ptr(),
            first_block_ptr,
            "first block must never reallocate when chaining additional blocks"
        );
        let run1_blocks = run1.partitions[0].blocks().len();
        assert!(run1_blocks >= 5);
        for block in run1.partitions[0].blocks() {
            assert_eq!(
                block
                    .capacity()
                    .saturating_mul(size_of::<CompactHashRecord>()),
                COMPACT_PARTITION_BLOCK_BYTES
            );
        }
        let (_reg1, parts1, _, _) = run1.into_parts();
        drop(parts1); // parks all blocks back into oracle_region_depot()
        drop(run1_res);
        assert_eq!(pool.reserved(), 0);

        // Run 2: acquiring 3 blocks must hit oracle_region_depot() parked blocks.
        let depot = oracle_region_depot();
        let takes_before = depot.takes();
        let mut run2 = CompactFingerprintCollector::new(&aggs, 1);
        let mut run2_res = FusedReservation::new("depot_run2", &pool);
        run2.consume_live_codes_with_reservation(
            big_slice.clone(),
            &big_counter,
            None,
            Some((&mut run2_res, 0)),
        )
        .expect("run 2 flush");
        let takes_after = depot.takes();
        assert!(
            takes_after.saturating_sub(takes_before) >= 3,
            "expected >= 3 depot reuse hits on second run, got {} (before={takes_before}, after={takes_after})",
            takes_after.saturating_sub(takes_before)
        );
        let (_reg2, parts2, _, _) = run2.into_parts();
        drop(parts2);
        drop(run2_res);
        assert_eq!(pool.reserved(), 0);

        // Part 3: Tight-pool OOM rejects BEFORE leasing a second 64 KiB block
        // and settles `tight_pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(
            COMPACT_PARTITION_BLOCK_BYTES + 16 * 1024,
        ));
        let mut oom_collector = CompactFingerprintCollector::new(&aggs, 1);
        let mut oom_res = FusedReservation::new("depot_oom", &tight_pool);
        let err = oom_collector
            .consume_live_codes_with_reservation(
                big_slice,
                &big_counter,
                None,
                Some((&mut oom_res, 0)),
            )
            .expect_err("tight pool allowing only 1 block must reject 3-block flush");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got: {err}"
        );
        drop(oom_collector);
        drop(oom_res);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies that many distinct URLs collapsing to few hosts across several
    /// shuffled dictionaries are keyed by cached canonical derived ids:
    /// - key-table interns are bounded by unique hosts, not unique URLs,
    /// - `AVG(LENGTH(referer))`, `COUNT(*)`, `MIN(referer)` and a
    ///   `COUNT(*) > N` filter match the DataFusion fallback exactly across
    ///   non-ASCII hosts, empty strings, non-URLs and `NULL`,
    /// - `pool.reserved() == 0` after success and after a tight-pool rejection.
    #[test]
    fn derived_dict_cache_canonical_id_and_cached_orig_lengths_skip_source_refetch() {
        use std::collections::HashMap;

        use super::{DerivedDictKeyCache, LengthMetric};
        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;
        use arrow::array::{ArrayRef, Float64Array, Int64Array, StringArray, StringViewArray};
        use arrow::datatypes::FieldRef;
        use arrow::record_batch::RecordBatch;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::functions::regex::regexp_replace;
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;

        const DICTS: usize = 3;
        const URLS_PER_DICT: usize = 1_500;
        const HOSTS: usize = 40;
        const HAVING_FLOOR: i64 = 40;

        let vx_session = vortex::session::VortexSession::empty();
        let mut vx_ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
        let regex_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            regexp_replace(),
            vec![
                Arc::new(Column::new("referer", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
                )))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
            ],
            Arc::new(Field::new("k", DataType::Utf8View, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));
        let aggs = vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::CharLength,
            },
            DictGroupAggKind::CountStar,
            DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8,
            },
        ];

        // Deterministic shuffled dictionaries so adjacent codes rarely share a host.
        let mut dicts: Vec<Vec<Option<String>>> = Vec::new();
        for d in 0..DICTS {
            let mut entries: Vec<Option<String>> = Vec::new();
            for i in 0..URLS_PER_DICT {
                let h = (i * 7 + d) % HOSTS;
                let host = if h == 0 {
                    format!("caf\u{00e9}{d}.example")
                } else {
                    format!("host{h}.example.com")
                };
                let scheme = if i % 2 == 0 { "http" } else { "https" };
                let www = if i % 5 == 0 { "www." } else { "" };
                entries.push(Some(format!("{scheme}://{www}{host}/p/{i}/\u{00fc}?q={d}")));
            }
            entries.push(Some(String::new()));
            entries.push(Some("not-a-url".to_owned()));
            entries.push(None);
            let n = entries.len();
            let mut state = 0x9E37_79B9_u64 + d as u64;
            for i in (1..n).rev() {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let j = usize::try_from(state >> 33).expect("fits") % (i + 1);
                entries.swap(i, j);
            }
            dicts.push(entries);
        }

        let shared_cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
        let mut acc = DictGroupAccumulator::new(&aggs);
        acc.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
        let mut acc_res = FusedReservation::new("canon_acc", &pool);
        let flush_ctx = DictFlushCtx {
            source_field: &source_field,
            key_expr: Some(&regex_expr),
            work_diag: None,
            cancel: None,
        };

        let mut flat_rows: Vec<Option<String>> = Vec::new();
        let mut slices: Vec<(DictValuesSlice, SliceCodeCounter)> = Vec::new();
        for entries in &dicts {
            let vbv = VarBinViewArray::from_iter_nullable_str(entries.iter().map(|e| e.as_deref()));
            let validity = vbv
                .validity()
                .and_then(|v| v.execute_mask(vbv.len(), &mut vx_ctx))
                .expect("mask");
            let dict_slice = DictValuesSlice::VarBinView {
                values: vbv,
                validity,
            };
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(entries.len());
            let mut tile_codes: Vec<u32> = Vec::new();
            for (code, entry) in entries.iter().enumerate() {
                let freq = 1 + code % 3;
                for _ in 0..freq {
                    tile_codes.push(u32::try_from(code).expect("code fits"));
                    flat_rows.push(entry.clone());
                }
            }
            counter
                .consume_tile(PrimitiveTile {
                    values: &tile_codes,
                    validity: TileValidity::AllValid,
                })
                .expect("consume tile");
            assert!(counter.is_dense());
            slices.push((dict_slice, counter));
        }

        for (dict_slice, counter) in &slices {
            acc.consume_live_codes_with_reservation(
                dict_slice.clone(),
                counter,
                &flush_ctx,
                Some((&mut acc_res, 0)),
            )
            .expect("flush");
        }
        assert_eq!(acc.native_derived_flushes(), DICTS);
        assert_eq!(shared_cache.hit_miss_counts().1, DICTS);
        let total_urls = DICTS * URLS_PER_DICT;
        let interns = acc.derived_key_interns();
        // Per dictionary: `HOSTS` hosts + `""` + `"not-a-url"`; unresolved
        // duplicates inside one 8-run batch add at most 7 per new group.
        let unique_groups = DICTS * (HOSTS + 2);
        assert!(
            interns <= unique_groups * super::NATIVE_DERIVED_RUN_BATCH,
            "interns {interns} must be bounded by unique hosts, not {total_urls} URLs"
        );
        assert!(
            interns * 4 < total_urls,
            "interns {interns} must be far below the {total_urls} distinct URLs"
        );

        let arrow_arr: ArrayRef = Arc::new(StringViewArray::from(flat_rows));
        let mut expected_acc = DictGroupAccumulator::new(&aggs);
        expected_acc
            .consume_fallback_arrow(&arrow_arr, None, &source_field, Some(&regex_expr), None)
            .expect("fallback");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("l", DataType::Float64, true),
            Field::new("c", DataType::Int64, false),
            Field::new("mn", DataType::Utf8, true),
        ]));
        let extract = |batch: &RecordBatch| {
            let ks = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("k");
            let ls = batch
                .column(1)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("l");
            let cs = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            let mns = batch
                .column(3)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("mn");
            let mut map: HashMap<Option<String>, (Option<u64>, i64, Option<String>)> =
                HashMap::new();
            for i in 0..batch.num_rows() {
                let c = cs.value(i);
                if c <= HAVING_FLOOR {
                    continue;
                }
                map.insert(
                    (!ks.is_null(i)).then(|| ks.value(i).to_owned()),
                    (
                        (!ls.is_null(i)).then(|| ls.value(i).to_bits()),
                        c,
                        (!mns.is_null(i)).then(|| mns.value(i).to_owned()),
                    ),
                );
            }
            map
        };
        let emit = |a: &mut DictGroupAccumulator| {
            a.emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit")
        };
        let got = extract(&emit(&mut acc));
        let want = extract(&emit(&mut expected_acc));
        assert!(!want.is_empty());
        assert_eq!(got, want);

        acc.clear_derived_key_cache();
        drop(shared_cache);
        drop(acc);
        drop(acc_res);
        assert_eq!(pool.reserved(), 0);

        // The canonical-to-group table is pre-admitted: a tight accumulator
        // pool rejects it while the (separately sized) cache still builds.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let mut tight_acc = DictGroupAccumulator::new(&aggs);
        tight_acc
            .set_derived_key_cache(Some(Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)))));
        let mut tight_res = FusedReservation::new("canon_tight", &tight_pool);
        let (dict_slice, counter) = &slices[0];
        let err = tight_acc
            .consume_live_codes_with_reservation(
                dict_slice.clone(),
                counter,
                &flush_ctx,
                Some((&mut tight_res, 0)),
            )
            .expect_err("tight pool must reject canonical table admission");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        tight_acc.clear_derived_key_cache();
        drop(tight_acc);
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);
        assert_eq!(pool.reserved(), 0);
    }

    /// Work-budget proof for compact demand-driven derived descriptors at
    /// realistic dictionary cardinality (`D = 65_536` entries mapping to
    /// `L = 256` hosts over `N = 262_144` rows, plus a multi-dictionary scale
    /// check). Asserts the descriptor is at most 16 bytes, byte-only queries
    /// evaluate zero character lengths, character-length queries evaluate at
    /// most one scan per live code (bounded by `L`), descriptor and canonical
    /// scratch storage stay within budget and are reused across flushes, and
    /// `pool.reserved() == 0` on success and on tight-pool OOM.
    #[test]
    fn derived_countwalk_96m_rows_requested_lengths_and_canonical_bounds() {
        use super::{DerivedDictKeyCache, LengthMetric};
        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;
        use arrow::array::{Float64Array, Int64Array};
        use arrow::datatypes::FieldRef;
        use arrow::record_batch::RecordBatch;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::functions::regex::regexp_replace;
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;

        const D: usize = 65_536;
        const L: usize = 256;
        const FREQ: usize = 4;
        const N: usize = D * FREQ;
        const SPARSE_D: usize = 4_096;
        const SPARSE_STRIDE: usize = 16;

        assert_eq!(size_of::<[u64; 2]>(), 16);

        let vx_session = vortex::session::VortexSession::empty();
        let mut vx_ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
        let regex_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            regexp_replace(),
            vec![
                Arc::new(Column::new("referer", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
                )))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
            ],
            Arc::new(Field::new("k", DataType::Utf8View, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));
        let flush_ctx = DictFlushCtx {
            source_field: &source_field,
            key_expr: Some(&regex_expr),
            work_diag: None,
            cancel: None,
        };
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("l", DataType::Float64, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let make_slice = |urls: Vec<String>, ctx: &mut _| {
            let vbv =
                VarBinViewArray::from_iter_nullable_str(urls.iter().map(|u| Some(u.as_str())));
            let validity = vbv
                .validity()
                .and_then(|v| v.execute_mask(vbv.len(), ctx))
                .expect("mask");
            DictValuesSlice::VarBinView {
                values: vbv,
                validity,
            }
        };
        let make_counter = |dict_len: usize, codes: &[u32]| {
            let mut counter = SliceCodeCounter::default();
            counter.prepare_for_dict(dict_len);
            let mut tile_codes = Vec::with_capacity(codes.len() * FREQ);
            for &code in codes {
                tile_codes.extend(std::iter::repeat_n(code, FREQ));
            }
            counter
                .consume_tile(PrimitiveTile {
                    values: &tile_codes,
                    validity: TileValidity::AllValid,
                })
                .expect("consume tile");
            counter
        };
        let urls_for = |dict_len: usize, hosts: usize, tag: usize| -> Vec<String> {
            (0..dict_len)
                .map(|i| format!("http://host{}.example.com/p/{i}/{tag}", i % hosts))
                .collect()
        };
        let counts_of = |batch: &RecordBatch| -> (usize, i64) {
            let cs = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            (batch.num_rows(), cs.iter().flatten().sum())
        };

        // Byte-only demand: zero character-length scans over all D codes.
        let byte_aggs = vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::ByteLength,
            },
            DictGroupAggKind::CountStar,
        ];
        let all_codes: Vec<u32> = (0..u32::try_from(D).expect("D fits")).collect();
        let slice = make_slice(urls_for(D, L, 0), &mut vx_ctx);
        let counter = make_counter(D, &all_codes);
        let shared_cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
        let mut byte_acc = DictGroupAccumulator::new(&byte_aggs);
        byte_acc.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
        let mut byte_res = FusedReservation::new("byte_only", &pool);
        byte_acc
            .consume_live_codes_with_reservation(
                slice.clone(),
                &counter,
                &flush_ctx,
                Some((&mut byte_res, 0)),
            )
            .expect("byte-only flush");
        assert_eq!(
            byte_acc.char_len_evals, 0,
            "byte-only demand must not scan UTF-8 character lengths"
        );
        let cached = shared_cache
            .get_if_cached(slice.identity_key())
            .expect("dictionary key images cached");
        assert_eq!(cached.len(), D);
        assert!(cached.fingerprints.capacity() * size_of::<[u64; 2]>() <= 16 * D);
        drop(cached);
        let (groups, total) = counts_of(
            &byte_acc
                .emit_batch(
                    &out_schema,
                    &DataType::Utf8,
                    AggregateOutputMode::Single,
                    None,
                    None,
                )
                .expect("emit"),
        );
        assert_eq!(groups, L);
        assert_eq!(total, i64::try_from(N).expect("N fits"));

        // Multi-dictionary scale: one-pass derived key images need zero
        // intermediary canonicalization scratch across flushes.
        let mut multi_acc = DictGroupAccumulator::new(&byte_aggs);
        multi_acc.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
        let mut multi_res = FusedReservation::new("multi", &pool);
        for tag in 1..=3 {
            let slice = make_slice(urls_for(D, L, tag), &mut vx_ctx);
            multi_acc
                .consume_live_codes_with_reservation(
                    slice,
                    &counter,
                    &flush_ctx,
                    Some((&mut multi_res, 0)),
                )
                .expect("multi-dict flush");
        }
        assert_eq!(multi_acc.char_len_evals, 0);
        let (groups, total) = counts_of(
            &multi_acc
                .emit_batch(
                    &out_schema,
                    &DataType::Utf8,
                    AggregateOutputMode::Single,
                    None,
                    None,
                )
                .expect("emit"),
        );
        assert_eq!(groups, L);
        assert_eq!(total, i64::try_from(3 * N).expect("3N fits"));

        // Character-length demand: at most one scan per live code (<= L).
        let char_aggs = vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::CharLength,
            },
            DictGroupAggKind::CountStar,
        ];
        let live: Vec<u32> = (0..L)
            .map(|i| u32::try_from(i * SPARSE_STRIDE).expect("code fits"))
            .collect();
        let sparse_slice = make_slice(urls_for(SPARSE_D, 64, 9), &mut vx_ctx);
        let sparse_counter = make_counter(SPARSE_D, &live);
        let mut char_acc = DictGroupAccumulator::new(&char_aggs);
        char_acc.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
        let mut char_res = FusedReservation::new("char", &pool);
        char_acc
            .consume_live_codes_with_reservation(
                sparse_slice.clone(),
                &sparse_counter,
                &flush_ctx,
                Some((&mut char_res, 0)),
            )
            .expect("char-length flush");
        assert!(
            shared_cache
                .get_if_cached(sparse_slice.identity_key())
                .is_some()
        );
        assert!(
            char_acc.char_len_evals <= L,
            "char scans {} must be bounded by live codes {L}",
            char_acc.char_len_evals
        );
        assert!(char_acc.char_len_evals > 0);
        let batch = char_acc
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit");
        let ls = batch
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("l");
        assert!(ls.iter().flatten().all(|v| v > 0.0));

        byte_acc.clear_derived_key_cache();
        multi_acc.clear_derived_key_cache();
        char_acc.clear_derived_key_cache();
        drop(shared_cache);
        drop((byte_acc, multi_acc, char_acc, byte_res, multi_res, char_res));
        assert_eq!(pool.reserved(), 0);

        // Tight accumulator pool rejects canonical scratch admission and still
        // settles every reservation.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let mut tight_acc = DictGroupAccumulator::new(&byte_aggs);
        tight_acc
            .set_derived_key_cache(Some(Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)))));
        let mut tight_res = FusedReservation::new("tight", &tight_pool);
        let err = tight_acc
            .consume_live_codes_with_reservation(
                slice,
                &counter,
                &flush_ctx,
                Some((&mut tight_res, 0)),
            )
            .expect_err("tight pool must reject admission");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        tight_acc.clear_derived_key_cache();
        drop((tight_acc, tight_res));
        assert_eq!(tight_pool.reserved(), 0);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies native zero-copy `REGEXP_REPLACE(referer, '^https?://(?:www\.)?([^/]+)/.*$', '\1')`
    /// + `AVG(LENGTH(referer))` + `COUNT(*)` + `MIN(referer)` countwalk:
    /// - executes via the native `PrefixDelimExtract` path (`native_derived_flushes > 0`),
    /// - reuses [`DerivedDictKeyCache`] across repeated flushes / workers
    ///   (`misses == 1, hits >= 1`),
    /// - produces bit-identical results to DataFusion `expr.evaluate` fallback
    ///   across `http://`, `https://`, `www.`, `http://www./path`, non-URLs,
    ///   empty string `""`, multi-byte UTF-8, trailing newline `\n`, and `NULL`,
    /// - settles `pool.reserved() == 0` on success, OOM, and cancel.
    #[test]
    fn native_prefix_delim_countwalk_cache_reuse_parity_and_pool_bounds() {
        use std::collections::HashMap;

        use super::{DerivedDictKeyCache, LengthMetric};
        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;
        use arrow::array::{ArrayRef, Float64Array, Int64Array, StringArray, StringViewArray};
        use arrow::datatypes::FieldRef;
        use arrow::record_batch::RecordBatch;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::functions::regex::regexp_replace;
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;
        use tokio_util::sync::CancellationToken;

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        let dict_entries: Vec<Option<&str>> = vec![
            Some(""),
            Some("http://example.com/a"),
            Some("http://example.com/b/c"),
            Some("http://www.example.com/index.html"),
            Some("https://www.example.com/caf\u{00e9}"),
            Some("http://www./edge"),
            Some("https://news.ycombinator.com/item?id=1"),
            Some("http://multi.org/line1\nline2"),
            Some("not-a-url"),
            None,
        ];
        let vbv = VarBinViewArray::from_iter_nullable_str(dict_entries.clone());
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let dict_slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };

        let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
        let udf = regexp_replace();
        let regex_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            udf,
            vec![
                Arc::new(Column::new("referer", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
                )))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
            ],
            Arc::new(Field::new("k", DataType::Utf8View, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));

        let aggs = vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::CharLength,
            },
            DictGroupAggKind::CountStar,
            DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8,
            },
        ];

        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(dict_entries.len());
        let code_freqs: &[(u32, usize)] = &[
            (0, 3),
            (1, 5),
            (2, 4),
            (3, 6),
            (4, 2),
            (5, 3),
            (6, 7),
            (7, 2),
            (8, 4),
            (9, 5),
        ];
        let mut tile_codes: Vec<u32> = Vec::new();
        for &(code, freq) in code_freqs {
            for _ in 0..freq {
                tile_codes.push(code);
            }
        }
        counter
            .consume_tile(PrimitiveTile {
                values: &tile_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");

        // Simulate two workers flushing the exact same dictionary through one
        // shared query-scoped `DerivedDictKeyCache`.
        let shared_cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
        let mut w0 = DictGroupAccumulator::new(&aggs);
        w0.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
        let mut w0_res = FusedReservation::new("w0", &pool);

        let mut w1 = DictGroupAccumulator::new(&aggs);
        w1.set_derived_key_cache(Some(Arc::clone(&shared_cache)));
        let mut w1_res = FusedReservation::new("w1", &pool);

        let flush_ctx = DictFlushCtx {
            source_field: &source_field,
            key_expr: Some(&regex_expr),
            work_diag: None,
            cancel: None,
        };
        w0.consume_live_codes_with_reservation(
            dict_slice.clone(),
            &counter,
            &flush_ctx,
            Some((&mut w0_res, 0)),
        )
        .expect("w0 flush");
        w1.consume_live_codes_with_reservation(
            dict_slice.clone(),
            &counter,
            &flush_ctx,
            Some((&mut w1_res, 0)),
        )
        .expect("w1 flush");

        assert_eq!(w0.native_derived_flushes(), 1);
        assert_eq!(w1.native_derived_flushes(), 1);
        assert_eq!(
            shared_cache.hit_miss_counts(),
            (1, 1),
            "second worker flush must hit shared DerivedDictKeyCache with 1 miss + 1 hit"
        );
        w0.clear_derived_key_cache();
        w1.clear_derived_key_cache();
        drop(shared_cache);

        // Reference via DataFusion `expr.evaluate` fallback path on exact same rows.
        let mut flat_rows: Vec<Option<&str>> = Vec::new();
        for &(code, freq) in code_freqs {
            for _ in 0..freq {
                flat_rows.push(dict_entries[code as usize]);
            }
        }
        let arrow_arr: ArrayRef = Arc::new(StringViewArray::from(flat_rows));
        let mut expected_acc = DictGroupAccumulator::new(&aggs);
        expected_acc
            .consume_fallback_arrow(&arrow_arr, None, &source_field, Some(&regex_expr), None)
            .expect("fallback");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("l", DataType::Float64, true),
            Field::new("c", DataType::Int64, false),
            Field::new("mn", DataType::Utf8, true),
        ]));
        let extract = |batch: &RecordBatch| {
            let ks = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("k");
            let ls = batch
                .column(1)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("l");
            let cs = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            let mns = batch
                .column(3)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("mn");
            let mut map: HashMap<Option<String>, (Option<u64>, i64, Option<String>)> =
                HashMap::new();
            for i in 0..batch.num_rows() {
                let k = (!ks.is_null(i)).then(|| ks.value(i).to_owned());
                let l = (!ls.is_null(i)).then(|| ls.value(i).to_bits());
                let c = cs.value(i);
                let mn = (!mns.is_null(i)).then(|| mns.value(i).to_owned());
                map.insert(k, (l, c, mn));
            }
            map
        };

        let w0_batch = w0
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit w0");
        let w1_batch = w1
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit w1");
        let exp_batch = expected_acc
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit expected");
        assert_eq!(extract(&w0_batch), extract(&exp_batch));
        assert_eq!(extract(&w1_batch), extract(&exp_batch));

        drop(w0);
        drop(w0_res);
        drop(w1);
        drop(w1_res);
        assert_eq!(pool.reserved(), 0);

        // Tight pool rejection + cancellation settle to 0 reserved bytes.
        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let mut tiny_acc = DictGroupAccumulator::new(&aggs);
        tiny_acc.set_derived_key_cache(Some(Arc::new(DerivedDictKeyCache::new(Arc::clone(
            &tiny_pool,
        )))));
        let mut tiny_res = FusedReservation::new("tiny_q28", &tiny_pool);
        let err = tiny_acc
            .consume_live_codes_with_reservation(
                dict_slice.clone(),
                &counter,
                &flush_ctx,
                Some((&mut tiny_res, 0)),
            )
            .expect_err("64-byte pool must reject native derived group allocation");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        drop(tiny_acc);
        drop(tiny_res);
        assert_eq!(tiny_pool.reserved(), 0);

        let cancel_tok = CancellationToken::new();
        cancel_tok.cancel();
        let cancel_ctx = DictFlushCtx {
            source_field: &source_field,
            key_expr: Some(&regex_expr),
            work_diag: None,
            cancel: Some(&cancel_tok),
        };
        let mut cancel_acc = DictGroupAccumulator::new(&aggs);
        let mut cancel_res = FusedReservation::new("cancel_q28", &pool);
        let cancel_err = cancel_acc
            .consume_live_codes_with_reservation(
                dict_slice,
                &counter,
                &cancel_ctx,
                Some((&mut cancel_res, 0)),
            )
            .expect_err("cancelled token must abort native derived countwalk");
        assert!(matches!(cancel_err, DataFusionError::Execution(_)));
        drop(cancel_acc);
        drop(cancel_res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies single-flight coordination and full memory accounting in
    /// [`DerivedDictKeyCache::get_or_build_prefix_delim`]:
    /// - 8 concurrent threads missing on the same dictionary identity serialize
    ///   through the per-key slot so the derived table is built strictly once
    ///   (`misses == 1`, `hits == 7`) and all threads receive the exact same
    ///   `Arc` instance;
    /// - the cache reservation charges pinned `DictValuesSlice::owned_heap_bytes()`
    ///   plus entry/map storage while retained, and settles to `pool.reserved() == 0`
    ///   on drop.
    #[test]
    fn derived_dict_key_cache_single_flight_concurrent_misses_build_once() {
        use std::sync::Barrier;

        use super::DerivedDictKeyCache;
        use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        let entries: Vec<Option<String>> = (0..512_usize)
            .map(|i| Some(format!("https://www.host-{:02}.example/path/{i}", i % 16)))
            .collect();
        let refs: Vec<Option<&str>> = entries.iter().map(|s| s.as_deref()).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let dict_slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };
        let pinned_heap = dict_slice.owned_heap_bytes();
        assert!(
            pinned_heap > 0,
            "VarBinView dict must report non-zero owned_heap_bytes"
        );

        let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
        let threads = 8_usize;
        let barrier = Arc::new(Barrier::new(threads));
        let pattern = PrefixDelimPattern { strip_www: true };

        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let cache_t = Arc::clone(&cache);
                let barrier_t = Arc::clone(&barrier);
                let slice_t = dict_slice.clone();
                std::thread::spawn(move || {
                    barrier_t.wait();
                    cache_t
                        .get_or_build_prefix_delim(&slice_t, pattern, None)
                        .expect("get_or_build")
                        .expect("cached entry")
                })
            })
            .collect();

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join"))
            .collect();
        for res in &results[1..] {
            assert!(
                Arc::ptr_eq(&results[0], res),
                "all concurrent misses must share the exact same Arc"
            );
        }
        assert_eq!(
            cache.hit_miss_counts(),
            (threads - 1, 1),
            "single-flight slot must build once (1 miss, {} hits)",
            threads - 1
        );
        assert!(
            pool.reserved() >= pinned_heap + 512 * size_of::<[u64; 2]>(),
            "cache reservation ({}) must include pinned dict heap ({pinned_heap}) + 16B/code fingerprints",
            pool.reserved()
        );

        drop(results);
        drop(cache);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that repeated rejected misses on [`DerivedDictKeyCache`] under
    /// a tight `MemoryPool` stay strictly bounded by the pool (never leaving
    /// uncharged map/slot allocations) and settle to `pool.reserved() == 0` on
    /// drop.
    #[test]
    fn derived_dict_key_cache_repeated_rejected_misses_stay_bounded_and_settle_to_zero() {
        use super::DerivedDictKeyCache;
        use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pattern = PrefixDelimPattern { strip_www: true };

        // Budget large enough for a few map slots (~1 KiB) but far too small
        // for any 256-entry dictionary cache table (> 4 KiB).
        let tight_budget = 1_024_usize;
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_budget));
        let cache = DerivedDictKeyCache::new(Arc::clone(&tight_pool));

        for d in 0..32_usize {
            let entries: Vec<Option<String>> = (0..256_usize)
                .map(|i| Some(format!("https://www.d{d}-host-{i}.example/p/{i}")))
                .collect();
            let refs: Vec<Option<&str>> = entries.iter().map(|s| s.as_deref()).collect();
            let vbv = VarBinViewArray::from_iter_nullable_str(refs);
            let validity = vbv
                .validity()
                .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
                .expect("mask");
            let dict_slice = DictValuesSlice::VarBinView {
                values: vbv,
                validity,
            };
            let res = cache
                .get_or_build_prefix_delim(&dict_slice, pattern, None)
                .expect("rejected cache miss must degrade gracefully to Ok(None)");
            assert!(res.is_none());
            assert!(
                tight_pool.reserved() <= tight_budget,
                "reserved {} exceeded tight budget {tight_budget}",
                tight_pool.reserved()
            );
        }

        assert_eq!(cache.hit_miss_counts(), (0, 0));
        drop(cache);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies `AvgLengthSameCol`, `SumLengthSameCol`, `MinLengthSameCol`, and
    /// `MaxLengthSameCol` across:
    /// - dictionary code-domain folding (multi-byte UTF-8, empty string, NULL),
    /// - `AggregateOutputMode::Partial` 2-column `[UInt64, Float64]` emission
    ///   (including `(NULL, NULL)` for all-NULL groups),
    /// - cross-accumulator `merge_from` and `merge_selected_from`, and
    /// - non-dictionary `StringViewArray` fallback parity.
    #[test]
    fn dict_length_riders_partial_merge_and_fallback_parity() {
        use std::collections::HashMap;

        use super::LengthMetric;
        use arrow::array::{
            ArrayRef, Float64Array, Int32Array, Int64Array, StringViewArray, UInt64Array,
        };
        use arrow::datatypes::FieldRef;
        use arrow::record_batch::RecordBatch;

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let source_field: FieldRef = Arc::new(Field::new("s", DataType::Utf8, true));

        let aggs = vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::CharLength,
            },
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::ByteLength,
            },
            DictGroupAggKind::SumLengthSameCol {
                metric: LengthMetric::CharLength,
                output_type: DataType::Int64,
            },
            DictGroupAggKind::MinLengthSameCol {
                metric: LengthMetric::CharLength,
                output_type: DataType::Int32,
            },
            DictGroupAggKind::MaxLengthSameCol {
                metric: LengthMetric::ByteLength,
                output_type: DataType::Int64,
            },
            DictGroupAggKind::CountStar,
        ];

        // Dict 1: "café" (4 chars, 5 bytes), "🚀" (1 char, 4 bytes), "" (0/0), NULL.
        let dict_vals =
            VarBinViewArray::from_iter_nullable_str([Some("café"), Some("🚀"), Some(""), None]);
        let dict_mask = dict_vals
            .validity()
            .and_then(|v| v.execute_mask(dict_vals.len(), &mut ctx))
            .expect("mask");
        let dict_slice = DictValuesSlice::VarBinView {
            values: dict_vals,
            validity: dict_mask,
        };

        let mut counter1 = SliceCodeCounter::default();
        counter1.prepare_for_dict(4);
        // 3x "café", 1x "🚀", 1x "", 1x NULL (via dict entry), plus 2x NULL (via code validity).
        let valid_codes = [0u32, 0, 0, 1, 2, 3];
        counter1
            .consume_tile(PrimitiveTile {
                values: &valid_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume valid tile");
        let null_codes = [0u32, 0];
        counter1
            .consume_tile(PrimitiveTile {
                values: &null_codes,
                validity: TileValidity::AllNull,
            })
            .expect("consume null tile");

        let mut acc1 = DictGroupAccumulator::new(&aggs);
        acc1.consume_live_codes(
            dict_slice.clone(),
            &counter1,
            &source_field,
            None,
            None,
            None,
        )
        .expect("consume acc1");

        // Verify Partial mode emits 2 columns [UInt64, Float64] per AvgLengthSameCol.
        let partial_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, true),
            Field::new("avg_c_cnt", DataType::UInt64, true),
            Field::new("avg_c_sum", DataType::Float64, true),
            Field::new("avg_b_cnt", DataType::UInt64, true),
            Field::new("avg_b_sum", DataType::Float64, true),
            Field::new("sum_c", DataType::Int64, true),
            Field::new("min_c", DataType::Int32, true),
            Field::new("max_b", DataType::Int64, true),
            Field::new("cnt", DataType::Int64, false),
        ]));
        let partial_batch = acc1
            .emit_batch(
                &partial_schema,
                &DataType::Utf8,
                AggregateOutputMode::Partial,
                None,
                None,
            )
            .expect("emit partial");
        assert_eq!(partial_batch.num_columns(), 9);
        assert_eq!(partial_batch.num_rows(), 4);

        let keys = partial_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let avg_c_cnt = partial_batch
            .column(1)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .expect("avg_c_cnt");
        let avg_c_sum = partial_batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg_c_sum");
        let avg_b_cnt = partial_batch
            .column(3)
            .as_any()
            .downcast_ref::<UInt64Array>()
            .expect("avg_b_cnt");
        let avg_b_sum = partial_batch
            .column(4)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avg_b_sum");
        let sum_c = partial_batch
            .column(5)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("sum_c");
        let min_c = partial_batch
            .column(6)
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("min_c");
        let max_b = partial_batch
            .column(7)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("max_b");
        let cnt = partial_batch
            .column(8)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt");

        for r in 0..partial_batch.num_rows() {
            if keys.is_null(r) {
                assert!(avg_c_cnt.is_null(r));
                assert!(avg_c_sum.is_null(r));
                assert!(avg_b_cnt.is_null(r));
                assert!(avg_b_sum.is_null(r));
                assert!(sum_c.is_null(r));
                assert!(min_c.is_null(r));
                assert!(max_b.is_null(r));
                assert_eq!(cnt.value(r), 3);
            } else if keys.value(r) == "café" {
                assert_eq!(avg_c_cnt.value(r), 3);
                assert!((avg_c_sum.value(r) - 12.0).abs() < 1e-12);
                assert_eq!(avg_b_cnt.value(r), 3);
                assert!((avg_b_sum.value(r) - 15.0).abs() < 1e-12);
                assert_eq!(sum_c.value(r), 12);
                assert_eq!(min_c.value(r), 4);
                assert_eq!(max_b.value(r), 5);
                assert_eq!(cnt.value(r), 3);
            }
        }

        // Fallback non-dictionary StringViewArray must match dictionary merge parity.
        let mut fallback_acc = DictGroupAccumulator::new(&aggs);
        let fallback_arr: ArrayRef = Arc::new(StringViewArray::from(vec![
            Some("café"),
            Some("café"),
            Some("café"),
            Some("🚀"),
            Some(""),
            None,
            None,
            None,
        ]));
        fallback_acc
            .consume_fallback_arrow(&fallback_arr, None, &source_field, None, None)
            .expect("consume fallback");

        let final_schema = Arc::new(Schema::new(vec![
            Field::new("s", DataType::Utf8, true),
            Field::new("avg_c", DataType::Float64, true),
            Field::new("avg_b", DataType::Float64, true),
            Field::new("sum_c", DataType::Int64, true),
            Field::new("min_c", DataType::Int32, true),
            Field::new("max_b", DataType::Int64, true),
            Field::new("cnt", DataType::Int64, false),
        ]));

        // Also exercise merge_from with a second identical accumulator.
        let mut acc2 = DictGroupAccumulator::new(&aggs);
        acc2.consume_live_codes(dict_slice, &counter1, &source_field, None, None, None)
            .expect("consume acc2");
        acc1.merge_from(acc2).expect("merge_from");
        fallback_acc
            .consume_fallback_arrow(&fallback_arr, None, &source_field, None, None)
            .expect("consume fallback 2");

        let dict_final = acc1
            .emit_batch(
                &final_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit dict final");
        let fb_final = fallback_acc
            .emit_batch(
                &final_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit fallback final");

        let to_map = |b: &RecordBatch| {
            let k = b.column(0).as_any().downcast_ref::<StringArray>().unwrap();
            let ac = b.column(1).as_any().downcast_ref::<Float64Array>().unwrap();
            let ab = b.column(2).as_any().downcast_ref::<Float64Array>().unwrap();
            let sc = b.column(3).as_any().downcast_ref::<Int64Array>().unwrap();
            let mc = b.column(4).as_any().downcast_ref::<Int32Array>().unwrap();
            let xb = b.column(5).as_any().downcast_ref::<Int64Array>().unwrap();
            let c = b.column(6).as_any().downcast_ref::<Int64Array>().unwrap();
            let mut m = HashMap::new();
            for r in 0..b.num_rows() {
                m.insert(
                    (!k.is_null(r)).then(|| k.value(r).to_owned()),
                    (
                        (!ac.is_null(r)).then(|| ac.value(r).to_bits()),
                        (!ab.is_null(r)).then(|| ab.value(r).to_bits()),
                        (!sc.is_null(r)).then(|| sc.value(r)),
                        (!mc.is_null(r)).then(|| mc.value(r)),
                        (!xb.is_null(r)).then(|| xb.value(r)),
                        c.value(r),
                    ),
                );
            }
            m
        };
        assert_eq!(to_map(&dict_final), to_map(&fb_final));
    }

    /// Verifies that [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`]
    /// reuses `resolve_scratch` across partitions without extra allocations and
    /// releases all scratch reservations on tight-pool OOM.
    #[test]
    fn compact_candidate_extraction_reuses_scratch_and_settles_on_oom() {
        use super::{
            CompactCandidateExtractCtx, CompactHashBucketTable, CompactHashRecord,
            CompactPartitionBlocks, CompactWorkerRegistry, DictRegistry,
        };
        use crate::oracle::fused::memory::FusedReservation;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        let n_keys = 512_usize;
        let strings: Vec<String> = (0..n_keys).map(|i| format!("reuse_key_{i:04}")).collect();
        let refs: Vec<Option<&str>> = strings.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(refs);
        let val = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let mut reg = DictRegistry::default();
        let slot = reg.register(DictValuesSlice::VarBinView {
            values: vbv,
            validity: val,
        });
        let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

        let records: Vec<CompactHashRecord> = (0..u32::try_from(n_keys).expect("fits u32"))
            .map(|i| CompactHashRecord {
                hash: 0x4200_0000_0000_0000_u64
                    .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9)),
                count: u64::from(i) + 1,
                dict_slot: slot,
                code: i,
            })
            .collect();
        let chunks = vec![(0_u32, CompactPartitionBlocks::from(records))];

        let mut table = CompactHashBucketTable::new();
        let mut table_res = FusedReservation::new("scratch_reuse_tbl", &pool);
        table
            .ingest_partition(&chunks, &mut table_res, 0, None)
            .expect("ingest");
        let spec = DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };

        let (c1, r1) = table
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks,
                workers: &workers,
                spec,
                global_floor: None,
                cancel: None,
                pool: &pool,
                exec_ctx: None,
                render_metrics: None,
            })
            .expect("extract 1");
        assert_eq!(c1.len(), 10);
        let allocs_after_first = table.resolve_scratch.alloc_count;
        assert!(allocs_after_first > 0);
        drop(c1);
        drop(r1);

        let (c2, r2) = table
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks,
                workers: &workers,
                spec,
                global_floor: None,
                cancel: None,
                pool: &pool,
                exec_ctx: None,
                render_metrics: None,
            })
            .expect("extract 2");
        assert_eq!(c2.len(), 10);
        assert_eq!(
            table.resolve_scratch.alloc_count, allocs_after_first,
            "reusing table across extractions must not reallocate scratch"
        );
        drop(c2);
        drop(r2);

        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
        let err = table
            .extract_top_k_candidates_with_ctx(CompactCandidateExtractCtx {
                part_chunks: &chunks,
                workers: &workers,
                spec,
                global_floor: None,
                cancel: None,
                pool: &tight_pool,
                exec_ctx: None,
                render_metrics: None,
            })
            .err()
            .expect("128-byte pool must reject candidate extraction");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(tight_pool.reserved(), 0);

        drop(table);
        drop(table_res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Deterministic realistic-scale test covering:
    /// 1. Derived-key (`REGEXP_REPLACE` host extraction) + `AVG(LENGTH)` +
    ///    `COUNT(*)` + `MIN(str)` with [`DictHavingCountFloor`] and
    ///    [`DictTopKSpec`]: verifies exact parity of surviving groups,
    ///    proves deferred extremum materialization runs ONLY for surviving
    ///    groups (not pruned low-count groups), verifies `Partial` mode does
    ///    not prune groups, and checks `pool.reserved() == 0`.
    /// 2. [`CompactHashBucketTable`] two-stage demand-driven growth on a
    ///    50,000-distinct-key partition (`grow_count <= 3` instead of 8+
    ///    repeated 2x rehashes, 0 additional grows when reused on a second
    ///    partition), while keeping low-cardinality high-duplication partitions
    ///    at 1,024 slots under a tight 48 KiB pool with `pool.reserved() == 0`.
    #[test]
    fn dict_group_having_top_k_defers_extremum_materialization_and_compact_table_avoids_early_grows()
     {
        use std::collections::HashMap;

        use super::{
            CompactHashBucketTable, CompactHashRecord, CompactPartitionBlocks,
            CompactWorkerRegistry, DictGroupAccumulator, DictGroupAggKind, DictHavingCountFloor,
            DictRegistry, DictTopKSpec, DictValuesSlice, LengthMetric,
        };
        use crate::oracle::fused::dictionary::DictWorkDiagnosticCounts;
        use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
        use crate::oracle::fused::memory::FusedReservation;
        use arrow::array::{Float64Array, Int64Array, StringArray};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::functions::regex::regexp_replace;
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
        use datafusion::scalar::ScalarValue;
        use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));

        // --- Part 1: Derived-key + AVG(LENGTH) + COUNT(*) + MIN(referer) with HAVING floor ---
        // Build 500 distinct hosts:
        // - 10 hot hosts with 200 rows each across 2 URLs per host (count = 200)
        // - 490 cold hosts with 5 rows each across 1 URL per host (count = 5)
        let num_hot = 10_usize;
        let num_cold = 490_usize;
        let mut dict_strings: Vec<String> = Vec::with_capacity(num_hot * 2 + num_cold);
        let mut row_codes: Vec<u32> = Vec::new();
        let mut expected: HashMap<String, (i64, u64, String)> = HashMap::new();

        for h in 0..num_hot {
            let host = format!("hot{h:03}.example");
            let u1 = format!("http://www.{host}/a/path_{h:03}");
            let u2 = format!("https://{host}/z/longer_path_{h:03}_extra");
            let c1 = u32::try_from(dict_strings.len()).expect("fits u32");
            dict_strings.push(u1.clone());
            let c2 = u32::try_from(dict_strings.len()).expect("fits u32");
            dict_strings.push(u2.clone());
            for _ in 0..100_usize {
                row_codes.push(c1);
                row_codes.push(c2);
            }
            let len_sum = (u1.chars().count() as u64) * 100 + (u2.chars().count() as u64) * 100;
            let min_ref = if u1 < u2 { u1 } else { u2 };
            expected.insert(host, (200, len_sum, min_ref));
        }
        for c_idx in 0..num_cold {
            let host = format!("cold{c_idx:04}.test");
            let u = format!("https://{host}/item/{c_idx:04}");
            let code = u32::try_from(dict_strings.len()).expect("fits u32");
            dict_strings.push(u.clone());
            for _ in 0..5_usize {
                row_codes.push(code);
            }
            expected.insert(host, (5, (u.chars().count() as u64) * 5, u));
        }

        let dict_refs: Vec<Option<&str>> = dict_strings.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(dict_refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let dict_slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };

        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(dict_strings.len());
        counter
            .consume_tile(PrimitiveTile {
                values: &row_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");

        let source_field = Arc::new(arrow::datatypes::Field::new(
            "referer",
            DataType::Utf8,
            true,
        ));
        let key_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            regexp_replace(),
            vec![
                Arc::new(Column::new("referer", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    "^https?://(?:www\\.)?([^/]+)/.*$".to_owned(),
                )))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some("\\1".to_owned())))),
            ],
            Arc::new(arrow::datatypes::Field::new("k", DataType::Utf8, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));

        let aggs = vec![
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::CharLength,
            },
            DictGroupAggKind::CountStar,
            DictGroupAggKind::MinSameCol {
                data_type: DataType::Utf8,
            },
        ];
        let out_schema = Arc::new(Schema::new(vec![
            arrow::datatypes::Field::new("k", DataType::Utf8, true),
            arrow::datatypes::Field::new("avg_len", DataType::Float64, true),
            arrow::datatypes::Field::new("cnt", DataType::Int64, false),
            arrow::datatypes::Field::new("min_ref", DataType::Utf8, true),
        ]));

        let mut acc = DictGroupAccumulator::new(&aggs);
        acc.consume_live_codes(
            dict_slice,
            &counter,
            &source_field,
            Some(&key_expr),
            None,
            None,
        )
        .expect("consume_live_codes");
        assert_eq!(acc.len(), num_hot + num_cold);

        // Emit with HAVING COUNT(*) >= 100: only the 10 hot groups survive,
        // and deferred extremum materializations must equal exactly 10 (not 500).
        let metrics_having = ExecutionPlanMetricsSet::new();
        let diag_having = DictWorkDiagnosticCounts {
            code_domain_rows: MetricBuilder::new(&metrics_having).counter("cd", 0),
            deferred_materializations: MetricBuilder::new(&metrics_having).counter("dm", 0),
            full_string_fallback_rows: MetricBuilder::new(&metrics_having).counter("fs", 0),
        };
        let mut out_res = FusedReservation::new("having_out", &pool);
        let batch_having = acc
            .emit_batch_with_reservation(
                &super::EmitBatchOpts {
                    output_schema: &out_schema,
                    key_output_type: &DataType::Utf8,
                    output_mode: AggregateOutputMode::Single,
                    top_k: None,
                    having_count_floor: Some(DictHavingCountFloor {
                        count_agg_idx: 1,
                        min_count: 100,
                    }),
                    work_diag: Some(&diag_having),
                },
                Some(&pool),
                Some((&mut out_res, 0)),
            )
            .expect("emit with HAVING floor");
        assert_eq!(batch_having.num_rows(), num_hot);
        assert_eq!(
            diag_having.deferred_materializations.value(),
            num_hot,
            "HAVING floor must defer and skip extremum materialization for all 490 pruned groups"
        );
        let keys = batch_having
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let avgs = batch_having
            .column(1)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avgs");
        let cnts = batch_having
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnts");
        let mins = batch_having
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("mins");
        for row in 0..batch_having.num_rows() {
            let k = keys.value(row);
            let (exp_cnt, exp_len_sum, exp_min) = expected.get(k).expect("expected host");
            assert_eq!(cnts.value(row), *exp_cnt);
            let exp_avg = (*exp_len_sum as f64) / (*exp_cnt as f64);
            assert!((avgs.value(row) - exp_avg).abs() < 1e-9);
            assert_eq!(mins.value(row), exp_min.as_str());
        }
        drop(batch_having);
        drop(out_res);

        // Emit with HAVING COUNT(*) >= 100 AND Top-K limit = 4: only 4 extrema resolved.
        let metrics_tk = ExecutionPlanMetricsSet::new();
        let diag_tk = DictWorkDiagnosticCounts {
            code_domain_rows: MetricBuilder::new(&metrics_tk).counter("cd", 0),
            deferred_materializations: MetricBuilder::new(&metrics_tk).counter("dm", 0),
            full_string_fallback_rows: MetricBuilder::new(&metrics_tk).counter("fs", 0),
        };
        let mut tk_res = FusedReservation::new("having_topk_out", &pool);
        let batch_tk = acc
            .emit_batch_with_reservation(
                &super::EmitBatchOpts {
                    output_schema: &out_schema,
                    key_output_type: &DataType::Utf8,
                    output_mode: AggregateOutputMode::Final,
                    top_k: Some(DictTopKSpec {
                        limit: 4,
                        count_agg_idx: 1,
                        key_tie_break: Some((false, false)),
                    }),
                    having_count_floor: Some(DictHavingCountFloor {
                        count_agg_idx: 1,
                        min_count: 100,
                    }),
                    work_diag: Some(&diag_tk),
                },
                Some(&pool),
                Some((&mut tk_res, 0)),
            )
            .expect("emit with HAVING + Top-K");
        assert_eq!(batch_tk.num_rows(), 4);
        assert_eq!(diag_tk.deferred_materializations.value(), 4);
        drop(batch_tk);
        drop(tk_res);

        // Partial mode must ignore HAVING floor and emit all 500 groups.
        let partial_schema = Arc::new(Schema::new(vec![
            arrow::datatypes::Field::new("k", DataType::Utf8, true),
            arrow::datatypes::Field::new("avg_cnt", DataType::UInt64, true),
            arrow::datatypes::Field::new("avg_sum", DataType::Float64, true),
            arrow::datatypes::Field::new("cnt", DataType::Int64, false),
            arrow::datatypes::Field::new("min_ref", DataType::Utf8, true),
        ]));
        let batch_partial = acc
            .emit_batch_with_reservation(
                &super::EmitBatchOpts {
                    output_schema: &partial_schema,
                    key_output_type: &DataType::Utf8,
                    output_mode: AggregateOutputMode::Partial,
                    top_k: None,
                    having_count_floor: Some(DictHavingCountFloor {
                        count_agg_idx: 1,
                        min_count: 100,
                    }),
                    work_diag: None,
                },
                Some(&pool),
                None,
            )
            .expect("partial emit");
        assert_eq!(batch_partial.num_rows(), num_hot + num_cold);
        drop(batch_partial);
        drop(acc);

        // --- Part 2: CompactHashBucketTable avoids repeated early grows ---
        let high_card = 50_000_usize;
        let hc_vals: Vec<String> = (0..high_card)
            .map(|i| format!("https://u.test/{i:06}"))
            .collect();
        let hc_refs: Vec<Option<&str>> = hc_vals.iter().map(|s| Some(s.as_str())).collect();
        let hc_vbv = VarBinViewArray::from_iter_nullable_str(hc_refs);
        let hc_val = hc_vbv
            .validity()
            .and_then(|v| v.execute_mask(hc_vbv.len(), &mut ctx))
            .expect("mask");
        let mut hc_reg = DictRegistry::default();
        let hc_slot = hc_reg.register(DictValuesSlice::VarBinView {
            values: hc_vbv,
            validity: hc_val,
        });
        let hc_workers = vec![CompactWorkerRegistry::from_registry_for_test(hc_reg)];

        let hc_records: Vec<CompactHashRecord> = (0..u32::try_from(high_card).expect("fits u32"))
            .map(|i| CompactHashRecord {
                hash: 0x5500_0000_0000_0000_u64
                    .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9)),
                count: u64::from(i) + 1,
                dict_slot: hc_slot,
                code: i,
            })
            .collect();
        let hc_chunks = vec![(0_u32, CompactPartitionBlocks::from(hc_records))];

        let mut hc_table = CompactHashBucketTable::new();
        let mut hc_res = FusedReservation::new("hc_table", &pool);
        hc_table
            .ingest_partition(&hc_chunks, &mut hc_res, 0, None)
            .expect("ingest high-cardinality partition");
        assert_eq!(hc_table.occupied, high_card);
        assert!(
            hc_table.grow_count <= 3,
            "expected <= 3 grows (1024 -> 16384 -> 131072) on 50k distinct keys, got {}",
            hc_table.grow_count
        );
        let grows_after_first = hc_table.grow_count;
        let hc_winners = resolve_single_partition_live(
            &mut hc_table,
            &hc_chunks,
            &hc_workers,
            DictTopKSpec {
                limit: 5,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            },
            &pool,
        )
        .expect("resolve hc top-k");
        assert_eq!(hc_winners.len(), 5);
        assert_eq!(hc_winners[0].1, high_card as u64);

        // Reuse on a second 50,000-key partition retains capacity with ZERO additional grows.
        hc_table
            .ingest_partition(&hc_chunks, &mut hc_res, 0, None)
            .expect("ingest second high-cardinality partition");
        assert_eq!(hc_table.grow_count, grows_after_first);
        assert_eq!(hc_table.occupied, high_card);
        drop(hc_table);
        drop(hc_res);
        assert_eq!(pool.reserved(), 0);

        // Low-cardinality high-duplication partition under a tight 48 KiB pool
        // stays at 1,024 slots (32 KiB) and settles `tight_pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(48 * 1024));
        let dup_records: Vec<CompactHashRecord> = (0..5_000_u32)
            .map(|i| CompactHashRecord {
                hash: 0xDD00 + u64::from(i % 6),
                count: 1,
                dict_slot: hc_slot,
                code: i % 6,
            })
            .collect();
        let dup_chunks = vec![(0_u32, CompactPartitionBlocks::from(dup_records))];
        let mut tight_table = CompactHashBucketTable::new();
        let mut tight_res = FusedReservation::new("tight_dup", &tight_pool);
        tight_table
            .ingest_partition(&dup_chunks, &mut tight_res, 0, None)
            .expect("low-cardinality duplicate partition must succeed under 48 KiB pool");
        assert_eq!(tight_table.occupied, 6);
        assert_eq!(tight_table.slots.len(), 1_024);
        drop(tight_table);
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Realistic-scale test verifying O(1) generation-stamped clearing on
    /// [`CompactHashBucketTable`]:
    ///
    /// 1. `size_of::<CompactHashBucket>() == 32` is preserved with `generation: u32`
    ///    and packed `(first_worker_idx: u16, contrib_count: u16)`.
    /// 2. Across multiple disjoint radix partitions (including a large 20,000-key
    ///    partition followed by smaller partitions with lower counts),
    ///    [`CompactHashBucketTable::clear_retain_capacity`] advances
    ///    `current_gen` with ZERO `slots.fill(...)` calls, and stale higher-count
    ///    buckets from earlier generations never leak into `occupied` or
    ///    [`CompactHashBucketTable::extract_top_k_candidates_with_ctx`].
    /// 3. On `u32::MAX -> 1` generation wraparound, `clear_retain_capacity`
    ///    falls back to zero-filling `slots` once and prevents stale `u32::MAX`
    ///    buckets from leaking into the wrapped generation.
    /// 4. Under a tight `MemoryPool` smaller than the initial 32 KiB slot table,
    ///    `ingest_partition` rejects cleanly with `ResourcesExhausted` and
    ///    `tight_pool.reserved() == 0`.
    #[test]
    fn compact_hash_bucket_table_generation_clear_skips_memset_and_handles_wraparound() {
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        use super::{
            CompactHashBucket, CompactHashBucketTable, CompactHashRecord, CompactPartitionBlocks,
            CompactWorkerRegistry, DictRegistry, DictTopKSpec, DictValuesSlice,
        };
        use crate::oracle::fused::memory::FusedReservation;

        assert_eq!(size_of::<CompactHashBucket>(), 32);

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();

        // Build a 25,000-entry dictionary covering all partitions.
        let total_dict = 25_000_usize;
        let dict_vals: Vec<String> = (0..total_dict)
            .map(|i| format!("https://gen-clear.test/p/{i:06}"))
            .collect();
        let dict_refs: Vec<Option<&str>> = dict_vals.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(dict_refs);
        let val = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let mut reg = DictRegistry::default();
        let dict_slot = reg.register(DictValuesSlice::VarBinView {
            values: vbv,
            validity: val,
        });
        let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

        let make_partition = |start: u32, len: u32, base_count: u64| {
            let recs: Vec<CompactHashRecord> = (start..start + len)
                .map(|i| CompactHashRecord {
                    hash: 0x7100_0000_0000_0000_u64
                        .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                    count: base_count + u64::from(i - start) + 1,
                    dict_slot,
                    code: i,
                })
                .collect();
            vec![(0_u32, CompactPartitionBlocks::from(recs))]
        };

        let mut table = CompactHashBucketTable::new();
        let mut res = FusedReservation::new("gen_clear_table", &pool);
        assert_eq!(table.current_gen, 1);
        assert_eq!(table.clear_full_fills, 0);

        // Clearing an already-empty table is a no-op (does not advance gen or fill).
        table.clear_retain_capacity();
        assert_eq!(table.current_gen, 1);
        assert_eq!(table.clear_full_fills, 0);

        // Partition 0: 20,000 distinct keys with very large counts (1_000_001..=1_020_000).
        // Grows slots to 32,768.
        let p0 = make_partition(0, 20_000, 1_000_000);
        table
            .ingest_partition(&p0, &mut res, 0, None)
            .expect("ingest p0");
        assert_eq!(table.occupied, 20_000);
        assert_eq!(table.current_gen, 1);
        assert_eq!(table.clear_full_fills, 0);
        let retained_slots = table.slots.len();
        assert!(retained_slots >= 32_768);
        let grows_after_p0 = table.grow_count;

        let spec = DictTopKSpec {
            limit: 5,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let w0 = resolve_single_partition_live(&mut table, &p0, &workers, spec, &pool)
            .expect("resolve p0");
        assert_eq!(w0.len(), 5);
        assert_eq!(w0[0].1, 1_020_000);
        assert_eq!(w0[0].0, dict_vals[19_999].as_bytes());

        // Partitions 1..=4: disjoint smaller partitions with MUCH lower counts.
        // Every clear must advance `current_gen` in O(1) with ZERO full fills,
        // retain `slots.len()`, and never leak stale high-count buckets from p0.
        let followups: [(u32, u32, u64); 4] = [
            (20_000, 500, 100),
            (20_500, 2_000, 50),
            (22_500, 100, 10),
            (22_600, 1_500, 5),
        ];
        for (idx, &(start, len, base_count)) in followups.iter().enumerate() {
            let part = make_partition(start, len, base_count);
            table
                .ingest_partition(&part, &mut res, 0, None)
                .expect("ingest followup partition");
            assert_eq!(table.occupied, len as usize);
            assert_eq!(table.slots.len(), retained_slots);
            assert_eq!(table.grow_count, grows_after_p0);
            assert_eq!(
                table.current_gen,
                u32::try_from(idx + 2).expect("small gen")
            );
            assert_eq!(
                table.clear_full_fills, 0,
                "generation clear must skip full slot memset on normal partitions"
            );

            let winners = resolve_single_partition_live(&mut table, &part, &workers, spec, &pool)
                .expect("resolve followup partition");
            assert_eq!(winners.len(), 5);
            let expected_top_count = base_count + u64::from(len);
            let expected_top_code = (start + len - 1) as usize;
            assert_eq!(winners[0].1, expected_top_count);
            assert_eq!(winners[0].0, dict_vals[expected_top_code].as_bytes());
        }

        // Verify `u32::MAX -> 1` wraparound fallback clears all stale slots cleanly.
        table.clear_retain_capacity();
        table.current_gen = u32::MAX;
        let p_max = make_partition(24_100, 400, 9_000_000);
        table
            .ingest_partition(&p_max, &mut res, 0, None)
            .expect("ingest at gen u32::MAX");
        assert_eq!(table.occupied, 400);
        assert_eq!(table.current_gen, u32::MAX);
        assert_eq!(table.clear_full_fills, 0);

        // Next partition triggers wraparound (`u32::MAX -> 0 -> 1` + full fill).
        let p_wrap = make_partition(24_500, 200, 1);
        table
            .ingest_partition(&p_wrap, &mut res, 0, None)
            .expect("ingest after u32::MAX wraparound");
        assert_eq!(table.occupied, 200);
        assert_eq!(table.current_gen, 1);
        assert_eq!(
            table.clear_full_fills, 1,
            "u32::MAX wraparound must fall back to exactly one full slot clear"
        );
        let w_wrap = resolve_single_partition_live(&mut table, &p_wrap, &workers, spec, &pool)
            .expect("resolve after wraparound");
        assert_eq!(w_wrap.len(), 5);
        assert_eq!(w_wrap[0].1, 201);
        assert_eq!(w_wrap[0].0, dict_vals[24_699].as_bytes());

        drop(table);
        drop(res);
        assert_eq!(pool.reserved(), 0);

        // Tight-pool OOM: 16 KiB pool rejects the initial 32 KiB slot table
        // cleanly and settles `tight_pool.reserved() == 0`.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024));
        let mut oom_table = CompactHashBucketTable::new();
        let mut oom_res = FusedReservation::new("gen_clear_oom", &tight_pool);
        let oom_err = oom_table
            .ingest_partition(&p_wrap, &mut oom_res, 0, None)
            .expect_err("16 KiB pool must reject 32 KiB CompactHashBucketTable");
        assert!(
            matches!(oom_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {oom_err:?}"
        );
        drop(oom_table);
        drop(oom_res);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Realistic-scale test verifying pre-sized bounded [`CompactHashBucketTable`]
    /// zero-relocation ingest, O(1) generation-stamped reuse across warm repeated
    /// partitions, and bounded overflow subdivision with exact aggregate counts.
    #[test]
    fn test_wave_r3_presized_compact_hash_table_zero_relocation_and_overflow() {
        use std::collections::HashMap;

        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        use super::{
            CompactBoundedIngestStatus, CompactHashBucket, CompactHashBucketTable,
            CompactHashRecord, CompactHashSubSplit, CompactPartitionBlocks, CompactWorkerRegistry,
            DictRegistry, DictTopKSpec, DictValuesSlice,
        };
        use crate::oracle::fused::memory::FusedReservation;

        assert_eq!(size_of::<CompactHashBucket>(), 32);

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));

        // --- Part 1: 65,536 unique keys with 131,072 pre-sized bounded buckets ---
        let unique_keys = 65_536_usize;
        let expected_bucket_cap = 131_072_usize;
        let expected_storage_bytes = 4_194_304_usize;

        let mut table = CompactHashBucketTable::new();
        let mut res = FusedReservation::new("bounded_presized_table", &pool);
        table
            .reserve_bounded(unique_keys, &mut res, 0)
            .expect("reserve bounded table for 65,536 unique keys");

        assert_eq!(table.bucket_capacity(), expected_bucket_cap);
        assert_eq!(table.bucket_storage_bytes(), expected_storage_bytes);
        assert_eq!(table.allocated_bytes(), expected_storage_bytes);
        assert_eq!(res.reserved(), expected_storage_bytes);
        assert_eq!(table.ingest_table_growths(), 0);
        assert_eq!(table.relocated_live_buckets(), 0);
        assert_eq!(table.partition_clear_slot_writes(), 0);
        assert_eq!(table.overflow_subdivisions(), 0);

        // Separate upfront reservation from ingest counters.
        table.reset_counters();
        assert_eq!(table.table_allocation_bytes(), 0);
        let initial_slots_ptr = table.slots.as_ptr();

        // Build 3 partitions of 65,536 unique keys each (2 records per key =
        // 131,072 records per partition) to exercise cold ingest + warm reuse.
        for part_idx in 0_u64..3 {
            let hash_seed = 0x1000_0000_0000_0000_u64.wrapping_add(part_idx << 48);
            let mut records = Vec::with_capacity(unique_keys * 2);
            let mut expected_total_sum = 0_u64;
            for i in 0..u32::try_from(unique_keys).expect("fits u32") {
                let h = hash_seed.wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                let c1 = u64::from(i) + 1 + part_idx;
                let c2 = (u64::from(i) % 17) + 3;
                expected_total_sum = expected_total_sum.saturating_add(c1).saturating_add(c2);
                records.push(CompactHashRecord {
                    hash: h,
                    count: c1,
                    dict_slot: 0,
                    code: i,
                });
                records.push(CompactHashRecord {
                    hash: h,
                    count: c2,
                    dict_slot: 0,
                    code: i,
                });
            }
            let chunks = vec![(0_u32, CompactPartitionBlocks::from(records))];

            // Warm reserve_bounded on repeated partitions must be a zero-alloc no-op.
            table
                .reserve_bounded(unique_keys, &mut res, 0)
                .expect("warm reserve_bounded");

            let status = table
                .try_ingest_partition_bounded(&chunks, CompactHashSubSplit::default(), None)
                .expect("bounded ingest partition");
            assert_eq!(
                status,
                CompactBoundedIngestStatus::Complete {
                    folded_records: unique_keys * 2,
                }
            );
            assert_eq!(table.occupied(), unique_keys);

            let c = table.counters();
            assert_eq!(c.bucket_capacity, expected_bucket_cap);
            assert_eq!(c.bucket_storage_bytes, expected_storage_bytes);
            assert_eq!(c.ingest_table_growths, 0);
            assert_eq!(c.relocated_live_buckets, 0);
            assert_eq!(c.partition_clear_slot_writes, 0);
            assert_eq!(c.overflow_subdivisions, 0);
            assert_eq!(c.table_allocation_bytes, 0);
            assert_eq!(table.slots.as_ptr(), initial_slots_ptr);
            assert_eq!(res.reserved(), expected_storage_bytes);

            let mut observed_keys = 0_usize;
            let mut observed_sum = 0_u64;
            table.for_each_live_bucket(|_, total_count| {
                observed_keys += 1;
                observed_sum = observed_sum.saturating_add(total_count);
            });
            assert_eq!(observed_keys, unique_keys);
            assert_eq!(observed_sum, expected_total_sum);
        }

        drop(table);
        drop(res);
        assert_eq!(pool.reserved(), 0);

        // --- Part 2: Forced-overflow fixture with bounded subdivision ---
        let vx_session = vortex::session::VortexSession::empty();
        let mut ctx = vx_session.create_execution_ctx();
        let overflow_unique_keys = 4_096_usize;
        let dict_vals: Vec<String> = (0..overflow_unique_keys)
            .map(|i| format!("https://overflow.test/k/{i:05}"))
            .collect();
        let dict_refs: Vec<Option<&str>> = dict_vals.iter().map(|s| Some(s.as_str())).collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(dict_refs);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("mask");
        let mut reg = DictRegistry::default();
        let dict_slot = reg.register(DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        });
        let workers = vec![CompactWorkerRegistry::from_registry_for_test(reg)];

        // Build multi-record partition across 2 chunks (3 records per unique key).
        let mut expected_by_hash: HashMap<u64, u64> = HashMap::with_capacity(overflow_unique_keys);
        let mut expected_by_key: Vec<(Vec<u8>, u64)> = Vec::with_capacity(overflow_unique_keys);
        let mut chunk_a = Vec::with_capacity(overflow_unique_keys * 2);
        let mut chunk_b = Vec::with_capacity(overflow_unique_keys);
        for i in 0..u32::try_from(overflow_unique_keys).expect("fits u32") {
            let h = 0x5500_0000_0000_0000_u64
                .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let c1 = u64::from(i) * 3 + 1;
            let c2 = (u64::from(i) % 29) + 5;
            let c3 = (u64::from(i) % 13) + 2;
            let total = c1 + c2 + c3;
            expected_by_hash.insert(h, total);
            expected_by_key.push((dict_vals[i as usize].as_bytes().to_vec(), total));
            chunk_a.push(CompactHashRecord {
                hash: h,
                count: c1,
                dict_slot,
                code: i,
            });
            chunk_a.push(CompactHashRecord {
                hash: h,
                count: c2,
                dict_slot,
                code: i,
            });
            chunk_b.push(CompactHashRecord {
                hash: h,
                count: c3,
                dict_slot,
                code: i,
            });
        }
        let overflow_chunks = vec![
            (0_u32, CompactPartitionBlocks::from(chunk_a)),
            (0_u32, CompactPartitionBlocks::from(chunk_b)),
        ];

        // Reserve a deliberately small bounded table (256 expected keys -> 512
        // buckets, 70% load limit = 358 << 4,096 unique keys).
        let mut overflow_table = CompactHashBucketTable::new();
        let mut overflow_res = FusedReservation::new("bounded_overflow_table", &pool);
        overflow_table
            .reserve_bounded(256, &mut overflow_res, 0)
            .expect("reserve small bounded table");
        assert_eq!(overflow_table.bucket_capacity(), 512);
        assert_eq!(overflow_table.bucket_storage_bytes(), 512 * 32);
        overflow_table.reset_counters();
        let overflow_slots_ptr = overflow_table.slots.as_ptr();

        // Direct bounded ingest must return an explicit Overflowed signal with
        // zero growth and zero relocation.
        let direct_status = overflow_table
            .try_ingest_partition_bounded(&overflow_chunks, CompactHashSubSplit::default(), None)
            .expect("direct bounded ingest");
        assert!(
            matches!(direct_status, CompactBoundedIngestStatus::Overflowed { .. }),
            "expected explicit Overflowed signal, got {direct_status:?}"
        );
        assert_eq!(overflow_table.ingest_table_growths(), 0);
        assert_eq!(overflow_table.relocated_live_buckets(), 0);
        assert_eq!(overflow_table.table_allocation_bytes(), 0);
        assert_eq!(overflow_table.bucket_capacity(), 512);

        // Full bounded fold with automatic overflow subdivision must visit
        // every unique key in exactly one leaf and produce 100% exact counts
        // and Top-K winners without ever growing or relocating the table.
        let top_k_spec = DictTopKSpec {
            limit: 10,
            count_agg_idx: 0,
            key_tie_break: Some((false, false)),
        };
        let mut observed_by_hash: HashMap<u64, u64> = HashMap::with_capacity(overflow_unique_keys);
        let mut leaf_count = 0_usize;
        let mut merged_winners: Vec<(Vec<u8>, u64)> = Vec::new();
        overflow_table
            .fold_partition_bounded(&overflow_chunks, None, |leaf_table, _split| {
                leaf_count += 1;
                leaf_table.for_each_live_bucket(|h, cnt| {
                    let prev = observed_by_hash.insert(h, cnt);
                    assert!(
                        prev.is_none(),
                        "hash {h:#x} must not appear in more than one leaf sub-partition"
                    );
                });
                let mut leaf_winners = resolve_single_partition_live(
                    leaf_table,
                    &overflow_chunks,
                    &workers,
                    top_k_spec,
                    &pool,
                )?;
                merged_winners.append(&mut leaf_winners);
                Ok(())
            })
            .expect("fold_partition_bounded");

        let oc = overflow_table.counters();
        assert!(
            oc.overflow_subdivisions > 0,
            "forced-overflow fixture must trigger bounded subdivision"
        );
        assert!(leaf_count > 1, "expected multiple subdivided leaves");
        assert_eq!(oc.ingest_table_growths, 0);
        assert_eq!(oc.relocated_live_buckets, 0);
        assert_eq!(oc.partition_clear_slot_writes, 0);
        assert_eq!(oc.table_allocation_bytes, 0);
        assert_eq!(oc.bucket_capacity, 512);
        assert_eq!(oc.bucket_storage_bytes, 512 * 32);
        assert_eq!(overflow_table.slots.as_ptr(), overflow_slots_ptr);

        assert_eq!(observed_by_hash.len(), overflow_unique_keys);
        assert_eq!(observed_by_hash, expected_by_hash);

        // Verify exact Top-10 winners across subdivided leaves.
        expected_by_key.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        expected_by_key.truncate(10);
        merged_winners.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        merged_winners.truncate(10);
        assert_eq!(merged_winners.len(), 10);
        for ((got_key, got_cnt), (exp_key, exp_cnt)) in merged_winners.iter().zip(&expected_by_key)
        {
            assert_eq!(got_key, exp_key);
            assert_eq!(got_cnt, exp_cnt);
        }

        drop(merged_winners);
        drop(overflow_table);
        drop(overflow_res);

        // --- Part 3: Cold production ingest_partition -> live extract/reduce -> repeated partition ---
        // Regression test verifying generation alignment on cold first ingest
        // (< 700 keys) and zero stale leakage on repeated lower-count partitions.
        let mut cold_table = CompactHashBucketTable::new();
        let mut cold_res = FusedReservation::new("cold_prod_table", &pool);
        let cold_p0_recs: Vec<CompactHashRecord> = (0_u32..200)
            .map(|i| CompactHashRecord {
                hash: 0x3300_0000_0000_0000_u64
                    .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                count: 50_000 + u64::from(i),
                dict_slot,
                code: i,
            })
            .collect();
        let cold_p0 = vec![(0_u32, CompactPartitionBlocks::from(cold_p0_recs))];
        cold_table
            .ingest_partition(&cold_p0, &mut cold_res, 0, None)
            .expect("cold ingest_partition");
        assert_eq!(cold_table.occupied(), 200);
        assert_eq!(cold_table.current_gen, 1);
        assert_eq!(cold_table.ingest_table_growths(), 0);
        assert_eq!(cold_table.relocated_live_buckets(), 0);
        assert_eq!(cold_table.partition_clear_slot_writes(), 0);

        let cold_w0 =
            resolve_single_partition_live(&mut cold_table, &cold_p0, &workers, top_k_spec, &pool)
                .expect("cold live resolve");
        assert_eq!(cold_w0.len(), 10);
        assert_eq!(cold_w0[0].1, 50_199);
        assert_eq!(cold_w0[0].0, dict_vals[199].as_bytes());

        // Repeated partition with much lower counts must reuse slots with zero
        // allocations, zero slot writes, and zero stale gen-1 leakage.
        cold_table.reset_counters();
        let cold_slots_ptr = cold_table.slots.as_ptr();
        let cold_p1_recs: Vec<CompactHashRecord> = (200_u32..320)
            .map(|i| CompactHashRecord {
                hash: 0x3300_0000_0000_0000_u64
                    .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                count: u64::from(i - 200) + 1,
                dict_slot,
                code: i,
            })
            .collect();
        let cold_p1 = vec![(0_u32, CompactPartitionBlocks::from(cold_p1_recs))];
        cold_table
            .ingest_partition(&cold_p1, &mut cold_res, 0, None)
            .expect("repeated ingest_partition");
        assert_eq!(cold_table.occupied(), 120);
        assert_eq!(cold_table.current_gen, 2);
        assert_eq!(cold_table.table_allocation_bytes(), 0);
        assert_eq!(cold_table.partition_clear_slot_writes(), 0);
        assert_eq!(cold_table.ingest_table_growths(), 0);
        assert_eq!(cold_table.relocated_live_buckets(), 0);
        assert_eq!(cold_table.slots.as_ptr(), cold_slots_ptr);

        let cold_w1 =
            resolve_single_partition_live(&mut cold_table, &cold_p1, &workers, top_k_spec, &pool)
                .expect("repeated live resolve");
        assert_eq!(cold_w1.len(), 10);
        assert_eq!(cold_w1[0].1, 120);
        assert_eq!(cold_w1[0].0, dict_vals[319].as_bytes());
        drop(cold_table);
        drop(cold_res);

        // --- Part 4: Production ingest_partition + live candidate extraction overflow routing ---
        // Exercises the exact production call sequence (ingest_partition ->
        // extract_top_k_candidates_with_ctx -> reduce_and_emit_compact_top_k_candidates)
        // when bounded capacity is smaller than unique keys, verifying
        // automatic subdivision and 100% exact Top-10 winners.
        let mut prod_overflow_table = CompactHashBucketTable::new();
        let mut prod_overflow_res = FusedReservation::new("prod_overflow_table", &pool);
        prod_overflow_table
            .reserve_bounded(256, &mut prod_overflow_res, 0)
            .expect("reserve small bounded table for production overflow");
        prod_overflow_table.reset_counters();
        let prod_slots_ptr = prod_overflow_table.slots.as_ptr();

        prod_overflow_table
            .ingest_partition(&overflow_chunks, &mut prod_overflow_res, 0, None)
            .expect("production ingest_partition records overflow without growing");
        assert!(prod_overflow_table.overflowed);
        assert_eq!(prod_overflow_table.ingest_table_growths(), 0);
        assert_eq!(prod_overflow_table.relocated_live_buckets(), 0);
        assert_eq!(prod_overflow_table.table_allocation_bytes(), 0);

        let prod_winners = resolve_single_partition_live(
            &mut prod_overflow_table,
            &overflow_chunks,
            &workers,
            top_k_spec,
            &pool,
        )
        .expect("production live resolve with bounded overflow subdivision");
        assert!(!prod_overflow_table.overflowed);
        assert!(prod_overflow_table.overflow_subdivisions() > 0);
        assert_eq!(prod_overflow_table.ingest_table_growths(), 0);
        assert_eq!(prod_overflow_table.relocated_live_buckets(), 0);
        assert_eq!(prod_overflow_table.partition_clear_slot_writes(), 0);
        assert_eq!(prod_overflow_table.table_allocation_bytes(), 0);
        assert_eq!(prod_overflow_table.bucket_capacity(), 512);
        assert_eq!(prod_overflow_table.slots.as_ptr(), prod_slots_ptr);
        assert_eq!(prod_winners.len(), 10);
        for ((got_key, got_cnt), (exp_key, exp_cnt)) in prod_winners.iter().zip(&expected_by_key) {
            assert_eq!(got_key, exp_key);
            assert_eq!(got_cnt, exp_cnt);
        }

        drop(prod_overflow_table);
        drop(prod_overflow_res);

        // --- Part 5: Deterministic pool-refusal fallback regression ---
        // When a larger partition releases a prior `prev_cap > 1024` buffer and
        // pool headroom drops below `prev_cap`, capacity retry must strictly
        // decrease past `prev_cap` down to 1,024 slots (or return
        // `ResourcesExhausted` cleanly when even 1,024 slots cannot fit).
        let tight_fallback_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(192 * 1024));
        let mut fb_table = CompactHashBucketTable::new();
        let mut fb_res = FusedReservation::new("fallback_tight_table", &tight_fallback_pool);
        let p_2500_recs: Vec<CompactHashRecord> = (0_u32..2_500)
            .map(|i| CompactHashRecord {
                hash: 0x6100_0000_0000_0000_u64
                    .wrapping_add(u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                count: u64::from(i) + 1,
                dict_slot,
                code: i,
            })
            .collect();
        let p_2500 = vec![(0_u32, CompactPartitionBlocks::from(p_2500_recs))];
        fb_table
            .ingest_partition(&p_2500, &mut fb_res, 0, None)
            .expect("2,500-key partition fits at 4,096 slots (128 KiB) in 192 KiB pool");
        assert_eq!(fb_table.bucket_capacity(), 4_096);

        // Next partition wants 8,192 slots (256 KiB), releases 4,096 slots, and
        // sees `external_bytes = 144 KiB` (48 KiB headroom < prev_cap 128 KiB):
        // must step strictly down past 4,096 -> 2,048 -> 1,024 (32 KiB) and
        // succeed via bounded overflow rather than looping at 4,096.
        fb_table
            .ingest_partition(&overflow_chunks, &mut fb_res, 144 * 1024, None)
            .expect("must step down past prev_cap to 1,024 slots");
        assert_eq!(fb_table.bucket_capacity(), 1_024);
        assert!(fb_table.overflowed);

        // Re-grow to 4,096 slots, then request 8,192 slots with only 16 KiB
        // remaining (`external_bytes = 176 KiB`): must step down to 1,024 and
        // return `ResourcesExhausted` cleanly without looping.
        fb_table
            .ingest_partition(&p_2500, &mut fb_res, 0, None)
            .expect("re-grow to 4,096 slots");
        assert_eq!(fb_table.bucket_capacity(), 4_096);
        let refusal = fb_table
            .ingest_partition(&overflow_chunks, &mut fb_res, 176 * 1024, None)
            .expect_err("16 KiB headroom must refuse even 1,024-slot floor");
        assert!(
            matches!(refusal, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {refusal:?}"
        );
        assert_eq!(fb_table.bucket_capacity(), 0);
        drop(fb_table);
        drop(fb_res);
        assert_eq!(tight_fallback_pool.reserved(), 0);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies that derived dictionary keys build `16 B/code` `Fp128` key
    /// images in one dictionary sweep with adjacent-value fingerprint reuse,
    /// delimiter edge cases, NULLs, collision resolution, and lazy
    /// representative rendering without intermediary canonicalization hash
    /// tables.
    #[test]
    fn derived_dictionary_keys_build_images_in_one_pass() {
        use super::{CachedPrefixDelimDict, DerivedDictKeyCache};
        use crate::oracle::fused::dictionary::DictFlushCtx;
        use crate::oracle::fused::memory::FusedReservation;
        use crate::oracle::vortex_engine::dict_eval::PrefixDelimPattern;
        use arrow::array::{Array as _, Int64Array, StringArray};
        use arrow::datatypes::FieldRef;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use datafusion::functions::regex::regexp_replace;
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
        use datafusion::scalar::ScalarValue;
        use vortex::array::IntoArray as _;

        let vx_session = vortex::session::VortexSession::empty();
        let mut vx_ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
        let pattern = PrefixDelimPattern { strip_www: true };

        let raw_entries: Vec<Option<&str>> = vec![
            Some("http://alpha.example/a/1"),
            Some("http://alpha.example/a/2"),
            Some("http://alpha.example/a/3"),
            Some("https://www.alpha.example/b/1"),
            Some("https://www.beta.example/x"),
            Some("https://beta.example/y"),
            None,
            Some("https://beta.example/z\nnewline"),
            Some("no-scheme-literal"),
            Some("http://no-slash-host"),
            Some(""),
            Some("https://caf\u{00e9}.example/1"),
            Some("https://www.caf\u{00e9}.example/2"),
            None,
            Some("http://alpha.example/revisit"),
        ];
        let dict_len = raw_entries.len();
        // Build a real front-coded dictionary (NOT pre-decoded VarBinView)
        // with prefix sharing across consecutive entries and dictionary NULLs.
        let mut fc_encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(dict_len);
        let mut prev_plain: &[u8] = &[];
        let mut val_bits = vortex::buffer::BitBufferMut::new_set(dict_len);
        for (idx, opt) in raw_entries.iter().enumerate() {
            match opt {
                None => {
                    val_bits.unset(idx);
                    fc_encoded.push(None);
                    prev_plain = &[];
                }
                Some(s) => {
                    let bytes = s.as_bytes();
                    if idx % 32 == 0 {
                        fc_encoded.push(Some(bytes.to_vec()));
                    } else {
                        let shared = prev_plain
                            .iter()
                            .zip(bytes.iter())
                            .take_while(|(a, b)| a == b)
                            .count()
                            .min(127);
                        let mut enc = Vec::with_capacity(1 + bytes.len() - shared);
                        enc.push(u8::try_from(shared).expect("shared fits u7"));
                        enc.extend_from_slice(&bytes[shared..]);
                        fc_encoded.push(Some(enc));
                    }
                    prev_plain = bytes;
                }
            }
        }
        let fc_arr = vortex::array::arrays::VarBinArray::from_iter(
            fc_encoded.iter().map(|opt| opt.as_deref()),
            vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::Nullable),
        )
        .into_array();
        let fp_entry = Arc::new(
            crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry::new_for_test(
                crate::storage::file_cache::DictFingerprintTable {
                    fingerprints: vec![[0_u64, 0_u64]; dict_len].into_boxed_slice(),
                    validity: Some(val_bits.freeze()),
                },
                fc_arr,
            )
            .with_pool_for_test(Arc::clone(&pool)),
        );
        let dict_slice = DictValuesSlice::FrontCodedFingerprints(Arc::clone(&fp_entry));

        let cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
        let built = cache
            .get_or_build_prefix_delim(&dict_slice, pattern, None)
            .expect("build derived key image directly from front-coded stream")
            .expect("cached entry");

        // 1. Strict 16 B/code image bound + single-pass traversal counter + adjacent-value reuse.
        assert_eq!(built.len(), dict_len);
        assert_eq!(
            built.entries_visited(),
            dict_len,
            "one-pass build must visit each front-coded entry strictly once"
        );
        assert_eq!(
            fp_entry.streamed_entries_visited(),
            dict_len,
            "front-coded stream visitor must visit each entry strictly once"
        );
        assert!(
            built.fingerprints.capacity() * size_of::<[u64; 2]>() <= 16 * dict_len,
            "derived key image must stay within 16 B/code"
        );
        assert!(
            built.adjacent_reuses() >= 4,
            "adjacent repeated derived values must reuse prior fingerprints (got {})",
            built.adjacent_reuses()
        );
        assert!(built.fp128(6).is_none(), "NULL code 6 must be invalid");
        assert!(built.fp128(13).is_none(), "NULL code 13 must be invalid");
        assert_eq!(built.fp128(0), built.fp128(3));
        assert_eq!(built.fp128(0), built.fp128(14));
        assert_ne!(built.fp128(5), built.fp128(7));
        assert!(built.fp128(10).is_some());
        assert_eq!(built.fp128(11), built.fp128(12));

        // 2. End-to-end countwalk with ZERO StringArena copies during interning
        //    + lazy representative rendering on emit_batch.
        let source_field: FieldRef = Arc::new(Field::new("referer", DataType::Utf8View, true));
        let regex_expr: Arc<dyn PhysicalExpr> = Arc::new(ScalarFunctionExpr::new(
            "regexp_replace",
            regexp_replace(),
            vec![
                Arc::new(Column::new("referer", 0)),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(
                    r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
                )))),
                Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
            ],
            Arc::new(Field::new("k", DataType::Utf8View, true)),
            Arc::new(datafusion::config::ConfigOptions::default()),
        ));
        let flush_ctx = DictFlushCtx {
            source_field: &source_field,
            key_expr: Some(&regex_expr),
            work_diag: None,
            cancel: None,
        };
        let aggs = vec![DictGroupAggKind::CountStar];
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));

        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(dict_len);
        let tile_codes: Vec<u32> = (0..u32::try_from(dict_len).expect("fits")).collect();
        counter
            .consume_tile(PrimitiveTile {
                values: &tile_codes,
                validity: TileValidity::AllValid,
            })
            .expect("consume tile");

        let mut acc = DictGroupAccumulator::new(&aggs);
        acc.set_derived_key_cache(Some(Arc::clone(&cache)));
        let mut res = FusedReservation::new("derived_one_pass", &pool);
        acc.consume_live_codes_with_reservation(
            dict_slice.clone(),
            &counter,
            &flush_ctx,
            Some((&mut res, 0)),
        )
        .expect("flush derived one-pass");
        assert_eq!(
            acc.keys().arena().slab_bytes(),
            0,
            "derived grouping must retain rep_code provenance with 0 StringArena bytes copied during interning"
        );
        assert_eq!(
            fp_entry.resolve_block_calls(),
            0,
            "derived grouping must perform 0 restart-block decodes during interning before emit_batch"
        );

        let batch = acc
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit batch");
        assert!(
            fp_entry.resolve_block_calls() > 0,
            "lazy emit_batch must resolve only surviving representatives"
        );
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let counts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("counts");

        let mut actual: std::collections::BTreeMap<Option<String>, i64> =
            std::collections::BTreeMap::new();
        for row in 0..batch.num_rows() {
            let k = (!keys.is_null(row)).then(|| keys.value(row).to_owned());
            actual.insert(k, counts.value(row));
        }
        assert_eq!(actual.get(&Some("alpha.example".to_owned())), Some(&5));
        assert_eq!(actual.get(&Some("beta.example".to_owned())), Some(&2));
        assert_eq!(
            actual.get(&Some("https://beta.example/z\nnewline".to_owned())),
            Some(&1)
        );
        assert_eq!(actual.get(&Some("no-scheme-literal".to_owned())), Some(&1));
        assert_eq!(
            actual.get(&Some("http://no-slash-host".to_owned())),
            Some(&1)
        );
        assert_eq!(actual.get(&Some(String::new())), Some(&1));
        assert_eq!(
            actual.get(&Some("caf\u{00e9}.example".to_owned())),
            Some(&2)
        );
        assert_eq!(actual.get(&None), Some(&2));

        // 3. Memory refusal before allocation on tight pool (zero leaked bytes).
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let tight_err = fp_entry
            .visit_entries_streamed(Some(&tight_pool), None, |_, _| Ok(()))
            .expect_err(
                "64-byte pool must refuse streamed front-coded rolling buffer before allocation",
            );
        assert!(
            matches!(tight_err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {tight_err:?}"
        );
        assert_eq!(tight_pool.reserved(), 0);

        // 4. Forced 64-bit hash collision (same fp_lo, distinct fp_hi) must
        //    separate into distinct groups.
        let coll_entries = [
            Some("http://coll-a.example/1"),
            Some("http://coll-b.example/2"),
        ];
        let coll_vbv = VarBinViewArray::from_iter_nullable_str(coll_entries.iter().copied());
        let coll_val = coll_vbv
            .validity()
            .and_then(|v| v.execute_mask(coll_vbv.len(), &mut vx_ctx))
            .expect("coll mask");
        let coll_slice = DictValuesSlice::VarBinView {
            values: coll_vbv,
            validity: coll_val,
        };
        let coll_cache = Arc::new(DerivedDictKeyCache::new(Arc::clone(&pool)));
        {
            let mut guard = coll_cache.entries.write().expect("write lock");
            let slot = Arc::new(super::PrefixDelimCacheSlot::new());
            let _ = slot.ready.set(Arc::new(CachedPrefixDelimDict {
                fingerprints: vec![[0xDEAD_BEEF_u64, 1], [0xDEAD_BEEF_u64, 2]],
                validity: None,
                _pin: coll_slice.clone(),
                _reservation: FusedReservation::new("coll_test", &pool),
                adjacent_reuses: 0,
                entries_visited: 2,
            }));
            guard.slots.insert(coll_slice.identity_key(), slot);
        }
        let mut coll_counter = SliceCodeCounter::default();
        coll_counter.prepare_for_dict(2);
        coll_counter
            .consume_tile(PrimitiveTile {
                values: &[0_u32, 1_u32],
                validity: TileValidity::AllValid,
            })
            .expect("coll tile");
        let mut coll_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        coll_acc.set_derived_key_cache(Some(Arc::clone(&coll_cache)));
        let mut coll_res = FusedReservation::new("coll_res", &pool);
        coll_acc
            .consume_live_codes_with_reservation(
                coll_slice,
                &coll_counter,
                &flush_ctx,
                Some((&mut coll_res, 0)),
            )
            .expect("flush collision");
        let coll_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("c", DataType::Int64, false),
        ]));
        let coll_batch = coll_acc
            .emit_batch(
                &coll_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit coll");
        assert_eq!(
            coll_batch.num_rows(),
            2,
            "forced 64-bit hash collision must separate into 2 distinct groups"
        );

        // 5. NULL-first flush followed by non-null flush must intern SQL NULL
        //    into `derived_fp_keys` at group 0 without colliding with later
        //    non-null derived keys.
        let mut null_first_acc = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        null_first_acc.set_derived_key_cache(Some(Arc::clone(&cache)));
        let mut null_first_res = FusedReservation::new("null_first_res", &pool);
        let mut null_only_counter = SliceCodeCounter::default();
        null_only_counter.prepare_for_dict(dict_len);
        null_only_counter
            .consume_tile(PrimitiveTile {
                values: &[0_u32, 0_u32, 0_u32],
                validity: TileValidity::AllNull,
            })
            .expect("null-only tile");
        null_first_acc
            .consume_live_codes_with_reservation(
                dict_slice.clone(),
                &null_only_counter,
                &flush_ctx,
                Some((&mut null_first_res, 0)),
            )
            .expect("NULL-first flush");
        assert_eq!(
            null_first_acc.len(),
            1,
            "NULL-first flush must create group 0"
        );
        assert!(
            null_first_acc.derived_fp_keys.is_some(),
            "derived_fp_keys must be initialized BEFORE NULL-only flush"
        );
        let mut non_null_counter = SliceCodeCounter::default();
        non_null_counter.prepare_for_dict(dict_len);
        non_null_counter
            .consume_tile(PrimitiveTile {
                values: &[0_u32, 0_u32, 4_u32],
                validity: TileValidity::AllValid,
            })
            .expect("non-null tile");
        null_first_acc
            .consume_live_codes_with_reservation(
                dict_slice.clone(),
                &non_null_counter,
                &flush_ctx,
                Some((&mut null_first_res, 0)),
            )
            .expect("subsequent non-null flush");
        assert_eq!(
            null_first_acc.len(),
            3,
            "NULL group + 2 distinct non-null derived hosts must produce 3 groups"
        );
        let nf_batch = null_first_acc
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit null-first batch");
        let nf_keys = nf_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("nf keys");
        let nf_counts = nf_batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("nf counts");
        let mut nf_actual: std::collections::BTreeMap<Option<String>, i64> =
            std::collections::BTreeMap::new();
        for row in 0..nf_batch.num_rows() {
            let k = (!nf_keys.is_null(row)).then(|| nf_keys.value(row).to_owned());
            nf_actual.insert(k, nf_counts.value(row));
        }
        assert_eq!(nf_actual.get(&None), Some(&3));
        assert_eq!(nf_actual.get(&Some("alpha.example".to_owned())), Some(&2));
        assert_eq!(nf_actual.get(&Some("beta.example".to_owned())), Some(&1));

        // 6. Top-K selection/compaction + governed output sizing + parallel
        //    radix merge over `derived_fp_keys` accumulators.
        let top_k_spec = DictTopKSpec {
            count_agg_idx: 0,
            limit: 3,
            key_tie_break: Some((false, false)),
        };
        let mut compact_res = FusedReservation::new("topk_compact_res", &pool);
        let compacted = acc
            .compact_to_top_k(top_k_spec, None, Some(&pool), &mut compact_res)
            .expect("compact_to_top_k on derived_fp_keys");
        assert_eq!(compacted.len(), 3, "Top-K limit=3 must retain 3 winners");
        let mut out_res = FusedReservation::new("topk_out_res", &pool);
        let topk_batch = compacted
            .emit_batch_with_reservation(
                &super::EmitBatchOpts {
                    output_schema: &out_schema,
                    key_output_type: &DataType::Utf8,
                    output_mode: AggregateOutputMode::Single,
                    top_k: Some(top_k_spec),
                    having_count_floor: None,
                    work_diag: None,
                },
                Some(&pool),
                Some((&mut out_res, 0)),
            )
            .expect("governed Top-K emit on derived_fp_keys");
        assert_eq!(topk_batch.num_rows(), 3);
        let topk_keys = topk_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("topk keys");
        let topk_counts = topk_batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("topk counts");
        assert_eq!(topk_keys.value(0), "alpha.example");
        assert_eq!(topk_counts.value(0), 5);
        assert_eq!(topk_keys.value(1), "beta.example");
        assert_eq!(topk_counts.value(1), 2);
        assert_eq!(topk_keys.value(2), "caf\u{00e9}.example");
        assert_eq!(topk_counts.value(2), 2);

        // Radix-selected merge across `acc` and `null_first_acc` using `group_hash`.
        let sources = [acc, null_first_acc];
        let mut selected: Vec<(u32, u32)> = Vec::new();
        for (src_idx, src) in sources.iter().enumerate() {
            for grp_idx in 0..src.len() {
                let _ = src.group_hash(grp_idx);
                selected.push((
                    u32::try_from(src_idx).expect("src_idx"),
                    u32::try_from(grp_idx).expect("grp_idx"),
                ));
            }
        }
        let mut merged_radix = DictGroupAccumulator::new(&[DictGroupAggKind::CountStar]);
        merged_radix
            .merge_selected_from(&sources, &selected)
            .expect("radix merge_selected_from on derived_fp_keys");
        let merged_batch = merged_radix
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit radix-merged derived_fp_keys");
        let mk = merged_batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("mk");
        let mc = merged_batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("mc");
        let mut merged_map: std::collections::BTreeMap<Option<String>, i64> =
            std::collections::BTreeMap::new();
        for row in 0..merged_batch.num_rows() {
            let k = (!mk.is_null(row)).then(|| mk.value(row).to_owned());
            merged_map.insert(k, mc.value(row));
        }
        assert_eq!(merged_map.get(&Some("alpha.example".to_owned())), Some(&7));
        assert_eq!(merged_map.get(&Some("beta.example".to_owned())), Some(&3));
        assert_eq!(merged_map.get(&None), Some(&5));

        drop(built);
        drop(sources);
        drop(compacted);
        drop(compact_res);
        drop(out_res);
        drop(merged_radix);
        drop(null_first_res);
        drop(res);
        drop(cache);
        drop(coll_acc);
        drop(coll_res);
        drop(coll_cache);
        assert_eq!(pool.reserved(), 0, "all reservations must settle to 0");
    }

    #[test]
    fn derived_fp_keys_mixed_dict_and_fallback_arrow_preserves_counts_and_avg_length() {
        use arrow::array::ArrayRef;
        use datafusion::arrow::array::Float64Array;
        use datafusion::physical_expr::PhysicalExpr;
        use datafusion::physical_expr::expressions::{Column, Literal};
        use datafusion::scalar::ScalarValue;

        use super::LengthMetric;
        use crate::oracle::fused::dictionary::front_light::SliceCodeCounter;
        use crate::oracle::vortex_engine::dict_eval::{
            NativeKernel, PrefixDelimPattern, detect_native_kernel,
        };

        let pattern = PrefixDelimPattern { strip_www: true };
        let aggs = [
            DictGroupAggKind::CountStar,
            DictGroupAggKind::AvgLengthSameCol {
                metric: LengthMetric::ByteLength,
            },
        ];

        // Build a `regexp_replace(col, '^https?://(?:www\.)?([^/]+)/.*$', '\1')`
        // PhysicalExpr that matches `NativeKernel::PrefixDelimExtract`.
        let udf = datafusion::functions::regex::regexp_replace();
        let key_expr: Arc<dyn PhysicalExpr> =
            Arc::new(datafusion::physical_expr::ScalarFunctionExpr::new(
                "regexp_replace",
                udf,
                vec![
                    Arc::new(Column::new("Referer", 0)),
                    Arc::new(Literal::new(ScalarValue::Utf8(Some(
                        r"^https?://(?:www\.)?([^/]+)/.*$".to_owned(),
                    )))),
                    Arc::new(Literal::new(ScalarValue::Utf8(Some(r"\1".to_owned())))),
                ],
                Arc::new(Field::new("domain", DataType::Utf8, true)),
                Arc::new(datafusion::config::ConfigOptions::default()),
            ));
        let source_field = Arc::new(Field::new("Referer", DataType::Utf8, true));
        let input_schema = Arc::new(Schema::new(vec![Arc::clone(&source_field)]));
        assert_eq!(
            detect_native_kernel(&key_expr, &input_schema),
            Some(NativeKernel::PrefixDelimExtract(pattern)),
            "test regex must map to PrefixDelimExtract(strip_www: true)"
        );

        let dict_slice = DictValuesSlice::VarBinView {
            values: vortex::array::arrays::VarBinViewArray::from_iter_str([
                "http://alpha.example/short",
                "https://www.beta.example/path/12345",
            ]),
            validity: vortex::mask::Mask::new_true(2),
        };
        let flush_ctx = super::super::DictFlushCtx {
            source_field: &source_field,
            key_expr: Some(&key_expr),
            work_diag: None,
            cancel: None,
        };

        // Accumulator 1: receives dictionary rows FIRST (populates `derived_fp_keys`
        // with group 0 = "alpha.example", group 1 = "beta.example"), THEN receives
        // fallback Arrow rows containing BOTH an existing derived key ("beta.example")
        // AND a brand-new derived key ("gamma.example").
        let mut acc1 = DictGroupAccumulator::new(&aggs);
        let mut counter = SliceCodeCounter::default();
        counter.prepare_for_dict(2);
        let codes: [u32; 3] = [0, 0, 1];
        counter
            .consume_tile(vortex::encodings::fastlanes::PrimitiveTile {
                values: &codes,
                validity: vortex::encodings::fastlanes::TileValidity::AllValid,
            })
            .expect("consume tile");
        acc1.consume_live_codes_with_reservation(dict_slice, &counter, &flush_ctx, None)
            .expect("native prefix delim dict flush");

        let fallback_rows: ArrayRef = Arc::new(StringArray::from(vec![
            Some("http://gamma.example/long/fallback/url/payload"),
            Some("https://beta.example/x"),
            None,
        ]));
        acc1.consume_fallback_arrow(&fallback_rows, None, &source_field, Some(&key_expr), None)
            .expect("mixed fallback arrow flush on derived_fp_keys accumulator");

        // Accumulator 2: receives ONLY fallback Arrow rows (no dict batches).
        let mut acc2 = DictGroupAccumulator::new(&aggs);
        let fallback_only: ArrayRef = Arc::new(StringArray::from(vec![
            Some("http://alpha.example/extra/url"),
            Some("http://gamma.example/g2"),
        ]));
        acc2.consume_fallback_arrow(&fallback_only, None, &source_field, Some(&key_expr), None)
            .expect("fallback-only arrow flush must initialize derived_fp_keys");
        assert!(
            acc2.derived_fp_keys.is_some(),
            "fallback-only PrefixDelim accumulator must initialize derived_fp_keys"
        );

        // Merge both via `merge_from` and verify exact counts & AVG(octet_length).
        acc1.merge_from(acc2)
            .expect("merge_from across mixed dict+fallback and fallback-only");

        let out_schema = Arc::new(Schema::new(vec![
            Field::new("k", DataType::Utf8, true),
            Field::new("cnt", DataType::Int64, false),
            Field::new("avg_len", DataType::Float64, true),
        ]));
        let batch = acc1
            .emit_batch(
                &out_schema,
                &DataType::Utf8,
                AggregateOutputMode::Single,
                None,
                None,
            )
            .expect("emit merged batch");
        let keys = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("keys");
        let cnts = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnts");
        let avgs = batch
            .column(2)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("avgs");

        let mut got: std::collections::BTreeMap<Option<String>, (i64, Option<f64>)> =
            std::collections::BTreeMap::new();
        for r in 0..batch.num_rows() {
            let k = (!keys.is_null(r)).then(|| keys.value(r).to_owned());
            let a = (!avgs.is_null(r)).then(|| avgs.value(r));
            got.insert(k, (cnts.value(r), a));
        }

        // alpha.example: 2x "http://alpha.example/short" (26) + 1x "http://alpha.example/extra/url" (30)
        // => count = 3, avg = (26 + 26 + 30) / 3 = 82 / 3
        let (a_cnt, a_avg) = got
            .get(&Some("alpha.example".to_owned()))
            .copied()
            .expect("alpha.example present");
        assert_eq!(a_cnt, 3);
        assert!((a_avg.expect("avg") - (82.0 / 3.0)).abs() < 1e-12);

        // beta.example: 1x "https://www.beta.example/path/12345" (35) + 1x "https://beta.example/x" (22)
        // => count = 2, avg = 57 / 2 = 28.5
        let (b_cnt, b_avg) = got
            .get(&Some("beta.example".to_owned()))
            .copied()
            .expect("beta.example present");
        assert_eq!(b_cnt, 2);
        assert!((b_avg.expect("avg") - 28.5).abs() < 1e-12);

        // gamma.example: 1x "http://gamma.example/long/fallback/url/payload" (46) + 1x "http://gamma.example/g2" (23)
        // => count = 2, avg = 69 / 2 = 34.5
        let (g_cnt, g_avg) = got
            .get(&Some("gamma.example".to_owned()))
            .copied()
            .expect("gamma.example present");
        assert_eq!(g_cnt, 2);
        assert!((g_avg.expect("avg") - 34.5).abs() < 1e-12);

        // NULL: 1 row, avg_len = NULL
        let (n_cnt, n_avg) = got.get(&None).copied().expect("NULL group present");
        assert_eq!(n_cnt, 1);
        assert!(n_avg.is_none());
    }
}
