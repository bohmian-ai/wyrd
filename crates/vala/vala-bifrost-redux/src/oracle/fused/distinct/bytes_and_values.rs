#[cfg(test)]
use super::OwnedGroupKey;
use super::{
    ArenaStr, Array, BinaryArray, BinaryViewArray, BoundedStringInterner, ByteArena, BytesInterner,
    DataFusionError, DataFusionResult, DataType, Date32Array, Date64Array, DictCodeTile,
    DictTileRef, DistinctSwwcStage, DistinctWorkerStream, Float32Array, Float64Array,
    FusedGroupKey, GroupedScratchKey, IngestBudget, Int8Array, Int16Array, Int32Array, Int64Array,
    LargeBinaryArray, LargeStringArray, LocalByteHasher, MergeGroupKey, PrimitiveTile,
    RiderColSpec, RiderKind, RiderState, StringArray, StringViewArray, TileColumn, TileScratch,
    TileValidity, TimeUnit, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array, WorkerGroupTable, resolve_arrow_dict_entry, try_intern_bytes,
    try_intern_bytes_with_hash,
};

/// Interns one non-null dictionary code from `dict_ref` into `arena`, reusing
/// cached `entry_hashes` when available.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `code` is out of bounds or
/// [`DataFusionError::ResourcesExhausted`] if `budget` refuses arena growth.
#[inline]
fn intern_dict_entry_bytes(
    dict_ref: DictTileRef<'_>,
    entry_hashes: Option<&[u64]>,
    code: u32,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<ArenaStr> {
    let idx = code as usize;
    let dict_len = dict_ref.len();
    let bytes = dict_ref.get_bytes(code).ok_or_else(|| {
        DataFusionError::Internal(format!(
            "dictionary code {code} out of bounds for dict len={dict_len}"
        ))
    })?;
    if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
        try_intern_bytes_with_hash(arena, bytes, h, budget)
    } else {
        try_intern_bytes(arena, bytes, hasher, budget)
    }
}

impl DistinctWorkerStream<(), ArenaStr> {
    /// Scans an all-valid dictionary code slice in L1-resident chunks, marking
    /// first-seen codes in `interner.dict_cache.seen_bits` before resolving
    /// bytes or staging pairs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on out-of-bounds dictionary codes
    /// or [`DataFusionError::ResourcesExhausted`] on OOM.
    fn ingest_global_dict_all_valid<C: Copy + Into<u32> + Ord>(
        &mut self,
        dict_ref: DictTileRef<'_>,
        values: &[C],
        interner: &mut BytesInterner<'_>,
        arena: &mut ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        const CHUNK: usize = 1_024;
        let dict_len = dict_ref.len();
        let all_values_valid = dict_ref.all_values_valid();
        let entry_hashes = dict_ref.entry_hashes();
        let mut stage = DistinctSwwcStage::from_stream(self.prepare_stage(budget)?);
        let mut new_codes = [0u32; CHUNK];
        for chunk in values.chunks(CHUNK) {
            let max_code = chunk.iter().copied().fold(0u32, |a, b| a.max(b.into()));
            if !matches!(usize::try_from(max_code), Ok(m) if m < dict_len) {
                return Err(DataFusionError::Internal(format!(
                    "dictionary code {max_code} out of bounds for dict len={dict_len}"
                )));
            }
            let mut new_len = 0usize;
            let mut prev_code: Option<u32> = None;
            let seen = &mut interner.dict_cache.seen_bits;
            for &raw_code in chunk {
                let code_u32 = raw_code.into();
                if prev_code == Some(code_u32) {
                    continue;
                }
                prev_code = Some(code_u32);
                let code = code_u32 as usize;
                let word = code >> 6;
                let bit = 1u64 << (code & 63);
                let prev = seen[word];
                if (prev & bit) == 0 {
                    seen[word] = prev | bit;
                    new_codes[new_len] = code_u32;
                    new_len += 1;
                }
            }
            #[cfg(test)]
            {
                interner.dict_cache.dedup_skips = interner
                    .dict_cache
                    .dedup_skips
                    .saturating_add(chunk.len().saturating_sub(new_len));
            }
            for &code in &new_codes[..new_len] {
                if !all_values_valid && !dict_ref.is_value_valid(code as usize) {
                    continue;
                }
                let interned = intern_dict_entry_bytes(
                    dict_ref,
                    entry_hashes,
                    code,
                    arena,
                    interner.hasher,
                    budget,
                )?;
                stage.try_push(((), 0), (interned, interned.hash), arena, self, budget)?;
            }
        }
        stage.try_flush(self, budget)
    }

