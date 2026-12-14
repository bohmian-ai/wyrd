use super::{
    ArenaStr, BorrowedCompositePart, ByteArena, BytesInterner, CompositeInternState, CompositePart,
    DataFusionError, DataFusionResult, DataType, DictCodeCache, DictCodeRef, DictCodeTile,
    DictComparisonScratch, DictDistinctSwwcStage, DictDistinctWorkerStream, DictGroupCodeCache,
    DictRegistry, DictTileRef, DictWorkerGroupTable, DistinctStreamSet, DistinctSwwcStage,
    DistinctValue, DistinctWorkerStream, FusedDistinctAggregator, FusedDistinctSpec, FusedGroupKey,
    IngestBudget, LocalByteHasher, NULL_KEY_HASH, PrimitiveTile, RetainedFlatDict, TileColumn,
    TileScratch, TileValidity, TypedDictDistinctStream, TypedDistinctStream, WorkerGroupTable,
    composite_group_hash, mix_u64, tile_validity_is_valid,
};

/// Pre-bound column extractor for one grouping column of a two-column
/// composite key.
enum BoundCompositeCol<'a> {
    /// Signed integer column (`Int8`/`Int16`/`Int32`/`Int64`).
    Signed(&'a TileColumn<'a>),
    /// Unsigned integer column (`UInt8`/`UInt16`/`UInt32`/`UInt64`).
    Unsigned(&'a TileColumn<'a>),
    /// Dictionary-encoded byte column with `u32` codes.
    DictU32 {
        /// Registered dictionary id in `DictRegistry`.
        dict_id: u32,
        /// Borrowed dictionary reference for validity and hash lookup.
        dict_ref: DictTileRef<'a>,
        /// Code tile.
        codes: &'a PrimitiveTile<'a, u32>,
    },
    /// Dictionary-encoded byte column with `u16` codes.
    DictU16 {
        /// Registered dictionary id in `DictRegistry`.
        dict_id: u32,
        /// Borrowed dictionary reference for validity and hash lookup.
        dict_ref: DictTileRef<'a>,
        /// Code tile.
        codes: &'a PrimitiveTile<'a, u16>,
    },
    /// Dictionary-encoded byte column with `u8` codes.
    DictU8 {
        /// Registered dictionary id in `DictRegistry`.
        dict_id: u32,
        /// Borrowed dictionary reference for validity and hash lookup.
        dict_ref: DictTileRef<'a>,
        /// Code tile.
        codes: &'a PrimitiveTile<'a, u8>,
    },
    /// Non-dictionary Arrow fallback byte column.
    FallbackBytes(&'a TileColumn<'a>),
}

