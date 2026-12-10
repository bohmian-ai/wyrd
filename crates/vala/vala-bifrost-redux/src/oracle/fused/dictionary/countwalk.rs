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

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BinaryViewBuilder, Int64Builder,
    LargeBinaryArray, LargeBinaryBuilder, LargeStringArray, LargeStringBuilder, StringArray,
    StringBuilder, StringViewArray, StringViewBuilder, new_null_array,
};
use arrow::datatypes::{DataType, FieldRef, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr::PhysicalExpr;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::VarBinViewArray;
use vortex::mask::Mask;

use super::DictWorkDiagnosticCounts;
use super::front_light::SliceCodeCounter;
use crate::oracle::fused::keys::strings::{STRING_ARENA_SLAB_BYTES, StringArena};
use crate::oracle::fused::keys::{GroupKey, GroupKeyTable};
use crate::oracle::fused::spec::AggregateOutputMode;
use crate::storage::file_cache::RetainedFlatDict;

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
    /// Returns the exact Arrow [`DataType`] emitted by this aggregate in
    /// [`AggregateOutputMode::Partial`] (and final) mode.
    #[must_use]
    pub(crate) fn output_type(&self) -> DataType {
        match self {
            Self::CountStar | Self::CountSameCol => DataType::Int64,
            Self::MinSameCol { data_type } | Self::MaxSameCol { data_type } => data_type.clone(),
        }
    }
}

/// Pinned dictionary value storage for one Vortex `Dict` slice, supporting
/// both zero-copy [`RetainedFlatDict`] (all-valid) and nullable
/// [`VarBinViewArray`] dictionaries (when the dictionary itself carries a
/// `NULL` entry).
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
}

impl DictValuesSlice {
    /// Returns the number of entries in this dictionary slice.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Flat(retained) => retained.flat().len(),
            Self::VarBinView { values, .. } => values.len(),
        }
    }

    /// Returns an upper bound on the raw string/binary payload bytes stored in
    /// this dictionary slice so callers can pre-admit worst-case key-arena
    /// growth before interning keys.
    #[inline]
    #[must_use]
    pub(crate) fn payload_bytes(&self) -> usize {
        match self {
            Self::Flat(retained) => retained.flat().bytes.len(),
            Self::VarBinView { values, .. } => values
                .data_buffers()
                .iter()
                .map(vortex::array::buffer::BufferHandle::len)
                .sum::<usize>()
                .saturating_add(values.len().saturating_mul(12)),
        }
    }

    /// Returns `true` when dictionary codes are strictly lexicographically
    /// sorted (`code_a < code_b` implies `val_a < val_b`).
    #[inline]
    #[must_use]
    pub(crate) fn is_sorted(&self) -> bool {
        match self {
            Self::Flat(retained) => retained.flat().is_sorted,
            Self::VarBinView { .. } => false,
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
        }
    }

    /// Returns `Ok(true)` when `code` refers to a valid (non-null) dictionary
    /// entry, `Ok(false)` when it refers to a SQL `NULL` entry, or `Err` if
    /// `code` is out of bounds.
    ///
    /// Checks only the validity bitmap for nullable `VarBinView` dictionaries
    /// without reading or copying string bytes.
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
                Ok(true)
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
        }
    }

    /// Returns `Ok(Some(bytes))` for a valid entry at `code`, `Ok(None)` when
    /// `code` refers to a `NULL` dictionary entry, or `Err` if `code` is out
    /// of bounds.
    ///
    /// Borrows zero-copy bytes for both [`Self::Flat`] and [`Self::VarBinView`]
    /// without allocating or copying string payloads.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds.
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
        }
    }
}

/// Execution-local registry pinning [`DictValuesSlice`] entries referenced by
/// deferred `(dict_slot, code)` extremum locators.
#[derive(Default)]
pub(crate) struct DictRegistry {
    /// Pinned dictionary slices indexed by `dict_slot`.
    dicts: Vec<DictValuesSlice>,
}

impl DictRegistry {
    /// Registers `dict` and returns its stable `dict_slot`, reusing an existing
    /// slot if the identical dictionary buffer pointer is already pinned.
    ///
    /// # Panics
    ///
    /// Panics if more than `u32::MAX` distinct dictionaries are registered in
    /// one query execution.
    pub(crate) fn register(&mut self, dict: DictValuesSlice) -> u32 {
        let id = dict.identity_key();
        if let Some(existing) = self.dicts.iter().position(|d| d.identity_key() == id) {
            return u32::try_from(existing).expect("dict slot fits in u32");
        }
        let slot = u32::try_from(self.dicts.len()).expect("dict slot fits in u32");
        self.dicts.push(dict);
        slot
    }