    /// Scans a masked dictionary code slice, marking first-seen codes in
    /// `interner.dict_cache.seen_bits` before resolving bytes or staging pairs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on out-of-bounds dictionary codes
    /// or [`DataFusionError::ResourcesExhausted`] on OOM.
    fn ingest_global_dict_masked<C: Copy + Into<u32>>(
        &mut self,
        dict_ref: DictTileRef<'_>,
        values: &[C],
        mask: &[bool],
        interner: &mut BytesInterner<'_>,
        arena: &mut ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let dict_len = dict_ref.len();
        let all_values_valid = dict_ref.all_values_valid();
        let entry_hashes = dict_ref.entry_hashes();
        let mut stage = DistinctSwwcStage::from_stream(self.prepare_stage(budget)?);
        let mut prev_code: Option<u32> = None;
        for (r, &raw_code) in values.iter().enumerate() {
            if !mask[r] {
                continue;
            }
            let code = raw_code.into();
            if prev_code == Some(code) {
                #[cfg(test)]
                {
                    interner.dict_cache.dedup_skips =
                        interner.dict_cache.dedup_skips.saturating_add(1);
                }
                continue;
            }
            prev_code = Some(code);
            let idx = usize::try_from(code).map_err(|_| {
                DataFusionError::Internal(format!(
                    "dictionary code {code} exceeds usize for dict len={dict_len}"
                ))
            })?;
            if idx >= dict_len {
                return Err(DataFusionError::Internal(format!(
                    "dictionary code {code} out of bounds for dict len={dict_len}"
                )));
            }
            let word = idx >> 6;
            let bit = 1u64 << (idx & 63);
            let prev = interner.dict_cache.seen_bits[word];
            if (prev & bit) != 0 {
                #[cfg(test)]
                {
                    interner.dict_cache.dedup_skips =
                        interner.dict_cache.dedup_skips.saturating_add(1);
                }
                continue;
            }
            interner.dict_cache.seen_bits[word] = prev | bit;
            if !all_values_valid && !dict_ref.is_value_valid(idx) {
                continue;
            }
            let interned = intern_dict_entry_bytes(
                dict_ref,
                entry_hashes,
                code,
                arena,
                interner.hasher,
                budget,
            )?;
            stage.try_push(((), 0), (interned, interned.hash), arena, self, budget)?;
        }
        stage.try_flush(self, budget)
    }