impl<'a> BoundCompositeCol<'a> {
    /// Binds one grouping column once per tile before the row loop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if registering the
    /// column dictionary exceeds `budget`, or [`DataFusionError::Internal`] on
    /// unsupported column layouts.
    fn bind(
        col: &'a TileColumn<'a>,
        dt: &DataType,
        cache: &mut DictGroupCodeCache,
        registry: &mut DictRegistry,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<Self> {
        let logical = match dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        match logical {
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
                Ok(Self::Signed(col))
            }
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Ok(Self::Unsigned(col))
            }
            _ => match col.as_dict_tile_any() {
                Some((dict_ref, DictCodeTile::U32(codes))) => {
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU32 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                Some((dict_ref, DictCodeTile::U16(codes))) => {
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU16 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                Some((dict_ref, DictCodeTile::U8(codes))) => {
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU8 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                None => Ok(Self::FallbackBytes(col)),
            },
        }
    }

    /// Returns `true` when this column is backed by lazy front-coded fingerprints.
    #[cfg(test)]
    #[inline]
    fn is_front_coded(&self) -> bool {
        matches!(
            self,
            Self::DictU32 {
                dict_ref: DictTileRef::FrontCoded(_),
                ..
            } | Self::DictU16 {
                dict_ref: DictTileRef::FrontCoded(_),
                ..
            } | Self::DictU8 {
                dict_ref: DictTileRef::FrontCoded(_),
                ..
            }
        )
    }

    /// Extracts one row's composite component, its canonical 64-bit hash, and
    /// `(is_dict_row, is_fallback_row)` counters.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if integer/byte extraction or lazy
    /// dictionary hash resolution fails.
    #[inline]
    fn extract_row(
        &self,
        row: usize,
        cache: &mut DictGroupCodeCache,
        hasher: &LocalByteHasher,
        #[cfg(test)] forced_composite_hash: Option<u64>,
    ) -> DataFusionResult<(BorrowedCompositePart<'a>, u64, bool, bool)> {
        match *self {
            Self::Signed(col) => match col.extract_i64(row)? {
                Some(v) => Ok((
                    BorrowedCompositePart::Resolved(CompositePart::Signed(v)),
                    mix_u64(v.cast_unsigned()),
                    false,
                    false,
                )),
                None => Ok((
                    BorrowedCompositePart::Resolved(CompositePart::Null),
                    NULL_KEY_HASH,
                    false,
                    false,
                )),
            },
            Self::Unsigned(col) => match col.extract_u64(row)? {
                Some(v) => Ok((
                    BorrowedCompositePart::Resolved(CompositePart::Unsigned(v)),
                    mix_u64(v),
                    false,
                    false,
                )),
                None => Ok((
                    BorrowedCompositePart::Resolved(CompositePart::Null),
                    NULL_KEY_HASH,
                    false,
                    false,
                )),
            },
            Self::DictU32 {
                dict_id,
                dict_ref,
                codes,
            } => Self::extract_dict_code(
                dict_id,
                dict_ref,
                tile_validity_is_valid(codes.validity, row).then(|| codes.values[row]),
                cache,
                hasher,
                #[cfg(test)]
                forced_composite_hash,
            ),
            Self::DictU16 {
                dict_id,
                dict_ref,
                codes,
            } => Self::extract_dict_code(
                dict_id,
                dict_ref,
                tile_validity_is_valid(codes.validity, row).then(|| u32::from(codes.values[row])),
                cache,
                hasher,
                #[cfg(test)]
                forced_composite_hash,
            ),
            Self::DictU8 {
                dict_id,
                dict_ref,
                codes,
            } => Self::extract_dict_code(
                dict_id,
                dict_ref,
                tile_validity_is_valid(codes.validity, row).then(|| u32::from(codes.values[row])),
                cache,
                hasher,
                #[cfg(test)]
                forced_composite_hash,
            ),
            Self::FallbackBytes(col) => match col.extract_bytes(row)? {
                Some(bytes) => Ok((
                    BorrowedCompositePart::BorrowedBytes(bytes),
                    hasher.hash_bytes(bytes),
                    false,
                    true,
                )),
                None => Ok((
                    BorrowedCompositePart::Resolved(CompositePart::Null),
                    NULL_KEY_HASH,
                    false,
                    true,
                )),
            },
        }
    }

    /// Resolves one dictionary code respecting both code validity and
    /// referenced dictionary-value validity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if lazy front-coded hash resolution fails or
    /// exceeds the query memory pool.
    #[inline]
    fn extract_dict_code(
        dict_id: u32,
        dict_ref: DictTileRef<'a>,
        code_opt: Option<u32>,
        cache: &mut DictGroupCodeCache,
        hasher: &LocalByteHasher,
        #[cfg(test)] forced_composite_hash: Option<u64>,
    ) -> DataFusionResult<(BorrowedCompositePart<'a>, u64, bool, bool)> {
        let Some(code) = code_opt else {
            return Ok((
                BorrowedCompositePart::Resolved(CompositePart::Null),
                NULL_KEY_HASH,
                true,
                false,
            ));
        };
        if !dict_ref.all_values_valid() && !dict_ref.is_value_valid(code as usize) {
            return Ok((
                BorrowedCompositePart::Resolved(CompositePart::Null),
                NULL_KEY_HASH,
                true,
                false,
            ));
        }
        let h = cache.resolve_hash_ref(dict_ref, code, hasher)?;
        #[cfg(test)]
        let h = forced_composite_hash.unwrap_or(h);
        Ok((
            BorrowedCompositePart::Resolved(CompositePart::Bytes(DictCodeRef::new(dict_id, code))),
            h,
            true,
            false,
        ))
    }
}

/// Mutable worker state and output scratch lanes passed to
/// [`extract_composite_group_keys`].
pub(super) struct CompositeExtractState<'a> {
    /// Per-column zero-copy dictionary caches.
    pub(super) caches: &'a mut [DictGroupCodeCache; 2],
    /// Query-scoped worker dictionary registry.
    pub(super) registry: &'a mut DictRegistry,
    /// Lazily initialized worker-local composite identity table id.
    pub(super) composite_dict_id: &'a mut Option<u32>,
    /// Lazily initialized worker-local owned fallback string backing id.
    pub(super) owned_bytes_dict_id: &'a mut Option<u32>,
    /// Worker-local group table.
    pub(super) groups: &'a mut DictWorkerGroupTable,
    /// Reusable left/right front-coded comparison scratch.
    pub(super) cmp_scratch: &'a mut DictComparisonScratch,
    /// Reusable output key lane.
    pub(super) keys: &'a mut Vec<DictCodeRef>,
    /// Reusable output hash lane.
    pub(super) hashes: &'a mut Vec<u64>,
    /// Reusable output group-slot lane.
    pub(super) slots: &'a mut Vec<usize>,
    /// Optional query-local hash override for collision tests.
    #[cfg(test)]
    pub(super) forced_composite_hash: Option<u64>,
    /// Count of composite rows resolved from lazy front-coded fingerprints.
    #[cfg(test)]
    pub(super) front_coded_rows: &'a mut usize,
    /// Count of dictionary component extractions whose hash was overridden.
    #[cfg(test)]
    pub(super) forced_hash_hits: &'a mut usize,
}

/// Extracts and interns `num_rows` ordered two-component composite group keys
/// into `state.groups` and `state.registry`, populating the reusable `keys`,
/// `hashes`, and `slots` lanes. Returns `(dict_rows, fallback_rows)` observed
/// in this tile.
///
/// # Errors
///
/// Returns [`DataFusionError`] on missing columns, unsupported types, or OOM.
pub(super) fn extract_composite_group_keys(
    spec: &FusedDistinctSpec,
    cols: &[Option<TileColumn<'_>>],
    num_rows: usize,
    state: &mut CompositeExtractState<'_>,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<(usize, usize)> {
    state.keys.clear();
    state.hashes.clear();
    state.slots.clear();
    if spec.group_cols.len() != 2 {
        return Err(DataFusionError::Internal(format!(
            "extract_composite_group_keys requires 2 group columns, got {}",
            spec.group_cols.len()
        )));
    }
    let (idx0, ref dt0) = spec.group_cols[0];
    let (idx1, ref dt1) = spec.group_cols[1];
    let col0 = cols.get(idx0).and_then(Option::as_ref).ok_or_else(|| {
        DataFusionError::Internal(format!("missing composite group column {idx0} in tile"))
    })?;
    let col1 = cols.get(idx1).and_then(Option::as_ref).ok_or_else(|| {
        DataFusionError::Internal(format!("missing composite group column {idx1} in tile"))
    })?;
    let bound0 = BoundCompositeCol::bind(col0, dt0, &mut state.caches[0], state.registry, budget)?;
    let bound1 = BoundCompositeCol::bind(col1, dt1, &mut state.caches[1], state.registry, budget)?;

    let comp_id = if let Some(id) = *state.composite_dict_id {
        id
    } else {
        let id = state.registry.register_composite(budget)?;
        *state.composite_dict_id = Some(id);
        id
    };

    let mut dict_rows = 0usize;
    let mut fallback_rows = 0usize;
    #[cfg(test)]
    let has_front_coded = bound0.is_front_coded() || bound1.is_front_coded();
    let mut intern_state = CompositeInternState {
        registry: state.registry,
        composite_dict_id: comp_id,
        owned_bytes_dict_id: state.owned_bytes_dict_id,
        scratch: state.cmp_scratch,
    };
    for r in 0..num_rows {
        let (p0, h0, d0, f0) = bound0.extract_row(
            r,
            &mut state.caches[0],
            hasher,
            #[cfg(test)]
            state.forced_composite_hash,
        )?;
        let (p1, h1, d1, f1) = bound1.extract_row(
            r,
            &mut state.caches[1],
            hasher,
            #[cfg(test)]
            state.forced_composite_hash,
        )?;
        if d0 || d1 {
            dict_rows += 1;
            #[cfg(test)]
            if state.forced_composite_hash.is_some() {
                *state.forced_hash_hits = state.forced_hash_hits.saturating_add(1);
            }
        }
        #[cfg(test)]
        if has_front_coded {
            *state.front_coded_rows = state.front_coded_rows.saturating_add(1);
        }
        if f0 || f1 {
            fallback_rows += 1;
        }
        let gh = composite_group_hash(h0, h1);
        let (key, slot) =
            state
                .groups
                .try_intern_composite([p0, p1], gh, &mut intern_state, budget)?;
        state.keys.push(key);
        state.hashes.push(gh);
        state.slots.push(slot);
    }
    Ok((dict_rows, fallback_rows))
}

/// Extracts `num_rows` zero-copy [`DictCodeRef`] keys and hashes from one
/// concrete dictionary code tile width `C`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or out-of-bounds dictionary codes.
fn extract_dict_ref_codes<C: Copy + Into<u32>>(
    dict_codes: (DictTileRef<'_>, &PrimitiveTile<'_, C>, usize),
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    hasher: &LocalByteHasher,
    scratch: &mut TileScratch,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    let (dict_ref, codes, num_rows) = dict_codes;
    let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, false, budget)?;
    let vals = &codes.values[..num_rows];
    let all_vals_valid = dict_ref.all_values_valid();
    match codes.validity {
        TileValidity::AllValid if all_vals_valid => {
            for &raw in vals {
                let code = raw.into();
                let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                scratch.dict_keys.push(DictCodeRef::new(dict_id, code));
                scratch.hashes.push(gh);
            }
        }
        TileValidity::AllValid => {
            for &raw in vals {
                let code = raw.into();
                if dict_ref.is_value_valid(code as usize) {
                    let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                    scratch.dict_keys.push(DictCodeRef::new(dict_id, code));
                    scratch.hashes.push(gh);
                } else {
                    scratch.dict_keys.push(DictCodeRef::NULL);
                    scratch.hashes.push(NULL_KEY_HASH);
                }
            }
        }
        TileValidity::AllNull => {
            scratch.dict_keys.resize(num_rows, DictCodeRef::NULL);
            scratch.hashes.resize(num_rows, NULL_KEY_HASH);
        }
        TileValidity::Mask(mask) => {
            for (r, &raw) in vals.iter().enumerate() {
                if mask[r] {
                    let code = raw.into();
                    if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                        let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                        scratch.dict_keys.push(DictCodeRef::new(dict_id, code));
                        scratch.hashes.push(gh);
                        continue;
                    }
                }
                scratch.dict_keys.push(DictCodeRef::NULL);
                scratch.hashes.push(NULL_KEY_HASH);
            }
        }
    }
    Ok(())
}