    /// Borrows the [`DictValuesSlice`] at `dict_slot`.
    #[inline]
    #[must_use]
    pub(crate) fn get(&self, dict_slot: u32) -> &DictValuesSlice {
        &self.dicts[dict_slot as usize]
    }

    /// Returns the slice of pinned dictionaries.
    #[inline]
    #[must_use]
    pub(crate) fn dicts(&self) -> &[DictValuesSlice] {
        &self.dicts
    }

    /// Estimates heap bytes of the registry's own vector.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.dicts
            .capacity()
            .saturating_mul(size_of::<DictValuesSlice>())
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

    /// Resolves this extremum to its final byte slice (returning `true` in the
    /// second tuple element when a deferred [`Self::DictRef`] was materialized).
    pub(crate) fn resolve<'a>(
        &'a self,
        registry: &'a DictRegistry,
    ) -> DataFusionResult<(Option<Cow<'a, [u8]>>, bool)> {
        match self {
            Self::Empty => Ok((None, false)),
            Self::DictRef { dict_slot, code } => {
                let dict = registry.get(*dict_slot);
                let opt_bytes = dict.get_opt_bytes(*code)?.map(Cow::Borrowed);
                let was_deferred = opt_bytes.is_some();
                Ok((opt_bytes, was_deferred))
            }
            Self::Owned(bytes) => Ok((Some(Cow::Borrowed(bytes.as_slice())), false)),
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

/// Columnar storage lane index for one aggregate slot in
/// [`DictGroupAccumulator`].
#[derive(Clone, Copy, Debug)]
enum AggLaneSlot {
    /// Dense contiguous `u64` count lane at `count_lanes[lane_idx]`.
    Count(usize),
    /// Dense contiguous [`DeferredStringExtremum`] lane at
    /// `extremum_lanes[lane_idx]`.
    Extremum(usize),
}

/// Cross-file dictionary-domain grouped aggregate accumulator.
///
/// Stores `COUNT(*)` / `COUNT(col)` states in dense contiguous `Vec<u64>`
/// column lanes (8 bytes/group, zero per-group heap allocations) and allocates
/// [`DeferredStringExtremum`] lanes only when `MIN`/`MAX` aggregates are
/// present.
pub(crate) struct DictGroupAccumulator {
    /// Cross-file group key identity table (`64-bit hash + exact byte equality`).
    keys: GroupKeyTable,
    /// Dense contiguous `u64` count lanes (`count_lanes[lane][group_id]`).
    count_lanes: Vec<Vec<u64>>,
    /// Dense contiguous extremum lanes (`extremum_lanes[lane][group_id]`),
    /// empty for COUNT-only plans.
    extremum_lanes: Vec<Vec<DeferredStringExtremum>>,
    /// Mapping from aggregate index `0..aggs.len()` to its dense storage lane.
    agg_slots: Vec<AggLaneSlot>,
    /// Pinned [`RetainedFlatDict`] registry backing deferred `MIN`/`MAX` locators.
    registry: DictRegistry,
    /// Ordered aggregate descriptors.
    aggs: Vec<DictGroupAggKind>,
    /// Precomputed flag indicating whether any aggregate is `CountSameCol`.
    has_count_same_col: bool,
    /// Incremental heap byte total for [`DeferredStringExtremum::Owned`]
    /// fallback buffers, keeping [`Self::allocated_bytes`] `O(1)`.
    owned_extremum_bytes: usize,
}

impl DictGroupAccumulator {
    /// Builds the `(agg_slots, count_lane_count, extremum_lane_count, has_count_same_col)`
    /// layout metadata for `aggs`.
    fn build_lane_layout(aggs: &[DictGroupAggKind]) -> (Vec<AggLaneSlot>, usize, usize, bool) {
        let mut agg_slots = Vec::with_capacity(aggs.len());
        let mut count_lanes = 0_usize;
        let mut extremum_lanes = 0_usize;
        let mut has_count_same_col = false;
        for kind in aggs {
            match kind {
                DictGroupAggKind::CountStar => {
                    agg_slots.push(AggLaneSlot::Count(count_lanes));
                    count_lanes += 1;
                }
                DictGroupAggKind::CountSameCol => {
                    agg_slots.push(AggLaneSlot::Count(count_lanes));
                    count_lanes += 1;
                    has_count_same_col = true;
                }
                DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. } => {
                    agg_slots.push(AggLaneSlot::Extremum(extremum_lanes));
                    extremum_lanes += 1;
                }
            }
        }
        (agg_slots, count_lanes, extremum_lanes, has_count_same_col)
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
        let new_len = self.keys.len().saturating_add(max_new);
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
        let keys_meta_growth = self.keys.worst_case_meta_growth_bytes(max_new);
        let arena_growth = self
            .keys
            .arena()
            .estimate_growth_for_lengths(string_lengths);
        lane_growth
            .saturating_add(keys_meta_growth)
            .saturating_add(arena_growth)
    }

    /// Creates an empty accumulator for `aggs`.
    #[must_use]
    pub(crate) fn new(aggs: &[DictGroupAggKind]) -> Self {
        let (agg_slots, num_count, num_ext, has_count_same_col) = Self::build_lane_layout(aggs);
        Self {
            keys: GroupKeyTable::new(),
            count_lanes: (0..num_count).map(|_| Vec::new()).collect(),
            extremum_lanes: (0..num_ext).map(|_| Vec::new()).collect(),
            agg_slots,
            registry: DictRegistry::default(),
            aggs: aggs.to_vec(),
            has_count_same_col,
            owned_extremum_bytes: 0,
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
        let (agg_slots, num_count, num_ext, has_count_same_col) = Self::build_lane_layout(aggs);
        Self {
            keys: GroupKeyTable::with_capacity_and_arena(expected_groups, arena_bytes),
            count_lanes: (0..num_count)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            extremum_lanes: (0..num_ext)
                .map(|_| Vec::with_capacity(expected_groups))
                .collect(),
            agg_slots,
            registry: DictRegistry::default(),
            aggs: aggs.to_vec(),
            has_count_same_col,
            owned_extremum_bytes: 0,
        }
    }

    /// Returns the number of distinct groups currently stored.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` if no groups have been accumulated yet.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.keys.len() == 0
    }

    /// Borrows the underlying cross-file [`GroupKeyTable`].
    #[inline]
    #[must_use]
    pub(crate) fn keys(&self) -> &GroupKeyTable {
        &self.keys
    }

    /// Returns `true` if any configured aggregate tracks a deferred string
    /// extremum (`MIN` or `MAX`) requiring [`DictRegistry`] pinning.
    #[inline]
    #[must_use]
    pub(crate) fn has_extremum(&self) -> bool {
        !self.extremum_lanes.is_empty()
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

    /// Computes a conservative upper bound on heap bytes required by a
    /// destination [`DictGroupAccumulator`] constructed via
    /// [`Self::with_capacity_and_arena`] and populated via
    /// [`Self::merge_selected_from_cancellable`], returning
    /// `(estimated_total_bytes, exact_payload_bytes)`.
    ///
    /// Polls `cancel` cooperatively every 4,096 selected entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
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
        for kind in aggs {
            match kind {
                DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol => num_count += 1,
                DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. } => {
                    num_ext += 1;
                }
            }
        }
        let has_extremum = num_ext > 0;
        let min_buckets = GroupKeyTable::bucket_capacity_for_groups(n);
        let table_meta = min_buckets
            .saturating_mul(size_of::<u32>())
            .saturating_add(n.saturating_mul(size_of::<GroupKey>()))
            .saturating_add(n.saturating_mul(size_of::<u64>()));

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
            let key_bytes = src.keys.keys()[g].out_of_line_bytes();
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
            .saturating_add(owned_ext_bytes);
        let registry_bytes = if has_extremum {
            let total_dicts: usize = sources.iter().map(|s| s.registry.dicts().len()).sum();
            let registry_cap = if total_dicts == 0 {
                0
            } else {
                total_dicts.max(4).next_power_of_two()
            };
            registry_cap
                .saturating_mul(size_of::<DictValuesSlice>())
                .saturating_add(total_dicts.saturating_mul(size_of::<u32>()))
                .saturating_add(sources.len().saturating_mul(size_of::<Option<Vec<u32>>>()))
        } else {
            0
        };
        let total = table_meta
            .saturating_add(arena_bytes)
            .saturating_add(lane_bytes)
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
    }

    /// Pass 2 live-code countwalk: evaluates `key_expr` ONLY on
    /// `counter.touched()` live codes and merges counts + deferred `MIN`/`MAX`
    /// into cross-file groups.
    ///
    /// Any live code pointing to a `NULL` dictionary entry folds into
    /// `null_count` so `NULL` rows follow exact SQL semantics.
    ///
    /// # Errors
    ///
    /// Propagates any expression evaluation error on live codes (preserving
    /// exact DataFusion fallible-expression semantics) or UTF-8/bounds errors.
    pub(crate) fn consume_live_codes(
        &mut self,
        dict_slice: DictValuesSlice,
        counter: &SliceCodeCounter,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<()> {
        let mut total_null_count = counter.null_count();
        let touched = counter.touched();
        if !touched.is_empty() {
            let needs_registry = self.has_extremum();
            if let Some(expr) = key_expr {
                // Check dictionary nullability via validity bitmap ONLY
                // (never reading/copying string bytes during filtering).
                let mut valid_touched: Vec<u32> = Vec::with_capacity(touched.len());
                for &code in touched {
                    if dict_slice.is_valid(code)? {
                        valid_touched.push(code);
                    } else {
                        total_null_count = total_null_count.saturating_add(counter.count_of(code));
                    }
                }
                if !valid_touched.is_empty() {
                    let compact_batch =
                        build_live_codes_batch(&dict_slice, &valid_touched, source_field)?;
                    let evaluated = expr
                        .evaluate(&compact_batch)?
                        .into_array(valid_touched.len())?;
                    if let Some(diag) = work_diag {
                        diag.deferred_materializations.add(valid_touched.len());
                    }
                    let dict_slot = needs_registry.then(|| self.registry.register(dict_slice));
                    for (row_idx, &code) in valid_touched.iter().enumerate() {
                        let count = counter.count_of(code);
                        let (group_id, is_new) =
                            self.keys.intern_arrow_value(evaluated.as_ref(), row_idx)?;
                        self.update_group_from_dict_code(group_id, is_new, count, dict_slot, code)?;
                    }
                }
            } else {
                // Direct grouping (no key_expr): single zero-copy pass over
                // `touched` without allocating a `valid_touched` vector or
                // reading string bytes twice.
                let dict_slot = needs_registry.then(|| self.registry.register(dict_slice.clone()));
                for &code in touched {
                    let count = counter.count_of(code);
                    let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                        total_null_count = total_null_count.saturating_add(count);
                        continue;
                    };
                    let (group_id, is_new) = self.keys.intern_bytes(bytes);
                    self.update_group_from_dict_code(group_id, is_new, count, dict_slot, code)?;
                }
            }
        }

        if total_null_count > 0 {
            self.consume_null_rows(total_null_count, source_field, key_expr)?;
        }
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
        if !self.extremum_lanes.is_empty() {
            for (agg_idx, kind) in self.aggs.iter().enumerate() {
                if let AggLaneSlot::Extremum(lane_idx) = self.agg_slots[agg_idx] {
                    let is_min = match kind {
                        DictGroupAggKind::MinSameCol { .. } => true,
                        DictGroupAggKind::MaxSameCol { .. } => false,
                        _ => continue,
                    };
                    let slot = dict_slot.ok_or_else(|| {
                        DataFusionError::Internal(
                            "missing dict_slot for deferred extremum".to_owned(),
                        )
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
        }
        Ok(())
    }

    /// Updates the group mapped from SQL `NULL` (evaluating `key_expr` on a
    /// 1-row `NULL` batch when `key_expr` is present, so `COALESCE(col, ...)`
    /// maps `NULL` accurately).
    fn consume_null_rows(
        &mut self,
        null_count: u64,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
    ) -> DataFusionResult<()> {
        let (group_id, is_new) = if let Some(expr) = key_expr {
            let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            let null_arr = new_null_array(source_field.data_type(), 1);
            let batch = RecordBatch::try_new(schema, vec![null_arr])?;
            let evaluated = expr.evaluate(&batch)?.into_array(1)?;
            self.keys.intern_arrow_value(evaluated.as_ref(), 0)?
        } else {
            self.keys.intern_null()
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
    pub(crate) fn consume_fallback_arrow(
        &mut self,
        source_array: &ArrayRef,
        ancestor_mask: Option<&Mask>,
        source_field: &FieldRef,
        key_expr: Option<&Arc<dyn PhysicalExpr>>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<()> {
        let len = source_array.len();
        if len == 0 {
            return Ok(());
        }
        if let Some(diag) = work_diag {
            diag.full_string_fallback_rows.add(len);
        }
        let masked_source = apply_ancestor_mask_if_needed(source_array, ancestor_mask)?;
        let key_array = if let Some(expr) = key_expr {
            let schema = Arc::new(Schema::new(vec![Arc::clone(source_field)]));
            let batch = RecordBatch::try_new(schema, vec![Arc::clone(&masked_source)])?;
            expr.evaluate(&batch)?.into_array(len)?
        } else {
            Arc::clone(&masked_source)
        };

        let needs_src_bytes = self.has_extremum();
        let needs_src_valid = self.has_count_same_col;

        if !needs_src_bytes && !needs_src_valid {
            // Fast path (`COUNT(*)`-only): avoid unneeded second source read.
            for row in 0..len {
                let (group_id, is_new) = self.keys.intern_arrow_value(key_array.as_ref(), row)?;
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
            let (group_id, is_new) = self.keys.intern_arrow_value(key_array.as_ref(), row)?;
            if is_new {
                self.push_new_group();
            }
            if needs_src_bytes {
                let src_bytes = read_arrow_opt_bytes(masked_source.as_ref(), row)?;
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
                        _ => {}
                    }
                }
            } else {
                // `CountSameCol` (and optional `CountStar`), no extremums:
                // check validity bitmap only without reading string bytes.
                let is_valid = !masked_source.is_null(row);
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

    /// Merges another file's [`DictGroupAccumulator`] into `self` by cross-file
    /// key identity (`64-bit hash + exact byte equality`), reusing precomputed
    /// 64-bit hashes from [`GroupKeyTable`] without re-hashing strings and
    /// remapping deferred dictionary slots without copying dictionary bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds.
    pub(crate) fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        let needs_extremum = self.has_extremum();
        let slot_remap: Vec<u32> = if needs_extremum {
            other
                .registry
                .dicts()
                .iter()
                .map(|d| self.registry.register(d.clone()))
                .collect()
        } else {
            Vec::new()
        };

        let other_len = other.keys.len();
        for src_gid in 0..other_len {
            let other_key = other.keys.keys()[src_gid];
            let other_hash = other.keys.hashes()[src_gid];
            let (group_id, is_new) =
                self.keys
                    .intern_from_other(other_key, other_hash, other.keys.arena());
            if is_new {
                self.push_new_group();
            }
            for (dst_lane, src_lane) in self.count_lanes.iter_mut().zip(other.count_lanes.iter()) {
                dst_lane[group_id] = dst_lane[group_id].saturating_add(src_lane[src_gid]);
            }
            if needs_extremum {
                self.merge_group_extremums_from(group_id, &other, src_gid, &slot_remap)?;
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
        self.merge_selected_from_cancellable(sources, selected, None)
    }

    /// Merges a radix-partitioned slice of `(source_idx, group_idx)` entries
    /// from `sources` into `self`, reusing precomputed 64-bit hashes and
    /// polling `cancel` cooperatively every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `cancel` is triggered, or
    /// [`DataFusionError::Internal`] if a deferred dictionary code is out of
    /// bounds.
    pub(crate) fn merge_selected_from_cancellable(
        &mut self,
        sources: &[Self],
        selected: &[(u32, u32)],
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let needs_extremum = self.has_extremum();
        let mut slot_remaps: Vec<Option<Vec<u32>>> = if needs_extremum {
            vec![None; sources.len()]
        } else {
            Vec::new()
        };

        for (idx, &(src_idx_u32, grp_idx_u32)) in selected.iter().enumerate() {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let src_idx = src_idx_u32 as usize;
            let grp_idx = grp_idx_u32 as usize;
            let src = &sources[src_idx];
            let key = src.keys.keys()[grp_idx];
            let hash = src.keys.hashes()[grp_idx];
            let (group_id, is_new) = self.keys.intern_from_other(key, hash, src.keys.arena());
            if is_new {
                self.push_new_group();
            }
            for (dst_lane, src_lane) in self.count_lanes.iter_mut().zip(src.count_lanes.iter()) {
                dst_lane[group_id] = dst_lane[group_id].saturating_add(src_lane[grp_idx]);
            }
            if needs_extremum {
                let remap_slice: &[u32] = slot_remaps[src_idx]
                    .get_or_insert_with(|| {
                        src.registry
                            .dicts()
                            .iter()
                            .map(|d| self.registry.register(d.clone()))
                            .collect()
                    })
                    .as_slice();
                self.merge_group_extremums_from(group_id, src, grp_idx, remap_slice)?;
            }
        }
        Ok(())
    }

    /// Folds extremum lanes of `src` at `src_gid` into `self` at `group_id`,
    /// remapping deferred dictionary slots and updating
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
        slot_remap: &[u32],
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
                    DeferredStringExtremum::DictRef {
                        dict_slot: slot_remap[*dict_slot as usize],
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
    /// extremums) into a tiny compact [`DictGroupAccumulator`].
    ///
    /// Pre-admits the simultaneous peak (`self.allocated_bytes() + compact_est
    /// + winners_scratch`) on `reservation` BEFORE allocating the compact
    /// destination while `self` is still live. The caller drops `self` and then
    /// reconciles `reservation` down to `compact.allocated_bytes()`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` or
    /// `reservation` rejects the Top-K selection heap or simultaneous compact
    /// destination pre-admission, or [`DataFusionError::Internal`] if
    /// `spec.count_agg_idx` is not a `COUNT` aggregate.
    pub(crate) fn compact_to_top_k(
        &self,
        spec: DictTopKSpec,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
        reservation: &mut crate::oracle::fused::memory::FusedReservation,
    ) -> DataFusionResult<Self> {
        if !self.supports_top_k(spec) {
            return Err(DataFusionError::Internal(format!(
                "compact_to_top_k count_agg_idx={} is not a COUNT aggregate",
                spec.count_agg_idx
            )));
        }
        let single = std::slice::from_ref(self);
        let winners = Self::select_top_k_from_partitions(single, spec, pool)?;
        if winners.is_empty() {
            return Ok(Self::new(&self.aggs));
        }

        // Compute exact upper bound for the compact destination while `self`
        // is still live, and pre-admit on `reservation` BEFORE allocating.
        let w = winners.len();
        let needs_extremum = self.has_extremum();
        let mut regular_payload_bytes = 0_usize;
        let mut regular_count = 0_usize;
        let mut max_regular_len = 0_usize;
        let mut oversized_bytes = 0_usize;
        let mut oversized_count = 0_usize;
        let mut owned_ext_bytes = 0_usize;
        for &(_, g) in &winners {
            let key_bytes = self.keys.keys()[g].out_of_line_bytes();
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
            if needs_extremum {
                for lane in &self.extremum_lanes {
                    owned_ext_bytes = owned_ext_bytes.saturating_add(lane[g].allocated_bytes());
                }
            }
        }
        let payload_bytes = regular_payload_bytes.saturating_add(oversized_bytes);
        let min_buckets = GroupKeyTable::bucket_capacity_for_groups(w);
        let table_meta = min_buckets
            .saturating_mul(size_of::<u32>())
            .saturating_add(w.saturating_mul(size_of::<GroupKey>()))
            .saturating_add(w.saturating_mul(size_of::<u64>()));
        let arena_est = StringArena::estimate_fresh_slab_bytes(
            regular_payload_bytes,
            regular_count,
            max_regular_len,
            oversized_bytes,
            oversized_count,
        );
        let lane_bytes = w
            .saturating_mul(self.count_lanes.len())
            .saturating_mul(size_of::<u64>())
            .saturating_add(
                w.saturating_mul(self.extremum_lanes.len())
                    .saturating_mul(size_of::<DeferredStringExtremum>()),
            )
            .saturating_add(owned_ext_bytes);
        let registry_bytes = if needs_extremum {
            let total_dicts = self.registry.dicts().len();
            let max_referenced = total_dicts.min(w.saturating_mul(self.extremum_lanes.len()));
            let registry_cap = if max_referenced == 0 {
                0
            } else {
                max_referenced.max(4).next_power_of_two()
            };
            registry_cap
                .saturating_mul(size_of::<DictValuesSlice>())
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
        reservation.sync_exact(
            self.allocated_bytes()
                .saturating_add(compact_est)
                .saturating_add(winners_scratch),
        )?;

        let mut compact = Self::with_capacity_and_arena(&self.aggs, w, payload_bytes);
        let mut lazy_remap: Vec<Option<u32>> = if needs_extremum {
            vec![None; self.registry.dicts().len()]
        } else {
            Vec::new()
        };

        for &(_, src_gid) in &winners {
            let key = self.keys.keys()[src_gid];
            let hash = self.keys.hashes()[src_gid];
            let (dst_gid, is_new) = compact.keys.intern_from_other(key, hash, self.keys.arena());
            if is_new {
                compact.push_new_group();
            }
            for (dst_lane, src_lane) in compact.count_lanes.iter_mut().zip(self.count_lanes.iter())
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
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
    ) -> DataFusionResult<Vec<(usize, usize)>> {
        let limit = spec.limit;
        let total_groups: usize = parts.iter().map(|p| p.keys.len()).sum();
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
        let mut heap: BinaryHeap<TopKHeapEntry<'_>> = BinaryHeap::from(heap_buf);
        let mut threshold_count: u64 = 0;

        for (part_idx, part) in parts.iter().enumerate() {
            let count_lane = match part.agg_slots.get(spec.count_agg_idx) {
                Some(AggLaneSlot::Count(lane_idx)) => &part.count_lanes[*lane_idx],
                _ => continue,
            };
            for (group_idx, &count) in count_lane.iter().enumerate() {
                if heap.len() == limit && count < threshold_count {
                    continue;
                }
                let cand = TopKHeapEntry {
                    count,
                    part_idx,
                    group_idx,
                    key: part.keys.keys()[group_idx],
                    arena: part.keys.arena(),
                    key_descending,
                    key_nulls_first,
                };
                if heap.len() < limit {
                    heap.push(cand);
                    if heap.len() == limit
                        && let Some(worst) = heap.peek()
                    {
                        threshold_count = worst.count;
                    }
                } else if let Some(worst) = heap.peek()
                    && cand.is_better_than(worst)
                {
                    let _ = heap.pop();
                    heap.push(cand);
                    if let Some(new_worst) = heap.peek() {
                        threshold_count = new_worst.count;
                    }
                }
            }
        }

        let mut winners: Vec<TopKHeapEntry<'_>> = heap.into_vec();
        winners.sort_unstable_by(TopKHeapEntry::cmp_best_first);
        let out: Vec<(usize, usize)> = winners
            .into_iter()
            .map(|e| (e.part_idx, e.group_idx))
            .collect();
        drop(heap_res);
        Ok(out)
    }

    /// Emits `rows` (an ordered sequence of `(part_idx, group_idx)` pairs into
    /// `parts`) as one Arrow [`RecordBatch`] matching `output_schema`,
    /// materializing deferred `MIN`/`MAX` dictionary locators once per emitted
    /// group.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if UTF-8 validation, state type matching, or
    /// `RecordBatch::try_new` fails.
    fn emit_rows_from_partitions<I>(
        parts: &[Self],
        rows: I,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<RecordBatch>
    where
        I: ExactSizeIterator<Item = (usize, usize)> + Clone,
    {
        let num_rows = rows.len();
        if num_rows == 0 {
            return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
        }
        let aggs = &parts[0].aggs;
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(1 + aggs.len());
        columns.push(GroupKeyTable::emit_arrow_column_from_pairs(
            key_output_type,
            rows.clone().map(|(p_idx, g_idx)| {
                let part = &parts[p_idx];
                (&part.keys.keys()[g_idx], part.keys.arena())
            }),
        )?);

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

        RecordBatch::try_new(Arc::clone(output_schema), columns)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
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
    pub(crate) fn emit_batch(
        &self,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
        top_k: Option<DictTopKSpec>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<RecordBatch> {
        self.emit_batch_with_pool(
            output_schema,
            key_output_type,
            output_mode,
            top_k,
            work_diag,
            None,
        )
    }

    /// Variant of [`Self::emit_batch`] that pre-admits any Top-K selection
    /// heap against `pool` before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on memory exhaustion, UTF-8 validation
    /// failure, or `RecordBatch::try_new` failure.
    pub(crate) fn emit_batch_with_pool(
        &self,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        output_mode: AggregateOutputMode,
        top_k: Option<DictTopKSpec>,
        work_diag: Option<&DictWorkDiagnosticCounts>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
    ) -> DataFusionResult<RecordBatch> {
        let num_groups = self.keys.len();
        if num_groups == 0 {
            return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
        }

        let single = std::slice::from_ref(self);
        if output_mode != AggregateOutputMode::Partial
            && let Some(spec) = top_k
            && self.supports_top_k(spec)
        {
            if spec.limit == 0 {
                return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
            }
            if num_groups > spec.limit {
                let winners = Self::select_top_k_from_partitions(single, spec, pool)?;
                return Self::emit_rows_from_partitions(
                    single,
                    winners.iter().copied(),
                    output_schema,
                    key_output_type,
                    work_diag,
                );
            }
        }

        Self::emit_rows_from_partitions(
            single,
            (0..num_groups).map(|g| (0, g)),
            output_schema,
            key_output_type,
            work_diag,
        )
    }

    /// Selects the global Top-`spec.limit` groups across key-disjoint
    /// radix-merged `parts` in exact `(count DESC, key_tie_break)` order and
    /// materializes ONLY the winning `<= spec.limit` output strings into one
    /// [`RecordBatch`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if `spec.count_agg_idx` does not reference a
    /// `COUNT` aggregate, or if UTF-8 validation or `RecordBatch::try_new` fails.
    pub(crate) fn emit_top_k_from_partitions(
        parts: &[Self],
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        spec: DictTopKSpec,
        work_diag: Option<&DictWorkDiagnosticCounts>,
        pool: Option<&Arc<dyn datafusion::execution::memory_pool::MemoryPool>>,
    ) -> DataFusionResult<RecordBatch> {
        if spec.limit == 0 || parts.is_empty() {
            return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
        }
        let Some(first_non_empty) = parts.iter().find(|p| !p.is_empty()) else {
            return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
        };
        if !first_non_empty.supports_top_k(spec) {
            return Err(DataFusionError::Internal(format!(
                "emit_top_k_from_partitions count_agg_idx={} is not a COUNT aggregate",
                spec.count_agg_idx
            )));
        }
        let winners = Self::select_top_k_from_partitions(parts, spec, pool)?;
        Self::emit_rows_from_partitions(
            parts,
            winners.iter().copied(),
            output_schema,
            key_output_type,
            work_diag,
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
        self.keys
            .allocated_bytes()
            .saturating_add(count_bytes)
            .saturating_add(ext_bytes)
            .saturating_add(self.owned_extremum_bytes)
            .saturating_add(self.registry.allocated_bytes())
    }
}

/// Bounded max-heap candidate for Top-K selection before output string
/// materialization.
///
/// Ordered so the **worst** of the currently retained Top-K candidates sits at
/// the top of [`BinaryHeap`] (smallest `count`, and on equal `count`, largest
/// [`GroupKey`] in ascending SQL order so smaller keys win tie-breaks).
struct TopKHeapEntry<'a> {
    /// Accumulated `COUNT` value for this group.
    count: u64,
    /// Radix partition index (`0` for single-accumulator selection).
    part_idx: usize,
    /// Dense group index within `parts[part_idx]`.
    group_idx: usize,
    /// Group key handle (for deterministic tie-breaking on equal `count`).
    key: GroupKey,
    /// Arena backing `key` if it is an out-of-line string.
    arena: &'a StringArena,
    /// Secondary key sort direction (`true` = `DESC`, `false` = `ASC`).
    key_descending: bool,
    /// Secondary key null placement (`true` = `NULLS FIRST`, `false` = `NULLS LAST`).
    key_nulls_first: bool,
}

impl TopKHeapEntry<'_> {
    /// Compares two candidates in desired output order: `count DESC`, then
    /// `key` according to `(key_descending, key_nulls_first)`.
    #[inline]
    fn cmp_best_first(&self, other: &Self) -> Ordering {
        other.count.cmp(&self.count).then_with(|| {
            self.key.cmp_cross_arena_with_order(
                self.arena,
                other.key,
                other.arena,
                self.key_descending,
                self.key_nulls_first,
            )
        })
    }

    /// Returns `true` if `self` ranks strictly better than `other` in
    /// `(count DESC, key ASC)` order.
    #[inline]
    fn is_better_than(&self, other: &Self) -> bool {
        self.cmp_best_first(other) == Ordering::Less
    }
}

impl PartialEq for TopKHeapEntry<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp_best_first(other) == Ordering::Equal
    }
}

impl Eq for TopKHeapEntry<'_> {}

impl PartialOrd for TopKHeapEntry<'_> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopKHeapEntry<'_> {
    /// Max-heap order puts the **worst** retained entry at the root so
    /// [`BinaryHeap::peek`] exposes the eviction threshold in `O(1)`.
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_best_first(other)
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
            let mut builder = StringBuilder::with_capacity(len, len.saturating_mul(8));
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes.as_ref()).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Utf8View => {
            let mut builder = StringViewBuilder::with_capacity(len);
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes.as_ref()).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeUtf8 => {
            let mut builder = LargeStringBuilder::with_capacity(len, len.saturating_mul(8));
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => {
                        let text = std::str::from_utf8(bytes.as_ref()).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 extremum: {e}"))
                        })?;
                        builder.append_value(text);
                    }
                }
            }
            Arc::new(builder.finish())
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => builder.append_value(bytes.as_ref()),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(len);
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => builder.append_value(bytes.as_ref()),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for (ext, registry) in items {
                let (opt_bytes, was_deferred) = ext.resolve(registry)?;
                if was_deferred {
                    deferred_count = deferred_count.saturating_add(1);
                }
                match opt_bytes {
                    None => builder.append_null(),
                    Some(bytes) => builder.append_value(bytes.as_ref()),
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::encodings::fastlanes::{PrimitiveTile, TileValidity};

    use super::{DictGroupAccumulator, DictGroupAggKind, DictTopKSpec, DictValuesSlice};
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
        acc.consume_live_codes(dict_slice, &counter, &source_field, None, None)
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
            .consume_live_codes(dict_slice2, &counter, &source_field, Some(&expr), None)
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
            &schema,
            &DataType::Utf8,
            asc_spec,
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
}