    /// Binds `dict_ref`'s bitmap and ingests `num_rows` of dictionary codes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on out-of-bounds dictionary codes
    /// or [`DataFusionError::ResourcesExhausted`] on OOM.
    fn ingest_global_dict_codes<C: Copy + Into<u32> + Ord>(
        &mut self,
        dict_ref: DictTileRef<'_>,
        codes: &PrimitiveTile<'_, C>,
        num_rows: usize,
        interner: &mut BytesInterner<'_>,
        arena: &mut ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<usize> {
        if interner.dict_cache.try_bind_bitmap_ref(dict_ref, budget)? {
            #[cfg(test)]
            {
                let valid_rows = match codes.validity {
                    TileValidity::AllValid => num_rows,
                    TileValidity::AllNull => 0,
                    TileValidity::Mask(mask) => mask[..num_rows].iter().filter(|&&v| v).count(),
                };
                interner.dict_cache.dedup_skips =
                    interner.dict_cache.dedup_skips.saturating_add(valid_rows);
            }
            return Ok(0);
        }
        match codes.validity {
            TileValidity::AllValid => self.ingest_global_dict_all_valid(
                dict_ref,
                &codes.values[..num_rows],
                interner,
                arena,
                budget,
            )?,
            TileValidity::AllNull => {}
            TileValidity::Mask(mask) => self.ingest_global_dict_masked(
                dict_ref,
                &codes.values[..num_rows],
                &mask[..num_rows],
                interner,
                arena,
                budget,
            )?,
        }
        Ok(num_rows)
    }

    /// Ingests `num_rows` of a global string/binary distinct column into `self`,
    /// marking dictionary codes in a compact L1-resident `u64` bitmap BEFORE
    /// string byte resolution, arena copy, or SWWC push (reusing cached
    /// [`RetainedFlatDict::entry_hashes`] when available), and interning
    /// non-dictionary fallback strings via [`BoundedStringInterner`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
    /// [`DataFusionError::Execution`] for unsupported column types.
    pub(super) fn ingest_global_bytes(
        &mut self,
        col: &TileColumn<'_>,
        num_rows: usize,
        interner: &mut BytesInterner<'_>,
        arena: &mut ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<usize> {
        if let Some((dict_ref, code_tile)) = col.as_dict_tile() {
            return match code_tile {
                DictCodeTile::U32(codes) => self
                    .ingest_global_dict_codes(dict_ref, codes, num_rows, interner, arena, budget),
                DictCodeTile::U16(codes) => self
                    .ingest_global_dict_codes(dict_ref, codes, num_rows, interner, arena, budget),
                DictCodeTile::U8(codes) => self
                    .ingest_global_dict_codes(dict_ref, codes, num_rows, interner, arena, budget),
            };
        }
        let mut stage = DistinctSwwcStage::from_stream(self.prepare_stage(budget)?);
        let mut prev_interned: Option<ArenaStr> = None;
        for r in 0..num_rows {
            if let Some(bytes) = col.extract_bytes(r)? {
                if let Some(prev) = prev_interned
                    && arena.as_bytes(prev) == bytes
                {
                    continue;
                }
                let interned =
                    interner
                        .str_interner
                        .try_intern(bytes, arena, interner.hasher, budget)?;
                prev_interned = Some(interned);
                stage.try_push(((), 0), (interned, interned.hash), arena, self, budget)?;
            }
        }
        stage.try_flush(self, budget)?;
        Ok(num_rows)
    }
}

impl<K: MergeGroupKey> DistinctWorkerStream<K, ArenaStr> {
    /// Ingests one dictionary-encoded byte distinct column for grouped rows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on out-of-bounds dictionary codes.
    fn ingest_grouped_dict_codes<C: Copy + Into<u32>>(
        &mut self,
        dict_codes: (DictTileRef<'_>, &PrimitiveTile<'_, C>),
        interner: &mut BytesInterner<'_>,
        scratch: &mut TileScratch,
        mut null_groups: Option<&mut WorkerGroupTable<K>>,
        arena: &mut ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()>
    where
        K: GroupedScratchKey,
    {
        let (dict_ref, codes) = dict_codes;
        let (row_keys, row_hashes, any_distinct) = K::scratch_lanes(scratch);
        let num_rows = row_hashes.len();
        let has_multi_mask = !any_distinct.is_empty();
        interner
            .dict_cache
            .try_bind_ref_with_slots(dict_ref, false, budget)?;
        let mut stage = DistinctSwwcStage::from_stream(self.prepare_stage(budget)?);
        match codes.validity {
            TileValidity::AllNull => {
                if let Some(groups) = null_groups.as_deref_mut() {
                    for r in 0..num_rows {
                        let _ = groups.try_probe_or_insert(
                            row_keys[r],
                            row_hashes[r],
                            arena,
                            budget,
                        )?;
                    }
                }
            }
            TileValidity::AllValid | TileValidity::Mask(_) => {
                for r in 0..num_rows {
                    let is_valid = match codes.validity {
                        TileValidity::AllValid => true,
                        TileValidity::Mask(mask) => mask[r],
                        TileValidity::AllNull => false,
                    };
                    if is_valid
                        && let Some(interned) = interner.dict_cache.resolve_or_intern_ref(
                            dict_ref,
                            codes.values[r].into(),
                            arena,
                            interner.hasher,
                            budget,
                        )?
                    {
                        stage.try_push(
                            (row_keys[r], row_hashes[r]),
                            (interned, interned.hash),
                            arena,
                            self,
                            budget,
                        )?;
                        if has_multi_mask {
                            any_distinct[r] = true;
                        }
                    } else if let Some(groups) = null_groups.as_deref_mut() {
                        let _ = groups.try_probe_or_insert(
                            row_keys[r],
                            row_hashes[r],
                            arena,
                            budget,
                        )?;
                    }
                }
            }
        }
        stage.try_flush(self, budget)
    }

    /// Ingests grouped rows of a string/binary distinct column into `self`,
    /// caching `(ArenaStr, hash)` per dictionary code via [`DictCodeCache`] and
    /// interning non-dictionary fallback strings via [`BoundedStringInterner`] so
    /// repeated strings copy at most once into `arena`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
    /// [`DataFusionError::Execution`] for unsupported column types.
    pub(super) fn ingest_grouped_bytes(
        &mut self,
        col: &TileColumn<'_>,
        interner: &mut BytesInterner<'_>,
        scratch: &mut TileScratch,
        mut null_groups: Option<&mut WorkerGroupTable<K>>,
        arena: &mut ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()>
    where
        K: GroupedScratchKey,
    {
        if let Some((dict_ref, code_tile)) = col.as_dict_tile() {
            return match code_tile {
                DictCodeTile::U32(codes) => self.ingest_grouped_dict_codes(
                    (dict_ref, codes),
                    interner,
                    scratch,
                    null_groups,
                    arena,
                    budget,
                ),
                DictCodeTile::U16(codes) => self.ingest_grouped_dict_codes(
                    (dict_ref, codes),
                    interner,
                    scratch,
                    null_groups,
                    arena,
                    budget,
                ),
                DictCodeTile::U8(codes) => self.ingest_grouped_dict_codes(
                    (dict_ref, codes),
                    interner,
                    scratch,
                    null_groups,
                    arena,
                    budget,
                ),
            };
        }
        let (row_keys, row_hashes, any_distinct) = K::scratch_lanes(scratch);
        let num_rows = row_hashes.len();
        let has_multi_mask = !any_distinct.is_empty();
        let mut stage = DistinctSwwcStage::from_stream(self.prepare_stage(budget)?);
        for r in 0..num_rows {
            if let Some(bytes) = col.extract_bytes(r)? {
                let interned =
                    interner
                        .str_interner
                        .try_intern(bytes, arena, interner.hasher, budget)?;
                stage.try_push(
                    (row_keys[r], row_hashes[r]),
                    (interned, interned.hash),
                    arena,
                    self,
                    budget,
                )?;
                if has_multi_mask {
                    any_distinct[r] = true;
                }
            } else if let Some(groups) = null_groups.as_deref_mut() {
                let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], arena, budget)?;
            }
        }
        stage.try_flush(self, budget)
    }
}

/// Converts a borrowed [`FusedGroupKey`] into an [`OwnedGroupKey`].
#[cfg(test)]
pub(super) fn own_group_key(key: FusedGroupKey, arena: &ByteArena) -> OwnedGroupKey {
    match key {
        FusedGroupKey::Empty => OwnedGroupKey::Empty,
        FusedGroupKey::Int64(v) => OwnedGroupKey::Int64(v),
        FusedGroupKey::UInt64(v) => OwnedGroupKey::UInt64(v),
        FusedGroupKey::Str(s) => OwnedGroupKey::Bytes(s.map(|h| arena.as_bytes(h).to_vec())),
    }
}

/// Interns an [`OwnedGroupKey`] into `arena` as a [`FusedGroupKey`].
#[cfg(test)]
pub(super) fn intern_owned_group_key(
    key: &OwnedGroupKey,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
) -> DataFusionResult<FusedGroupKey> {
    match key {
        OwnedGroupKey::Empty => Ok(FusedGroupKey::Empty),
        OwnedGroupKey::Int64(v) => Ok(FusedGroupKey::Int64(*v)),
        OwnedGroupKey::UInt64(v) => Ok(FusedGroupKey::UInt64(*v)),
        OwnedGroupKey::Bytes(Some(b)) => Ok(FusedGroupKey::Str(Some(arena.push_bytes(b, hasher)?))),
        OwnedGroupKey::Bytes(None) => Ok(FusedGroupKey::Str(None)),
    }
}

/// Extracts row `r` from a group-key Arrow array (including dictionary-encoded
/// arrays) into a [`FusedGroupKey`], pre-admitting any arena growth via `budget`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if arena growth exceeds the
/// query memory pool, or [`DataFusionError::Execution`] for unsupported types.
pub(super) fn extract_group_key(
    array: &dyn Array,
    row: usize,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<FusedGroupKey> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        return extract_dict_group_key(array, row, str_interner, arena, hasher, budget);
    }
    if array.is_null(row) {
        return Ok(match array.data_type() {
            DataType::UInt64 => FusedGroupKey::UInt64(None),
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => FusedGroupKey::Str(None),
            _ => FusedGroupKey::Int64(None),
        });
    }
    if let Some(bytes) = extract_bytes_value(array, row)? {
        let interned = str_interner.try_intern(bytes, arena, hasher, budget)?;
        return Ok(FusedGroupKey::Str(Some(interned)));
    }
    if matches!(array.data_type(), DataType::UInt64)
        && let Some(u) = extract_u64_value(array, row)?
    {
        return Ok(FusedGroupKey::UInt64(Some(u)));
    }
    if let Some(i) = extract_i64_value(array, row)? {
        return Ok(FusedGroupKey::Int64(Some(i)));
    }
    Err(DataFusionError::Execution(format!(
        "unsupported fused distinct group key type: {:?}",
        array.data_type()
    )))
}

/// Resolves a dictionary-encoded group key at `row` into its underlying value.
fn extract_dict_group_key(
    array: &dyn Array,
    row: usize,
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<FusedGroupKey> {
    let (values, val_idx) = resolve_arrow_dict_entry(array, row)?;
    match val_idx {
        Some(idx) => extract_group_key(values, idx, str_interner, arena, hasher, budget),
        None => Ok(match values.data_type() {
            DataType::UInt64 => FusedGroupKey::UInt64(None),
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => FusedGroupKey::Str(None),
            _ => FusedGroupKey::Int64(None),
        }),
    }
}

/// Extracts a non-null `i32` value from `array` at `row`, unwrapping dictionary
/// encoding when present.
pub(super) fn extract_i32_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<i32>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_i32_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => i32::from(downcast::<Int8Array>(array)?.value(row)),
        DataType::Int16 => i32::from(downcast::<Int16Array>(array)?.value(row)),
        DataType::Int32 => downcast::<Int32Array>(array)?.value(row),
        DataType::UInt8 => i32::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => i32::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::Date32 => downcast::<Date32Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported i32 distinct value type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null `i64` value from `array` at `row`, unwrapping dictionary
/// encoding when present.
pub(super) fn extract_i64_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<i64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_i64_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => i64::from(downcast::<Int8Array>(array)?.value(row)),
        DataType::Int16 => i64::from(downcast::<Int16Array>(array)?.value(row)),
        DataType::Int32 => i64::from(downcast::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast::<Int64Array>(array)?.value(row),
        DataType::UInt8 => i64::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => i64::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => i64::from(downcast::<UInt32Array>(array)?.value(row)),
        DataType::Date32 => i64::from(downcast::<Date32Array>(array)?.value(row)),
        DataType::Date64 => downcast::<Date64Array>(array)?.value(row),
        DataType::Timestamp(TimeUnit::Second, _) => {
            downcast::<TimestampSecondArray>(array)?.value(row)
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            downcast::<TimestampMillisecondArray>(array)?.value(row)
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            downcast::<TimestampMicrosecondArray>(array)?.value(row)
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            downcast::<TimestampNanosecondArray>(array)?.value(row)
        }
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported i64 value type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null `u64` value from `array` at `row`, unwrapping dictionary
/// encoding when present.
pub(super) fn extract_u64_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<u64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_u64_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::UInt8 => u64::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => u64::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => u64::from(downcast::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast::<UInt64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported u64 value type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null `f64` value from `array` at `row` (supporting integer and
/// floating-point numeric types).
pub(super) fn extract_f64_value(array: &dyn Array, row: usize) -> DataFusionResult<Option<f64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_f64_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => f64::from(downcast::<Int8Array>(array)?.value(row)),
        DataType::Int16 => f64::from(downcast::<Int16Array>(array)?.value(row)),
        DataType::Int32 => f64::from(downcast::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast::<Int64Array>(array)?.value(row) as f64,
        DataType::UInt8 => f64::from(downcast::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => f64::from(downcast::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => f64::from(downcast::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast::<UInt64Array>(array)?.value(row) as f64,
        DataType::Float32 => f64::from(downcast::<Float32Array>(array)?.value(row)),
        DataType::Float64 => downcast::<Float64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported numeric rider type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts a non-null byte slice from string/binary/dictionary arrays at `row`.
pub(super) fn extract_bytes_value(
    array: &dyn Array,
    row: usize,
) -> DataFusionResult<Option<&[u8]>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_bytes_value(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let bytes = match array.data_type() {
        DataType::Utf8 => downcast::<StringArray>(array)?.value(row).as_bytes(),
        DataType::LargeUtf8 => downcast::<LargeStringArray>(array)?.value(row).as_bytes(),
        DataType::Utf8View => downcast::<StringViewArray>(array)?.value(row).as_bytes(),
        DataType::Binary => downcast::<BinaryArray>(array)?.value(row),
        DataType::LargeBinary => downcast::<LargeBinaryArray>(array)?.value(row),
        DataType::BinaryView => downcast::<BinaryViewArray>(array)?.value(row),
        _ => return Ok(None),
    };
    Ok(Some(bytes))
}

/// Resolves the [`TileColumn`] referenced by `rider_spec`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if `col_idx` is missing or absent
/// from `cols`.
#[inline]
fn resolve_rider_tile_col<'a>(
    rider_spec: &RiderColSpec,
    cols: &'a [Option<TileColumn<'a>>],
    label: &str,
) -> DataFusionResult<&'a TileColumn<'a>> {
    let col_idx = rider_spec
        .col_idx
        .ok_or_else(|| DataFusionError::Internal(format!("{label} rider missing col_idx")))?;
    cols.get(col_idx).and_then(Option::as_ref).ok_or_else(|| {
        DataFusionError::Internal(format!(
            "missing rider column {col_idx} in fused distinct tile"
        ))
    })
}

/// Updates one extrema accumulator (`value`, `has_value`) with `cand` when
/// `is_better(cand, *value)` holds.
#[inline]
fn apply_extrema_candidate<T: Copy>(
    value: &mut T,
    has_value: &mut bool,
    cand: Option<T>,
    is_better: impl Fn(T, T) -> bool,
) {
    if let Some(v) = cand {
        if !*has_value || is_better(v, *value) {
            *value = v;
        }
        *has_value = true;
    }
}

/// Folds one selected row into a `MIN` or `MAX` [`RiderState`].
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on column/state mismatch or
/// [`DataFusionError::Execution`] on unsupported column types.
#[inline]
fn update_extrema_rider(
    state: &mut RiderState,
    cols: &[Option<TileColumn<'_>>],
    row: usize,
    rider_spec: &RiderColSpec,
) -> DataFusionResult<()> {
    let label = match rider_spec.kind {
        RiderKind::Min { .. } => "MIN(col)",
        RiderKind::Max { .. } => "MAX(col)",
        _ => {
            return Err(DataFusionError::Internal(format!(
                "mismatched rider kind {:?} and state {state:?}",
                rider_spec.kind
            )));
        }
    };
    let col = resolve_rider_tile_col(rider_spec, cols, label)?;
    match (&rider_spec.kind, state) {
        (RiderKind::Min { .. }, RiderState::MinI64 { value, has_value }) => {
            apply_extrema_candidate(value, has_value, col.extract_i64(row)?, |v, c| v < c);
        }
        (RiderKind::Max { .. }, RiderState::MaxI64 { value, has_value }) => {
            apply_extrema_candidate(value, has_value, col.extract_i64(row)?, |v, c| v > c);
        }
        (RiderKind::Min { .. }, RiderState::MinU64 { value, has_value }) => {
            apply_extrema_candidate(value, has_value, col.extract_u64(row)?, |v, c| v < c);
        }
        (RiderKind::Max { .. }, RiderState::MaxU64 { value, has_value }) => {
            apply_extrema_candidate(value, has_value, col.extract_u64(row)?, |v, c| v > c);
        }
        (RiderKind::Min { .. }, RiderState::MinF64 { value, has_value }) => {
            apply_extrema_candidate(value, has_value, col.extract_f64(row)?, |v, c| {
                v.total_cmp(&c) == std::cmp::Ordering::Less
            });
        }
        (RiderKind::Max { .. }, RiderState::MaxF64 { value, has_value }) => {
            apply_extrema_candidate(value, has_value, col.extract_f64(row)?, |v, c| {
                v.total_cmp(&c) == std::cmp::Ordering::Greater
            });
        }
        (kind, other) => {
            return Err(DataFusionError::Internal(format!(
                "mismatched rider kind {kind:?} and state {other:?}"
            )));
        }
    }
    Ok(())
}

/// Folds one selected row's contribution for `rider_spec` directly in-place
/// into `state` from a slice of aligned [`TileColumn`]s.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if a rider column is missing or its
/// state variant mismatches `rider_spec`, or [`DataFusionError::Execution`] on
/// unsupported column types.
pub(super) fn update_rider_from_tile_col(
    state: &mut RiderState,
    cols: &[Option<TileColumn<'_>>],
    row: usize,
    rider_spec: &RiderColSpec,
) -> DataFusionResult<()> {
    match (&rider_spec.kind, state) {
        (RiderKind::CountStar, RiderState::Count(dst)) => {
            *dst = dst.wrapping_add(1);
        }
        (RiderKind::Count { .. }, RiderState::Count(dst)) => {
            let col = resolve_rider_tile_col(rider_spec, cols, "COUNT(col)")?;
            if !col.is_null(row) {
                *dst = dst.wrapping_add(1);
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumI64 { sum, has_value }) => {
            let col = resolve_rider_tile_col(rider_spec, cols, "SUM(col)")?;
            if let Some(v) = col.extract_i64(row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumU64 { sum, has_value }) => {
            let col = resolve_rider_tile_col(rider_spec, cols, "SUM(col)")?;
            if let Some(v) = col.extract_u64(row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumF64 { sum, has_value }) => {
            let col = resolve_rider_tile_col(rider_spec, cols, "SUM(col)")?;
            if let Some(v) = col.extract_f64(row)? {
                *sum += v;
                *has_value = true;
            }
        }
        (RiderKind::Avg { .. }, RiderState::Avg { sum, count }) => {
            let col = resolve_rider_tile_col(rider_spec, cols, "AVG(col)")?;
            if let Some(v) = col.extract_f64(row)? {
                *sum += v;
                *count = count.saturating_add(1);
            }
        }
        (RiderKind::Min { .. } | RiderKind::Max { .. }, state) => {
            return update_extrema_rider(state, cols, row, rider_spec);
        }
        (kind, other) => {
            return Err(DataFusionError::Internal(format!(
                "mismatched rider kind {kind:?} and state {other:?}"
            )));
        }
    }
    Ok(())
}

/// Downcasts an Arrow array with a typed [`DataFusionError::Internal`] on mismatch.
pub(super) fn downcast<T: Array + 'static>(array: &dyn Array) -> DataFusionResult<&T> {
    array.as_any().downcast_ref::<T>().ok_or_else(|| {
        DataFusionError::Internal(format!(
            "unexpected Arrow array representation for {:?}",
            array.data_type()
        ))
    })
}