/// Extracts `num_rows` zero-copy [`DictCodeRef`] keys, hashes, and memoized
/// [`DictWorkerGroupTable`] slots from one concrete dictionary code width `C`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or out-of-bounds dictionary codes.
fn extract_dict_ref_codes_with_slots<C: Copy + Into<u32>>(
    dict_codes: (DictTileRef<'_>, &PrimitiveTile<'_, C>, usize),
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    groups: &mut DictWorkerGroupTable,
    hasher: &LocalByteHasher,
    scratch: &mut TileScratch,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    let (dict_ref, codes, num_rows) = dict_codes;
    let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, true, budget)?;
    let vals = &codes.values[..num_rows];
    let all_vals_valid = dict_ref.all_values_valid();
    let mut null_slot: Option<usize> = None;
    let mut push_null = |groups: &mut DictWorkerGroupTable,
                         scratch: &mut TileScratch,
                         budget: &mut IngestBudget<'_>|
     -> DataFusionResult<usize> {
        let slot = if let Some(s) = null_slot {
            s
        } else {
            let s = groups.try_probe_or_insert(
                DictCodeRef::NULL,
                NULL_KEY_HASH,
                dict_registry,
                budget,
            )?;
            null_slot = Some(s);
            s
        };
        scratch.dict_keys.push(DictCodeRef::NULL);
        scratch.hashes.push(NULL_KEY_HASH);
        scratch.slots.push(slot);
        Ok(slot)
    };
    match codes.validity {
        TileValidity::AllNull => {
            let slot = groups.try_probe_or_insert(
                DictCodeRef::NULL,
                NULL_KEY_HASH,
                dict_registry,
                budget,
            )?;
            scratch.dict_keys.resize(num_rows, DictCodeRef::NULL);
            scratch.hashes.resize(num_rows, NULL_KEY_HASH);
            scratch.slots.resize(num_rows, slot);
        }
        TileValidity::AllValid if all_vals_valid => {
            for &raw in vals {
                let gk = DictCodeRef::new(dict_id, raw.into());
                let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                    dict_ref,
                    gk,
                    groups,
                    dict_registry,
                    hasher,
                    budget,
                )?;
                scratch.dict_keys.push(gk);
                scratch.hashes.push(gh);
                scratch.slots.push(slot);
            }
        }
        TileValidity::AllValid | TileValidity::Mask(_) => {
            for (r, &raw) in vals.iter().enumerate() {
                let valid_code = match codes.validity {
                    TileValidity::AllValid => true,
                    TileValidity::Mask(mask) => mask[r],
                    TileValidity::AllNull => false,
                };
                let code = raw.into();
                if valid_code && (all_vals_valid || dict_ref.is_value_valid(code as usize)) {
                    let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                        dict_ref,
                        DictCodeRef::new(dict_id, code),
                        groups,
                        dict_registry,
                        hasher,
                        budget,
                    )?;
                    scratch.dict_keys.push(gk);
                    scratch.hashes.push(gh);
                    scratch.slots.push(slot);
                } else {
                    push_null(groups, scratch, budget)?;
                }
            }
        }
    }
    Ok(())
}

