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
use vortex::array::arrays::VarBinViewArray;
use vortex::mask::Mask;

use super::DictWorkDiagnosticCounts;
use super::front_light::SliceCodeCounter;
use crate::oracle::fused::keys::GroupKeyTable;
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

    /// Returns a pointer/length identity pair for deduplicating identical
    /// dictionary slices inside [`DictRegistry`].
    #[inline]
    fn identity_key(&self) -> (usize, usize) {
        match self {
            Self::Flat(retained) => {
                let f = retained.flat();
                (f.bytes.as_ptr() as usize, f.bytes.len())
            }
            Self::VarBinView { values, .. } => (values.views().as_ptr() as usize, values.len()),
        }
    }

    /// Returns `Ok(Some(bytes))` for a valid entry at `code`, `Ok(None)` when
    /// `code` refers to a `NULL` dictionary entry, or `Err` if `code` is out
    /// of bounds.
    #[inline]
    pub(crate) fn get_opt_bytes(&self, code: u32) -> DataFusionResult<Option<Cow<'_, [u8]>>> {
        match self {
            Self::Flat(retained) => {
                let flat = retained.flat();
                let bytes = flat.get_bytes(code).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "dictionary code {code} out of bounds for dict_len={}",
                        flat.len()
                    ))
                })?;
                Ok(Some(Cow::Borrowed(bytes)))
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
                Ok(Some(Cow::Owned(values.bytes_at(idx).as_slice().to_vec())))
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
                    cand_bytes.as_ref() < cur_bytes.as_ref()
                } else {
                    cand_bytes.as_ref() > cur_bytes.as_ref()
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
                    cand_bytes.as_ref() < cur_bytes.as_slice()
                } else {
                    cand_bytes.as_ref() > cur_bytes.as_slice()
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
                    bytes < cur_bytes.as_ref()
                } else {
                    bytes > cur_bytes.as_ref()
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
                let opt_bytes = dict.get_opt_bytes(*code)?;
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

/// Per-group aggregate state for one [`DictGroupAggKind`].
#[derive(Clone, Debug)]
enum DictGroupAggState {
    /// Accumulated `COUNT(*)` or `COUNT(col)` value.
    Count(u64),
    /// Accumulated deferred `MIN(col)` / `MAX(col)` value.
    Extremum(DeferredStringExtremum),
}

impl DictGroupAggState {
    /// Initializes an empty state matching `kind`.
    fn new(kind: &DictGroupAggKind) -> Self {
        match kind {
            DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol => Self::Count(0),
            DictGroupAggKind::MinSameCol { .. } | DictGroupAggKind::MaxSameCol { .. } => {
                Self::Extremum(DeferredStringExtremum::Empty)
            }
        }
    }
}

/// Cross-file dictionary-domain grouped aggregate accumulator.
pub(crate) struct DictGroupAccumulator {
    /// Cross-file group key identity table (`64-bit hash + exact byte equality`).
    keys: GroupKeyTable,
    /// Per-group aggregate states (`groups[group_id][agg_idx]`).
    groups: Vec<Vec<DictGroupAggState>>,
    /// Pinned [`RetainedFlatDict`] registry backing deferred `MIN`/`MAX` locators.
    registry: DictRegistry,
    /// Ordered aggregate descriptors.
    aggs: Vec<DictGroupAggKind>,
    /// Incremental heap byte total for per-group state vectors and owned
    /// fallback extremum buffers, keeping [`Self::allocated_bytes`] `O(1)`.
    group_state_bytes: usize,
}

impl DictGroupAccumulator {
    /// Creates an empty accumulator for `aggs`.
    #[must_use]
    pub(crate) fn new(aggs: &[DictGroupAggKind]) -> Self {
        Self {
            keys: GroupKeyTable::new(),
            groups: Vec::new(),
            registry: DictRegistry::default(),
            aggs: aggs.to_vec(),
            group_state_bytes: 0,
        }
    }

    /// Appends a freshly initialized per-group state row and updates
    /// [`Self::group_state_bytes`] in `O(1)`.
    #[inline]
    fn push_new_group(&mut self) {
        let row: Vec<DictGroupAggState> = self.aggs.iter().map(DictGroupAggState::new).collect();
        self.group_state_bytes = self.group_state_bytes.saturating_add(
            row.capacity()
                .saturating_mul(size_of::<DictGroupAggState>()),
        );
        self.groups.push(row);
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
            let dict_slot = self.registry.register(dict_slice);
            let mut valid_touched: Vec<u32> = Vec::with_capacity(touched.len());
            {
                let dict = self.registry.get(dict_slot);
                for &code in touched {
                    if dict.get_opt_bytes(code)?.is_some() {
                        valid_touched.push(code);
                    } else {
                        total_null_count = total_null_count.saturating_add(counter.count_of(code));
                    }
                }
            }
            if !valid_touched.is_empty() {
                if let Some(expr) = key_expr {
                    let compact_batch = build_live_codes_batch(
                        self.registry.get(dict_slot),
                        &valid_touched,
                        source_field,
                    )?;
                    let evaluated = expr
                        .evaluate(&compact_batch)?
                        .into_array(valid_touched.len())?;
                    if let Some(diag) = work_diag {
                        diag.deferred_materializations.add(valid_touched.len());
                    }
                    for (row_idx, &code) in valid_touched.iter().enumerate() {
                        let count = counter.count_of(code);
                        let (group_id, is_new) =
                            self.keys.intern_arrow_value(evaluated.as_ref(), row_idx)?;
                        self.update_group_from_dict_code(group_id, is_new, count, dict_slot, code)?;
                    }
                } else {
                    for &code in &valid_touched {
                        let count = counter.count_of(code);
                        let Some(bytes) = self.registry.get(dict_slot).get_opt_bytes(code)? else {
                            continue;
                        };
                        let (group_id, is_new) = self.keys.intern_bytes(bytes.as_ref());
                        self.update_group_from_dict_code(group_id, is_new, count, dict_slot, code)?;
                    }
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
        dict_slot: u32,
        code: u32,
    ) -> DataFusionResult<()> {
        if is_new {
            self.push_new_group();
        }
        let flat = self.registry.get(dict_slot);
        let states = &mut self.groups[group_id];
        for (state, kind) in states.iter_mut().zip(self.aggs.iter()) {
            match (state, kind) {
                (
                    DictGroupAggState::Count(c),
                    DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol,
                ) => {
                    *c = c.saturating_add(count);
                }
                (DictGroupAggState::Extremum(ext), DictGroupAggKind::MinSameCol { .. }) => {
                    ext.update_dict_code(dict_slot, code, flat, &self.registry, true)?;
                }
                (DictGroupAggState::Extremum(ext), DictGroupAggKind::MaxSameCol { .. }) => {
                    ext.update_dict_code(dict_slot, code, flat, &self.registry, false)?;
                }
                _ => {}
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
        for (state, kind) in self.groups[group_id].iter_mut().zip(self.aggs.iter()) {
            if matches!(kind, DictGroupAggKind::CountStar)
                && let DictGroupAggState::Count(c) = state
            {
                *c = c.saturating_add(null_count);
            }
        }
        Ok(())
    }

    /// Consumes a non-dictionary fallback Arrow string/binary array with
    /// optional `ancestor_mask`, recording `full_string_fallback_rows`.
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

        for row in 0..len {
            let (group_id, is_new) = self.keys.intern_arrow_value(key_array.as_ref(), row)?;
            let src_bytes = read_arrow_opt_bytes(masked_source.as_ref(), row)?;
            if is_new {
                self.push_new_group();
            }
            let states = &mut self.groups[group_id];
            for (state, kind) in states.iter_mut().zip(self.aggs.iter()) {
                match (state, kind) {
                    (DictGroupAggState::Count(c), DictGroupAggKind::CountStar) => {
                        *c = c.saturating_add(1);
                    }
                    (DictGroupAggState::Count(c), DictGroupAggKind::CountSameCol) => {
                        if src_bytes.is_some() {
                            *c = c.saturating_add(1);
                        }
                    }
                    (DictGroupAggState::Extremum(ext), DictGroupAggKind::MinSameCol { .. }) => {
                        if let Some(b) = src_bytes {
                            let before = ext.allocated_bytes();
                            ext.update_owned_bytes(b, &self.registry, true)?;
                            let after = ext.allocated_bytes();
                            self.group_state_bytes = self
                                .group_state_bytes
                                .saturating_sub(before)
                                .saturating_add(after);
                        }
                    }
                    (DictGroupAggState::Extremum(ext), DictGroupAggKind::MaxSameCol { .. }) => {
                        if let Some(b) = src_bytes {
                            let before = ext.allocated_bytes();
                            ext.update_owned_bytes(b, &self.registry, false)?;
                            let after = ext.allocated_bytes();
                            self.group_state_bytes = self
                                .group_state_bytes
                                .saturating_sub(before)
                                .saturating_add(after);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Merges another file's [`DictGroupAccumulator`] into `self` by cross-file
    /// key identity (`64-bit hash + exact byte equality`), remapping deferred
    /// dictionary slots without copying dictionary bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a deferred dictionary code is
    /// out of bounds.
    pub(crate) fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        let slot_remap: Vec<u32> = other
            .registry
            .dicts()
            .iter()
            .map(|d| self.registry.register(d.clone()))
            .collect();

        for (other_key, other_states) in other.keys.keys().iter().zip(other.groups) {
            let (group_id, is_new) = self.keys.intern_from_other(*other_key, other.keys.arena());
            if is_new {
                self.push_new_group();
            }
            let target_states = &mut self.groups[group_id];
            for ((dst, src), kind) in target_states
                .iter_mut()
                .zip(other_states)
                .zip(self.aggs.iter())
            {
                match (dst, src, kind) {
                    (
                        DictGroupAggState::Count(a),
                        DictGroupAggState::Count(b),
                        DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol,
                    ) => {
                        *a = a.saturating_add(b);
                    }
                    (
                        DictGroupAggState::Extremum(a),
                        DictGroupAggState::Extremum(b),
                        DictGroupAggKind::MinSameCol { .. },
                    ) => {
                        let remapped = match b {
                            DeferredStringExtremum::DictRef { dict_slot, code } => {
                                DeferredStringExtremum::DictRef {
                                    dict_slot: slot_remap[dict_slot as usize],
                                    code,
                                }
                            }
                            other_ext => other_ext,
                        };
                        let before = a.allocated_bytes();
                        a.merge_from(remapped, &self.registry, true)?;
                        let after = a.allocated_bytes();
                        self.group_state_bytes = self
                            .group_state_bytes
                            .saturating_sub(before)
                            .saturating_add(after);
                    }
                    (
                        DictGroupAggState::Extremum(a),
                        DictGroupAggState::Extremum(b),
                        DictGroupAggKind::MaxSameCol { .. },
                    ) => {
                        let remapped = match b {
                            DeferredStringExtremum::DictRef { dict_slot, code } => {
                                DeferredStringExtremum::DictRef {
                                    dict_slot: slot_remap[dict_slot as usize],
                                    code,
                                }
                            }
                            other_ext => other_ext,
                        };
                        let before = a.allocated_bytes();
                        a.merge_from(remapped, &self.registry, false)?;
                        let after = a.allocated_bytes();
                        self.group_state_bytes = self
                            .group_state_bytes
                            .saturating_sub(before)
                            .saturating_add(after);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Emits all accumulated groups as one Arrow [`RecordBatch`] matching
    /// `output_schema`, materializing deferred `MIN`/`MAX` dictionary locators
    /// once per group.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if UTF-8 validation or `RecordBatch::try_new`
    /// fails.
    pub(crate) fn emit_batch(
        &self,
        output_schema: &SchemaRef,
        key_output_type: &DataType,
        _output_mode: AggregateOutputMode,
        work_diag: Option<&DictWorkDiagnosticCounts>,
    ) -> DataFusionResult<RecordBatch> {
        let num_groups = self.keys.len();
        if num_groups == 0 {
            return Ok(RecordBatch::new_empty(Arc::clone(output_schema)));
        }

        let mut columns: Vec<ArrayRef> = Vec::with_capacity(1 + self.aggs.len());
        columns.push(self.keys.emit_arrow_column(key_output_type)?);

        let mut deferred_mat_count = 0_usize;
        for (agg_idx, kind) in self.aggs.iter().enumerate() {
            match kind {
                DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol => {
                    let mut builder = Int64Builder::with_capacity(num_groups);
                    for row in &self.groups {
                        match &row[agg_idx] {
                            DictGroupAggState::Count(c) => {
                                builder.append_value(i64::try_from(*c).unwrap_or(i64::MAX));
                            }
                            DictGroupAggState::Extremum(_) => {
                                return Err(DataFusionError::Internal(
                                    "state mismatch emitting Count".to_owned(),
                                ));
                            }
                        }
                    }
                    columns.push(Arc::new(builder.finish()));
                }
                DictGroupAggKind::MinSameCol { data_type }
                | DictGroupAggKind::MaxSameCol { data_type } => {
                    let (col, mat_count) =
                        emit_extremum_column(&self.groups, agg_idx, &self.registry, data_type)?;
                    deferred_mat_count = deferred_mat_count.saturating_add(mat_count);
                    columns.push(col);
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

    /// Estimates heap bytes currently allocated by this accumulator in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.keys
            .allocated_bytes()
            .saturating_add(
                self.groups
                    .capacity()
                    .saturating_mul(size_of::<Vec<DictGroupAggState>>()),
            )
            .saturating_add(self.group_state_bytes)
            .saturating_add(self.registry.allocated_bytes())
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
                        let text = std::str::from_utf8(bytes.as_ref()).map_err(|e| {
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
                        let text = std::str::from_utf8(bytes.as_ref()).map_err(|e| {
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
                        let text = std::str::from_utf8(bytes.as_ref()).map_err(|e| {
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
                    Some(bytes) => builder.append_value(bytes.as_ref()),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::BinaryView => {
            let mut builder = BinaryViewBuilder::with_capacity(len);
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes.as_ref()),
                    None => builder.append_null(),
                }
            }
            Arc::new(builder.finish())
        }
        DataType::LargeBinary => {
            let mut builder = LargeBinaryBuilder::with_capacity(len, len.saturating_mul(8));
            for &code in touched {
                match dict.get_opt_bytes(code)? {
                    Some(bytes) => builder.append_value(bytes.as_ref()),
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

/// Emits one deferred `MIN`/`MAX` output column, returning `(array, deferred_count)`.
fn emit_extremum_column(
    groups: &[Vec<DictGroupAggState>],
    agg_idx: usize,
    registry: &DictRegistry,
    data_type: &DataType,
) -> DataFusionResult<(ArrayRef, usize)> {
    let len = groups.len();
    let mut deferred_count = 0_usize;
    let array: ArrayRef = match data_type {
        DataType::Utf8 => {
            let mut builder = StringBuilder::with_capacity(len, len.saturating_mul(8));
            for row in groups {
                let DictGroupAggState::Extremum(ext) = &row[agg_idx] else {
                    return Err(DataFusionError::Internal(
                        "state mismatch emitting Extremum".to_owned(),
                    ));
                };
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
            for row in groups {
                let DictGroupAggState::Extremum(ext) = &row[agg_idx] else {
                    return Err(DataFusionError::Internal(
                        "state mismatch emitting Extremum".to_owned(),
                    ));
                };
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
            for row in groups {
                let DictGroupAggState::Extremum(ext) = &row[agg_idx] else {
                    return Err(DataFusionError::Internal(
                        "state mismatch emitting Extremum".to_owned(),
                    ));
                };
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
            for row in groups {
                let DictGroupAggState::Extremum(ext) = &row[agg_idx] else {
                    return Err(DataFusionError::Internal(
                        "state mismatch emitting Extremum".to_owned(),
                    ));
                };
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
            for row in groups {
                let DictGroupAggState::Extremum(ext) = &row[agg_idx] else {
                    return Err(DataFusionError::Internal(
                        "state mismatch emitting Extremum".to_owned(),
                    ));
                };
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
            for row in groups {
                let DictGroupAggState::Extremum(ext) = &row[agg_idx] else {
                    return Err(DataFusionError::Internal(
                        "state mismatch emitting Extremum".to_owned(),
                    ));
                };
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