/// Pushes a contiguous primitive distinct slice for `DictCodeRef` group keys
/// into `stream`, returning the number of value hashes computed.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
#[inline]
fn push_dict_grouped_contiguous_prim<V: DistinctValue + Eq>(
    stream: &mut DictDistinctWorkerStream<V>,
    vals: &[V],
    hash_val: impl Fn(V) -> u64,
    scratch: &mut TileScratch,
    stores: (&ByteArena, &DictRegistry),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (arena, dicts) = stores;
    if !scratch.any_distinct.is_empty() {
        scratch.any_distinct.fill(true);
    }
    let mut stage = DictDistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev: Option<(DictCodeRef, V)> = None;
    let mut last_pushed: Option<(DictCodeRef, V)> = None;
    let mut total_val_hashes = 0usize;
    for (r, &val) in vals.iter().enumerate() {
        let gk = scratch.dict_keys[r];
        if prev == Some((gk, val)) {
            continue;
        }
        let is_first = prev.is_none();
        prev = Some((gk, val));
        let vh = hash_val(val);
        total_val_hashes = total_val_hashes.saturating_add(1);
        if is_first {
            stage.try_push(
                (gk, scratch.hashes[r]),
                (val, vh),
                arena,
                dicts,
                stream,
                budget,
            )?;
        } else {
            stage.try_push_skip_last(
                (gk, scratch.hashes[r]),
                (val, vh),
                arena,
                dicts,
                stream,
                budget,
            )?;
        }
        last_pushed = Some((gk, val));
    }
    stage.set_staged_last(last_pushed);
    stage.try_flush(stream, budget)?;
    Ok(total_val_hashes)
}

/// Pushes a nullable primitive distinct column for `DictCodeRef` group keys into
/// `stream`, registering group presence for SQL `NULL` values when needed.
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure or OOM.
#[inline]
fn push_dict_grouped_nullable_prim<V: DistinctValue + Eq>(
    stream: &mut DictDistinctWorkerStream<V>,
    extract_hash: (
        impl Fn(usize) -> DataFusionResult<Option<V>>,
        impl Fn(V) -> u64,
    ),
    scratch: &mut TileScratch,
    mut null_groups: Option<&mut DictWorkerGroupTable>,
    stores: (&ByteArena, &DictRegistry),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (extract, hash_val) = extract_hash;
    let (arena, dicts) = stores;
    let num_rows = scratch.hashes.len();
    let has_multi_mask = !scratch.any_distinct.is_empty();
    let mut stage = DictDistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev: Option<(DictCodeRef, V)> = None;
    let mut total_val_hashes = 0usize;
    for r in 0..num_rows {
        if let Some(val) = extract(r)? {
            if has_multi_mask {
                scratch.any_distinct[r] = true;
            }
            let gk = scratch.dict_keys[r];
            if prev == Some((gk, val)) {
                continue;
            }
            prev = Some((gk, val));
            let vh = hash_val(val);
            total_val_hashes = total_val_hashes.saturating_add(1);
            stage.try_push(
                (gk, scratch.hashes[r]),
                (val, vh),
                arena,
                dicts,
                stream,
                budget,
            )?;
        } else if let Some(groups) = null_groups.as_deref_mut() {
            let _ = groups.try_probe_or_insert(
                scratch.dict_keys[r],
                scratch.hashes[r],
                dicts,
                budget,
            )?;
        }
    }
    stage.try_flush(stream, budget)?;
    Ok(total_val_hashes)
}

/// Pushes a [`RetainedFlatDict`]-encoded byte distinct column for `DictCodeRef`
/// group keys into `stream`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or out-of-bounds dictionary codes.
fn push_dict_grouped_bytes_codes<C: Copy + Into<u32>>(
    stream: &mut DictDistinctWorkerStream<ArenaStr>,
    dict_codes: (&RetainedFlatDict, &PrimitiveTile<'_, C>),
    interner: &mut BytesInterner<'_>,
    scratch: &mut TileScratch,
    mut null_groups: Option<&mut DictWorkerGroupTable>,
    stores: (&mut ByteArena, &DictRegistry),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    let (dict, codes) = dict_codes;
    let (arena, dicts) = stores;
    let num_rows = scratch.hashes.len();
    let has_multi_mask = !scratch.any_distinct.is_empty();
    interner.dict_cache.try_bind(dict, budget)?;
    let flat = dict.flat();
    let entry_hashes = dict.entry_hashes();
    let code_vals = &codes.values[..num_rows];
    let mut stage = DictDistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev_pair: Option<(DictCodeRef, u32)> = None;
    for (r, &raw_code) in code_vals.iter().enumerate() {
        if tile_validity_is_valid(codes.validity, r) {
            if has_multi_mask {
                scratch.any_distinct[r] = true;
            }
            let gk = scratch.dict_keys[r];
            let d_code = raw_code.into();
            if prev_pair == Some((gk, d_code)) {
                continue;
            }
            prev_pair = Some((gk, d_code));
            let interned = interner.dict_cache.resolve_or_intern(
                flat,
                entry_hashes,
                d_code,
                arena,
                interner.hasher,
                budget,
            )?;
            stage.try_push(
                (gk, scratch.hashes[r]),
                (interned, interned.hash),
                arena,
                dicts,
                stream,
                budget,
            )?;
        } else if let Some(groups) = null_groups.as_deref_mut() {
            let _ = groups.try_probe_or_insert(
                scratch.dict_keys[r],
                scratch.hashes[r],
                dicts,
                budget,
            )?;
        }
    }
    stage.try_flush(stream, budget)
}

/// Pushes a string/binary distinct column for `DictCodeRef` group keys into
/// `stream` (flat-dictionary fast path or fallback interner).
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure, out-of-bounds codes, or OOM.
fn ingest_dict_grouped_bytes_stream(
    stream: &mut DictDistinctWorkerStream<ArenaStr>,
    col: &TileColumn<'_>,
    interner: &mut BytesInterner<'_>,
    scratch: &mut TileScratch,
    mut null_groups: Option<&mut DictWorkerGroupTable>,
    stores: (&mut ByteArena, &DictRegistry),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    if let Some((dict, code_tile)) = col.as_flat_dict_tile() {
        return match code_tile {
            DictCodeTile::U32(codes) => push_dict_grouped_bytes_codes(
                stream,
                (dict, codes),
                interner,
                scratch,
                null_groups,
                stores,
                budget,
            ),
            DictCodeTile::U16(codes) => push_dict_grouped_bytes_codes(
                stream,
                (dict, codes),
                interner,
                scratch,
                null_groups,
                stores,
                budget,
            ),
            DictCodeTile::U8(codes) => push_dict_grouped_bytes_codes(
                stream,
                (dict, codes),
                interner,
                scratch,
                null_groups,
                stores,
                budget,
            ),
        };
    }
    let (arena, dicts) = stores;
    let num_rows = scratch.hashes.len();
    let has_multi_mask = !scratch.any_distinct.is_empty();
    let mut stage = DictDistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev_pair: Option<(DictCodeRef, ArenaStr)> = None;
    for r in 0..num_rows {
        if let Some(bytes) = col.extract_bytes(r)? {
            if has_multi_mask {
                scratch.any_distinct[r] = true;
            }
            let gk = scratch.dict_keys[r];
            if let Some((pk, pv)) = prev_pair
                && pk == gk
                && arena.as_bytes(pv) == bytes
            {
                continue;
            }
            let interned =
                interner
                    .str_interner
                    .try_intern(bytes, arena, interner.hasher, budget)?;
            prev_pair = Some((gk, interned));
            stage.try_push(
                (gk, scratch.hashes[r]),
                (interned, interned.hash),
                arena,
                dicts,
                stream,
                budget,
            )?;
        } else if let Some(groups) = null_groups.as_deref_mut() {
            let _ = groups.try_probe_or_insert(
                scratch.dict_keys[r],
                scratch.hashes[r],
                dicts,
                budget,
            )?;
        }
    }
    stage.try_flush(stream, budget)
}

/// Pushes one typed `DictCodeRef` distinct stream column `col` into `stream`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, missing column, or unsupported types.
fn ingest_one_dict_grouped_stream(
    stream: &mut TypedDictDistinctStream,
    col: &TileColumn<'_>,
    interner: &mut BytesInterner<'_>,
    scratch: &mut TileScratch,
    null_groups: Option<&mut DictWorkerGroupTable>,
    stores: (&mut ByteArena, &DictRegistry),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let num_rows = scratch.hashes.len();
    let (arena, dicts) = stores;
    match stream {
        TypedDictDistinctStream::I32(stream) => {
            let hash_i32 = |v: i32| mix_u64(u64::from(v.cast_unsigned()));
            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                push_dict_grouped_contiguous_prim(
                    stream,
                    vals,
                    hash_i32,
                    scratch,
                    (arena, dicts),
                    budget,
                )
            } else {
                push_dict_grouped_nullable_prim(
                    stream,
                    (|r| col.extract_i32(r), hash_i32),
                    scratch,
                    null_groups,
                    (arena, dicts),
                    budget,
                )
            }
        }
        TypedDictDistinctStream::I64(stream) => {
            let hash_i64 = |v: i64| mix_u64(v.cast_unsigned());
            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                push_dict_grouped_contiguous_prim(
                    stream,
                    vals,
                    hash_i64,
                    scratch,
                    (arena, dicts),
                    budget,
                )
            } else {
                push_dict_grouped_nullable_prim(
                    stream,
                    (|r| col.extract_i64(r), hash_i64),
                    scratch,
                    null_groups,
                    (arena, dicts),
                    budget,
                )
            }
        }
        TypedDictDistinctStream::U64(stream) => {
            if let Some(vals) = col.as_contiguous_u64_slice(num_rows) {
                push_dict_grouped_contiguous_prim(
                    stream,
                    vals,
                    mix_u64,
                    scratch,
                    (arena, dicts),
                    budget,
                )
            } else {
                push_dict_grouped_nullable_prim(
                    stream,
                    (|r| col.extract_u64(r), mix_u64),
                    scratch,
                    null_groups,
                    (arena, dicts),
                    budget,
                )
            }
        }
        TypedDictDistinctStream::Bytes(stream) => {
            ingest_dict_grouped_bytes_stream(
                stream,
                col,
                interner,
                scratch,
                null_groups,
                (arena, dicts),
                budget,
            )?;
            Ok(0)
        }
    }
}

/// Pushes an all-valid flat-dictionary group code slice paired with a
/// contiguous primitive distinct slice into `stream` (`FusedGroupKey` mode).
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM or out-of-bounds dictionary codes.
#[inline]
fn run_flat_dict_all_valid_prim<C, D, V>(
    dict_codes: (&RetainedFlatDict, &[C]),
    d_slice_conv: (&[D], impl Fn(D) -> V, impl Fn(V) -> u64),
    dict_cache: &mut DictCodeCache,
    stream: &mut DistinctWorkerStream<FusedGroupKey, V>,
    arena_hasher: (&mut ByteArena, &LocalByteHasher),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize>
where
    C: Copy + Into<u32>,
    D: Copy,
    V: DistinctValue + Eq,
{
    let (dict, code_vals) = dict_codes;
    let (vals, d_conv, hash_d) = d_slice_conv;
    let (arena, hasher) = arena_hasher;
    let flat = dict.flat();
    let entry_hashes = dict.entry_hashes();
    let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut prev: Option<(u32, V)> = None;
    let mut last_pushed: Option<(FusedGroupKey, V)> = None;
    let mut tile_hashes = 0usize;
    for (&raw_code, &raw_val) in code_vals.iter().zip(vals.iter()) {
        let code = raw_code.into();
        let val = d_conv(raw_val);
        if prev == Some((code, val)) {
            #[cfg(test)]
            {
                dict_cache.dedup_skips = dict_cache.dedup_skips.saturating_add(1);
            }
            continue;
        }
        let is_first = prev.is_none();
        prev = Some((code, val));
        let interned =
            dict_cache.resolve_or_intern(flat, entry_hashes, code, arena, hasher, budget)?;
        let gk = FusedGroupKey::Str(Some(interned));
        let vh = hash_d(val);
        tile_hashes = tile_hashes.saturating_add(1);
        if is_first {
            stage.try_push((gk, interned.hash), (val, vh), arena, stream, budget)?;
        } else {
            stage.try_push_skip_last((gk, interned.hash), (val, vh), arena, stream, budget)?;
        }
        last_pushed = Some((gk, val));
    }
    stage.set_staged_last(last_pushed);
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Pushes nullable flat-dictionary group codes paired with a nullable primitive
/// distinct column into `stream` (`FusedGroupKey` mode).
///
/// # Errors
///
/// Returns [`DataFusionError`] on extraction failure, out-of-bounds codes, or OOM.
#[inline]
fn run_flat_dict_nullable_prim<C, V>(
    dict_codes: (&RetainedFlatDict, &PrimitiveTile<'_, C>, usize),
    extract_hash: (
        impl Fn(usize) -> DataFusionResult<Option<V>>,
        impl Fn(V) -> u64,
    ),
    dict_cache: &mut DictCodeCache,
    groups: &mut WorkerGroupTable<FusedGroupKey>,
    stream: &mut DistinctWorkerStream<FusedGroupKey, V>,
    arena_hasher: (&mut ByteArena, &LocalByteHasher),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize>
where
    C: Copy + Into<u32>,
    V: DistinctValue + Eq,
{
    let (dict, codes, num_rows) = dict_codes;
    let (extract_d, hash_d) = extract_hash;
    let (arena, hasher) = arena_hasher;
    let flat = dict.flat();
    let entry_hashes = dict.entry_hashes();
    let code_vals = &codes.values[..num_rows];
    let mut stage = DistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
    let mut tile_hashes = 0usize;
    for (r, &raw_code) in code_vals.iter().enumerate() {
        let (gk, gh) = if tile_validity_is_valid(codes.validity, r) {
            let interned = dict_cache.resolve_or_intern(
                flat,
                entry_hashes,
                raw_code.into(),
                arena,
                hasher,
                budget,
            )?;
            (FusedGroupKey::Str(Some(interned)), interned.hash)
        } else {
            (FusedGroupKey::Str(None), NULL_KEY_HASH)
        };
        if let Some(val) = extract_d(r)? {
            let vh = hash_d(val);
            tile_hashes = tile_hashes.saturating_add(1);
            stage.try_push((gk, gh), (val, vh), arena, stream, budget)?;
        } else {
            let _ = groups.try_probe_or_insert(gk, gh, arena, budget)?;
        }
    }
    stage.try_flush(stream, budget)?;
    Ok(tile_hashes)
}

/// Dispatches fused flat-dictionary-grouped single-primitive-distinct ingestion
/// for one concrete dictionary code width `C`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, out-of-bounds codes, or unsupported types.
fn run_flat_dict_single_prim_codes<C: Copy + Into<u32>>(
    dict_cols: (
        &RetainedFlatDict,
        &PrimitiveTile<'_, C>,
        &TileColumn<'_>,
        usize,
    ),
    dict_cache: &mut DictCodeCache,
    groups: &mut WorkerGroupTable<FusedGroupKey>,
    stream: &mut TypedDistinctStream<FusedGroupKey>,
    arena_hasher: (&mut ByteArena, &LocalByteHasher),
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    let (dict, codes, d_col, num_rows) = dict_cols;
    dict_cache.try_bind(dict, budget)?;
    let code_vals = &codes.values[..num_rows];
    let all_valid_codes = matches!(codes.validity, TileValidity::AllValid);
    match stream {
        TypedDistinctStream::I64(s) => {
            let hash_i64 = |v: i64| mix_u64(v.cast_unsigned());
            if all_valid_codes {
                if let Some(vals) = d_col.as_contiguous_i64_slice(num_rows) {
                    return run_flat_dict_all_valid_prim(
                        (dict, code_vals),
                        (vals, |v| v, hash_i64),
                        dict_cache,
                        s,
                        arena_hasher,
                        budget,
                    );
                }
                if let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                    return run_flat_dict_all_valid_prim(
                        (dict, code_vals),
                        (vals, i64::from, hash_i64),
                        dict_cache,
                        s,
                        arena_hasher,
                        budget,
                    );
                }
            }
            run_flat_dict_nullable_prim(
                (dict, codes, num_rows),
                (|r| d_col.extract_i64(r), hash_i64),
                dict_cache,
                groups,
                s,
                arena_hasher,
                budget,
            )
        }
        TypedDistinctStream::I32(s) => {
            let hash_i32 = |v: i32| mix_u64(u64::from(v.cast_unsigned()));
            if all_valid_codes && let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                return run_flat_dict_all_valid_prim(
                    (dict, code_vals),
                    (vals, |v| v, hash_i32),
                    dict_cache,
                    s,
                    arena_hasher,
                    budget,
                );
            }
            run_flat_dict_nullable_prim(
                (dict, codes, num_rows),
                (|r| d_col.extract_i32(r), hash_i32),
                dict_cache,
                groups,
                s,
                arena_hasher,
                budget,
            )
        }
        TypedDistinctStream::U64(s) => run_flat_dict_nullable_prim(
            (dict, codes, num_rows),
            (|r| d_col.extract_u64(r), mix_u64),
            dict_cache,
            groups,
            s,
            arena_hasher,
            budget,
        ),
        TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
            "ingest_dict_grouped_single_prim_distinct called for Bytes distinct stream".to_owned(),
        )),
    }
}

impl FusedDistinctAggregator {
    /// Extracts `num_rows` zero-copy [`DictCodeRef`] group keys and hashes from
    /// a dictionary-encoded tile column into [`Self::scratch`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on non-dictionary columns or
    /// out-of-bounds codes, or [`DataFusionError::ResourcesExhausted`] on OOM.
    pub(super) fn extract_tile_dict_ref_keys(
        &mut self,
        col: &TileColumn<'_>,
        num_rows: usize,
        accounted: &mut usize,
    ) -> DataFusionResult<()> {
        self.scratch.dict_keys.clear();
        self.scratch.hashes.clear();
        let Some((dict_ref, code_tile)) = col.as_dict_tile() else {
            return Err(DataFusionError::Internal(
                "extract_tile_dict_ref_keys called on non-dictionary column".to_owned(),
            ));
        };
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        match code_tile {
            DictCodeTile::U32(codes) => extract_dict_ref_codes(
                (dict_ref, codes, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                &self.caches.hasher,
                &mut self.scratch,
                &mut budget,
            )?,
            DictCodeTile::U16(codes) => extract_dict_ref_codes(
                (dict_ref, codes, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                &self.caches.hasher,
                &mut self.scratch,
                &mut budget,
            )?,
            DictCodeTile::U8(codes) => extract_dict_ref_codes(
                (dict_ref, codes, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                &self.caches.hasher,
                &mut self.scratch,
                &mut budget,
            )?,
        }
        *accounted = budget.accounted;
        Ok(())
    }

    /// Extracts `num_rows` zero-copy [`DictCodeRef`] group keys, hashes, and
    /// memoized [`DictWorkerGroupTable`] slots for tiles with ordinary riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on non-dictionary columns or
    /// out-of-bounds codes, or [`DataFusionError::ResourcesExhausted`] on OOM.
    pub(super) fn extract_tile_dict_ref_keys_with_slots(
        &mut self,
        col: &TileColumn<'_>,
        num_rows: usize,
        accounted: &mut usize,
    ) -> DataFusionResult<()> {
        self.scratch.dict_keys.clear();
        self.scratch.hashes.clear();
        self.scratch.slots.clear();
        let Some((dict_ref, code_tile)) = col.as_dict_tile() else {
            return Err(DataFusionError::Internal(
                "extract_tile_dict_ref_keys_with_slots called on non-dictionary column".to_owned(),
            ));
        };
        let DistinctStreamSet::GroupedDict { groups, .. } = &mut self.stream_set else {
            return Err(DataFusionError::Internal(
                "extract_tile_dict_ref_keys_with_slots requires GroupedDict stream set".to_owned(),
            ));
        };
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        match code_tile {
            DictCodeTile::U32(codes) => extract_dict_ref_codes_with_slots(
                (dict_ref, codes, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                groups,
                &self.caches.hasher,
                &mut self.scratch,
                &mut budget,
            )?,
            DictCodeTile::U16(codes) => extract_dict_ref_codes_with_slots(
                (dict_ref, codes, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                groups,
                &self.caches.hasher,
                &mut self.scratch,
                &mut budget,
            )?,
            DictCodeTile::U8(codes) => extract_dict_ref_codes_with_slots(
                (dict_ref, codes, num_rows),
                &mut self.caches.dict_group_cache,
                &mut self.dict_registry,
                groups,
                &self.caches.hasher,
                &mut self.scratch,
                &mut budget,
            )?,
        }
        *accounted = budget.accounted;
        Ok(())
    }

    /// Folds riders and pushes distinct pairs for a `num_rows` tile with
    /// pre-extracted [`DictCodeRef`] group keys and hashes in [`Self::scratch`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, missing columns, or unsupported types.
    pub(super) fn ingest_dict_grouped_tile_for_keys(
        &mut self,
        cols: &[Option<TileColumn<'_>>],
        num_rows: usize,
        slots_prepopulated: bool,
        accounted: &mut usize,
    ) -> DataFusionResult<usize> {
        let DistinctStreamSet::GroupedDict { groups, streams } = &mut self.stream_set else {
            return Err(DataFusionError::Internal(
                "ingest_dict_grouped_tile_for_keys requires GroupedDict stream set".to_owned(),
            ));
        };
        if !self.spec.riders.is_empty() {
            debug_assert!(slots_prepopulated);
            groups.update_riders_tile(
                &self.spec.riders,
                cols,
                &self.scratch.slots[..num_rows],
                num_rows,
            )?;
        }
        let needs_presence = self.spec.riders.is_empty() && !slots_prepopulated;
        let multi_distinct = self.spec.distincts.len() > 1;
        self.scratch.any_distinct.clear();
        if needs_presence && multi_distinct {
            self.scratch.any_distinct.resize(num_rows, false);
        }

        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        let track_single_null = needs_presence && !multi_distinct;
        let mut total_val_hashes = 0usize;
        for (d_idx, d_spec) in self.spec.distincts.iter().enumerate() {
            let col = cols
                .get(d_spec.col_idx)
                .and_then(Option::as_ref)
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "missing distinct column {} in fused distinct tile",
                        d_spec.col_idx
                    ))
                })?;
            let mut interner = self.caches.bytes_interner(d_idx);
            let added = ingest_one_dict_grouped_stream(
                &mut streams[d_idx],
                col,
                &mut interner,
                &mut self.scratch,
                track_single_null.then_some(&mut *groups),
                (&mut self.arena, &self.dict_registry),
                &mut budget,
            )?;
            total_val_hashes = total_val_hashes.saturating_add(added);
        }
        if needs_presence && multi_distinct {
            for r in 0..num_rows {
                if !self.scratch.any_distinct[r] {
                    let _ = groups.try_probe_or_insert(
                        self.scratch.dict_keys[r],
                        self.scratch.hashes[r],
                        &self.dict_registry,
                        &mut budget,
                    )?;
                }
            }
        }
        *accounted = budget.accounted;
        Ok(total_val_hashes)
    }

    /// Fused ingestion for a dictionary-encoded string group column paired with
    /// a single primitive `COUNT(DISTINCT)` column (`I32`, `I64`, or `U64`) and
    /// no ordinary riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
    /// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
    /// [`DataFusionError::Execution`] for unsupported column types.
    pub(super) fn ingest_dict_grouped_single_prim_distinct(
        &mut self,
        g_col: &TileColumn<'_>,
        d_col: &TileColumn<'_>,
        num_rows: usize,
        accounted: &mut usize,
    ) -> DataFusionResult<usize> {
        let Some((dict, code_tile)) = g_col.as_flat_dict_tile() else {
            return Err(DataFusionError::Internal(
                "ingest_dict_grouped_single_prim_distinct called on non-dictionary group column"
                    .to_owned(),
            ));
        };
        let DistinctStreamSet::Grouped { groups, streams } = &mut self.stream_set else {
            return Err(DataFusionError::Internal(
                "ingest_dict_grouped_single_prim_distinct requires Grouped stream set".to_owned(),
            ));
        };
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, *accounted);
        let hashes = match code_tile {
            DictCodeTile::U32(codes) => run_flat_dict_single_prim_codes(
                (dict, codes, d_col, num_rows),
                &mut self.caches.group_dict_cache,
                groups,
                &mut streams[0],
                (&mut self.arena, &self.caches.hasher),
                &mut budget,
            )?,
            DictCodeTile::U16(codes) => run_flat_dict_single_prim_codes(
                (dict, codes, d_col, num_rows),
                &mut self.caches.group_dict_cache,
                groups,
                &mut streams[0],
                (&mut self.arena, &self.caches.hasher),
                &mut budget,
            )?,
            DictCodeTile::U8(codes) => run_flat_dict_single_prim_codes(
                (dict, codes, d_col, num_rows),
                &mut self.caches.group_dict_cache,
                groups,
                &mut streams[0],
                (&mut self.arena, &self.caches.hasher),
                &mut budget,
            )?,
        };
        *accounted = budget.accounted;
        Ok(hashes)
    }
}
