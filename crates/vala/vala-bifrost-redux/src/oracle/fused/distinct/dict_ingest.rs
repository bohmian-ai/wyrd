use super::{
    ArenaStr, BorrowedCompositePart, BoundedStringInterner, ByteArena, CompositeInternState,
    CompositePart, DataFusionError, DataFusionResult, DataType, DictCodeCache, DictCodeRef,
    DictComparisonScratch, DictDistinctSwwcStage, DictGroupCodeCache, DictRegistry, DictTileRef,
    DictWorkerGroupTable, DistinctSwwcStage, FusedDistinctSpec, FusedGroupKey, IngestBudget,
    LocalByteHasher, NULL_KEY_HASH, PrimitiveTile, TileColumn, TileValidity,
    TypedDictDistinctStream, TypedDistinctStream, WorkerGroupTable, composite_group_hash, mix_u64,
    tile_validity_is_valid,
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
            _ => match col {
                TileColumn::DictFlatU32 { dict, codes } => {
                    let dict_ref = DictTileRef::Flat(dict);
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU32 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictFlatU16 { dict, codes } => {
                    let dict_ref = DictTileRef::Flat(dict);
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU16 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictFlatU8 { dict, codes } => {
                    let dict_ref = DictTileRef::Flat(dict);
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU8 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictVarBinViewU32 {
                    dict,
                    validity,
                    entry_hashes,
                    codes,
                } => {
                    let dict_ref = DictTileRef::VarBinView {
                        dict,
                        validity,
                        entry_hashes: *entry_hashes,
                    };
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU32 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictVarBinViewU16 {
                    dict,
                    validity,
                    entry_hashes,
                    codes,
                } => {
                    let dict_ref = DictTileRef::VarBinView {
                        dict,
                        validity,
                        entry_hashes: *entry_hashes,
                    };
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU16 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictVarBinViewU8 {
                    dict,
                    validity,
                    entry_hashes,
                    codes,
                } => {
                    let dict_ref = DictTileRef::VarBinView {
                        dict,
                        validity,
                        entry_hashes: *entry_hashes,
                    };
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU8 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictFrontCodedU32 { dict, codes } => {
                    let dict_ref = DictTileRef::FrontCoded(dict);
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU32 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictFrontCodedU16 { dict, codes } => {
                    let dict_ref = DictTileRef::FrontCoded(dict);
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU16 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                TileColumn::DictFrontCodedU8 { dict, codes } => {
                    let dict_ref = DictTileRef::FrontCoded(dict);
                    let dict_id = cache.try_bind_ref(dict_ref, registry, false, budget)?;
                    Ok(Self::DictU8 {
                        dict_id,
                        dict_ref,
                        codes,
                    })
                }
                _ => Ok(Self::FallbackBytes(col)),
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

/// Extracts `num_rows` zero-copy [`DictCodeRef`] group keys and hashes from a
/// dictionary-encoded tile column.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on non-dictionary columns or
/// out-of-bounds codes, or [`DataFusionError::ResourcesExhausted`] on OOM.
#[expect(
    clippy::too_many_arguments,
    reason = "internal tile extraction helper passing column, row count, dict cache, registry, hasher, output buffers, and budget"
)]
pub(super) fn extract_tile_dict_ref_keys(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<DictCodeRef>,
    hashes_out: &mut Vec<u64>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    keys_out.clear();
    hashes_out.clear();
    macro_rules! extract_refs {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, false, budget)?;
            let vals = &$codes.values[..num_rows];
            let all_vals_valid = dict_ref.all_values_valid();
            match $codes.validity {
                TileValidity::AllValid if all_vals_valid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                        keys_out.push(DictCodeRef::new(dict_id, code));
                        hashes_out.push(gh);
                    }
                }
                TileValidity::AllValid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        if dict_ref.is_value_valid(code as usize) {
                            let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                            keys_out.push(DictCodeRef::new(dict_id, code));
                            hashes_out.push(gh);
                        } else {
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
                TileValidity::AllNull => {
                    keys_out.resize(num_rows, DictCodeRef::NULL);
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                }
                TileValidity::Mask(mask) => {
                    for r in 0..num_rows {
                        if mask[r] {
                            let code = u32::from(vals[r]);
                            if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                let gh = dict_cache.resolve_hash_ref(dict_ref, code, hasher)?;
                                keys_out.push(DictCodeRef::new(dict_id, code));
                                hashes_out.push(gh);
                            } else {
                                keys_out.push(DictCodeRef::NULL);
                                hashes_out.push(NULL_KEY_HASH);
                            }
                        } else {
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                        }
                    }
                }
            }
            Ok(())
        }};
    }
    match col {
        TileColumn::DictFlatU32 { dict, codes } => extract_refs!(DictTileRef::Flat(dict), codes),
        TileColumn::DictFlatU16 { dict, codes } => extract_refs!(DictTileRef::Flat(dict), codes),
        TileColumn::DictFlatU8 { dict, codes } => extract_refs!(DictTileRef::Flat(dict), codes),
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => Err(DataFusionError::Internal(
            "extract_tile_dict_ref_keys called on non-dictionary column".to_owned(),
        )),
    }
}

/// Extracts `num_rows` zero-copy [`DictCodeRef`] group keys, hashes, and
/// memoized [`DictWorkerGroupTable`] slots for tiles with ordinary riders.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on non-dictionary columns or
/// out-of-bounds codes, or [`DataFusionError::ResourcesExhausted`] on OOM.
#[expect(
    clippy::too_many_arguments,
    reason = "internal fused dict key+slot helper passing column, dict cache, registry, group table, hasher, output buffers, and budget"
)]
pub(super) fn extract_tile_dict_ref_keys_with_slots(
    col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictGroupCodeCache,
    dict_registry: &mut DictRegistry,
    groups: &mut DictWorkerGroupTable,
    hasher: &LocalByteHasher,
    keys_out: &mut Vec<DictCodeRef>,
    hashes_out: &mut Vec<u64>,
    slots_out: &mut Vec<usize>,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<()> {
    keys_out.clear();
    hashes_out.clear();
    slots_out.clear();
    macro_rules! extract_refs_with_slots {
        ($dict_ref:expr, $codes:expr) => {{
            let dict_ref: DictTileRef<'_> = $dict_ref;
            let dict_id = dict_cache.try_bind_ref(dict_ref, dict_registry, true, budget)?;
            let vals = &$codes.values[..num_rows];
            let all_vals_valid = dict_ref.all_values_valid();
            let mut null_slot: Option<usize> = None;
            let mut resolve_null_slot = |groups: &mut DictWorkerGroupTable,
                                         budget: &mut IngestBudget<'_>|
             -> DataFusionResult<usize> {
                match null_slot {
                    Some(s) => Ok(s),
                    None => {
                        let s = groups.try_probe_or_insert(
                            DictCodeRef::NULL,
                            NULL_KEY_HASH,
                            dict_registry,
                            budget,
                        )?;
                        null_slot = Some(s);
                        Ok(s)
                    }
                }
            };
            match $codes.validity {
                TileValidity::AllValid if all_vals_valid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                            dict_ref,
                            dict_id,
                            code,
                            groups,
                            dict_registry,
                            hasher,
                            budget,
                        )?;
                        keys_out.push(gk);
                        hashes_out.push(gh);
                        slots_out.push(slot);
                    }
                }
                TileValidity::AllValid => {
                    for &raw in vals {
                        let code = u32::from(raw);
                        if dict_ref.is_value_valid(code as usize) {
                            let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                                dict_ref,
                                dict_id,
                                code,
                                groups,
                                dict_registry,
                                hasher,
                                budget,
                            )?;
                            keys_out.push(gk);
                            hashes_out.push(gh);
                            slots_out.push(slot);
                        } else {
                            let slot = resolve_null_slot(groups, budget)?;
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                            slots_out.push(slot);
                        }
                    }
                }
                TileValidity::AllNull => {
                    let slot = resolve_null_slot(groups, budget)?;
                    keys_out.resize(num_rows, DictCodeRef::NULL);
                    hashes_out.resize(num_rows, NULL_KEY_HASH);
                    slots_out.resize(num_rows, slot);
                }
                TileValidity::Mask(mask) => {
                    for r in 0..num_rows {
                        if mask[r] {
                            let code = u32::from(vals[r]);
                            if all_vals_valid || dict_ref.is_value_valid(code as usize) {
                                let (gk, gh, slot) = dict_cache.resolve_with_slot_ref(
                                    dict_ref,
                                    dict_id,
                                    code,
                                    groups,
                                    dict_registry,
                                    hasher,
                                    budget,
                                )?;
                                keys_out.push(gk);
                                hashes_out.push(gh);
                                slots_out.push(slot);
                            } else {
                                let slot = resolve_null_slot(groups, budget)?;
                                keys_out.push(DictCodeRef::NULL);
                                hashes_out.push(NULL_KEY_HASH);
                                slots_out.push(slot);
                            }
                        } else {
                            let slot = resolve_null_slot(groups, budget)?;
                            keys_out.push(DictCodeRef::NULL);
                            hashes_out.push(NULL_KEY_HASH);
                            slots_out.push(slot);
                        }
                    }
                }
            }
            Ok(())
        }};
    }
    match col {
        TileColumn::DictFlatU32 { dict, codes } => {
            extract_refs_with_slots!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU16 { dict, codes } => {
            extract_refs_with_slots!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictFlatU8 { dict, codes } => {
            extract_refs_with_slots!(DictTileRef::Flat(dict), codes)
        }
        TileColumn::DictVarBinViewU32 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs_with_slots!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU16 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs_with_slots!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        TileColumn::DictVarBinViewU8 {
            dict,
            validity,
            entry_hashes,
            codes,
        } => extract_refs_with_slots!(
            DictTileRef::VarBinView {
                dict,
                validity,
                entry_hashes: *entry_hashes,
            },
            codes
        ),
        _ => Err(DataFusionError::Internal(
            "extract_tile_dict_ref_keys_with_slots called on non-dictionary column".to_owned(),
        )),
    }
}

/// Folds riders and pushes distinct pairs for a `num_rows` tile with
/// pre-extracted [`DictCodeRef`] group keys and hashes.
///
/// # Errors
///
/// Returns [`DataFusionError`] on OOM, missing columns, or unsupported types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal grouped tile ingest helper passing spec, columns, extracted dict keys/hashes/slots, group table, distinct streams, caches, arena, dicts, hasher, and budget"
)]
pub(super) fn ingest_dict_grouped_tile_for_keys(
    spec: &FusedDistinctSpec,
    cols: &[Option<TileColumn<'_>>],
    num_rows: usize,
    row_keys: &[DictCodeRef],
    row_hashes: &[u64],
    row_slots: &mut [usize],
    slots_prepopulated: bool,
    row_any_distinct: &mut Vec<bool>,
    groups: &mut DictWorkerGroupTable,
    streams: &mut [TypedDictDistinctStream],
    distinct_dict_caches: &mut [DictCodeCache],
    str_interner: &mut BoundedStringInterner,
    arena: &mut ByteArena,
    dicts: &DictRegistry,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    if !spec.riders.is_empty() {
        debug_assert!(slots_prepopulated);
        groups.update_riders_tile(&spec.riders, cols, &row_slots[..num_rows], num_rows)?;
    }

    let needs_presence = spec.riders.is_empty() && !slots_prepopulated;
    let multi_distinct = spec.distincts.len() > 1;
    if needs_presence && multi_distinct {
        row_any_distinct.clear();
        row_any_distinct.resize(num_rows, false);
    }

    let mut total_val_hashes = 0usize;
    for (d_idx, d_spec) in spec.distincts.iter().enumerate() {
        let col = cols
            .get(d_spec.col_idx)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing distinct column {} in fused distinct tile",
                    d_spec.col_idx
                ))
            })?;
        macro_rules! push_dict_prim_stream {
            ($stream:expr, $slice_fn:ident, $extract_fn:ident, $hash_fn:expr) => {{
                let mut stage = DictDistinctSwwcStage::from_stream($stream.prepare_stage(budget)?);
                let mut prev = None;
                let mut last_pushed = None;
                if let Some(vals) = col.$slice_fn(num_rows) {
                    if needs_presence && multi_distinct {
                        row_any_distinct.fill(true);
                    }
                    for r in 0..num_rows {
                        let gk = row_keys[r];
                        let val = vals[r];
                        if prev == Some((gk, val)) {
                            continue;
                        }
                        let is_first = prev.is_none();
                        prev = Some((gk, val));
                        let vh = ($hash_fn)(val);
                        total_val_hashes = total_val_hashes.saturating_add(1);
                        if is_first {
                            stage.try_push(
                                (gk, row_hashes[r]),
                                (val, vh),
                                arena,
                                dicts,
                                $stream,
                                budget,
                            )?;
                        } else {
                            stage.try_push_skip_last(
                                (gk, row_hashes[r]),
                                (val, vh),
                                arena,
                                dicts,
                                $stream,
                                budget,
                            )?;
                        }
                        last_pushed = Some((gk, val));
                    }
                    stage.set_staged_last(last_pushed);
                } else {
                    for r in 0..num_rows {
                        if let Some(val) = col.$extract_fn(r)? {
                            if needs_presence && multi_distinct {
                                row_any_distinct[r] = true;
                            }
                            let gk = row_keys[r];
                            if prev == Some((gk, val)) {
                                continue;
                            }
                            prev = Some((gk, val));
                            let vh = ($hash_fn)(val);
                            total_val_hashes = total_val_hashes.saturating_add(1);
                            stage.try_push(
                                (gk, row_hashes[r]),
                                (val, vh),
                                arena,
                                dicts,
                                $stream,
                                budget,
                            )?;
                        } else if needs_presence && !multi_distinct {
                            let _ = groups.try_probe_or_insert(
                                row_keys[r],
                                row_hashes[r],
                                dicts,
                                budget,
                            )?;
                        }
                    }
                }
                stage.try_flush($stream, budget)?;
            }};
        }
        match &mut streams[d_idx] {
            TypedDictDistinctStream::I32(stream) => {
                push_dict_prim_stream!(stream, as_contiguous_i32_slice, extract_i32, |v: i32| {
                    mix_u64(u64::from(v.cast_unsigned()))
                });
            }
            TypedDictDistinctStream::I64(stream) => {
                push_dict_prim_stream!(stream, as_contiguous_i64_slice, extract_i64, |v: i64| {
                    mix_u64(v.cast_unsigned())
                });
            }
            TypedDictDistinctStream::U64(stream) => {
                push_dict_prim_stream!(stream, as_contiguous_u64_slice, extract_u64, mix_u64);
            }
            TypedDictDistinctStream::Bytes(stream) => {
                let mut stage = DictDistinctSwwcStage::from_stream(stream.prepare_stage(budget)?);
                let dict_cache = &mut distinct_dict_caches[d_idx];
                macro_rules! push_dict_distinct_bytes {
                    ($dict:expr, $codes:expr) => {{
                        dict_cache.try_bind($dict, budget)?;
                        let flat = $dict.flat();
                        let entry_hashes = $dict.entry_hashes();
                        let code_vals = &$codes.values[..num_rows];
                        let mut prev_pair: Option<(DictCodeRef, u32)> = None;
                        for r in 0..num_rows {
                            if tile_validity_is_valid($codes.validity, r) {
                                if needs_presence && multi_distinct {
                                    row_any_distinct[r] = true;
                                }
                                let gk = row_keys[r];
                                let d_code = u32::from(code_vals[r]);
                                if prev_pair == Some((gk, d_code)) {
                                    continue;
                                }
                                prev_pair = Some((gk, d_code));
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    d_code,
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                stage.try_push(
                                    (gk, row_hashes[r]),
                                    (interned, interned.hash),
                                    arena,
                                    dicts,
                                    stream,
                                    budget,
                                )?;
                            } else if needs_presence && !multi_distinct {
                                let _ = groups.try_probe_or_insert(
                                    row_keys[r],
                                    row_hashes[r],
                                    dicts,
                                    budget,
                                )?;
                            }
                        }
                    }};
                }
                match col {
                    TileColumn::DictFlatU32 { dict, codes } => {
                        push_dict_distinct_bytes!(dict, codes);
                    }
                    TileColumn::DictFlatU16 { dict, codes } => {
                        push_dict_distinct_bytes!(dict, codes);
                    }
                    TileColumn::DictFlatU8 { dict, codes } => {
                        push_dict_distinct_bytes!(dict, codes);
                    }
                    _ => {
                        let mut prev_pair: Option<(DictCodeRef, ArenaStr)> = None;
                        for r in 0..num_rows {
                            if let Some(bytes) = col.extract_bytes(r)? {
                                if needs_presence && multi_distinct {
                                    row_any_distinct[r] = true;
                                }
                                let gk = row_keys[r];
                                if let Some((pk, pv)) = prev_pair
                                    && pk == gk
                                    && arena.as_bytes(pv) == bytes
                                {
                                    continue;
                                }
                                let interned =
                                    str_interner.try_intern(bytes, arena, hasher, budget)?;
                                prev_pair = Some((gk, interned));
                                stage.try_push(
                                    (gk, row_hashes[r]),
                                    (interned, interned.hash),
                                    arena,
                                    dicts,
                                    stream,
                                    budget,
                                )?;
                            } else if needs_presence && !multi_distinct {
                                let _ = groups.try_probe_or_insert(
                                    row_keys[r],
                                    row_hashes[r],
                                    dicts,
                                    budget,
                                )?;
                            }
                        }
                    }
                }
                stage.try_flush(stream, budget)?;
            }
        }
    }

    if needs_presence && multi_distinct {
        for r in 0..num_rows {
            if !row_any_distinct[r] {
                let _ = groups.try_probe_or_insert(row_keys[r], row_hashes[r], dicts, budget)?;
            }
        }
    }
    Ok(total_val_hashes)
}

/// Fused ingestion for a dictionary-encoded string group column paired with a
/// single primitive `COUNT(DISTINCT)` column (`I32`, `I64`, or `U64`) and no
/// ordinary riders (`Q13` shape).
///
/// Indexes directly into `dict_cache` by dictionary code without materializing
/// per-row `row_keys_scratch` / `row_hashes_scratch` vectors, reuses cached
/// [`RetainedFlatDict::entry_hashes`] on first-seen codes, performs 2-register
/// `(code, val)` consecutive-run dedup before touching `ByteArena`, and records
/// group presence for `NULL` distinct values.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM,
/// [`DataFusionError::Internal`] on out-of-bounds dictionary codes, or
/// [`DataFusionError::Execution`] for unsupported column types.
#[expect(
    clippy::too_many_arguments,
    reason = "internal fused dict-grouped distinct helper passing group/distinct columns, dict cache, group presence table, distinct stream, arena, hasher, and memory budget"
)]
pub(super) fn ingest_dict_grouped_single_prim_distinct(
    g_col: &TileColumn<'_>,
    d_col: &TileColumn<'_>,
    num_rows: usize,
    dict_cache: &mut DictCodeCache,
    groups: &mut WorkerGroupTable<FusedGroupKey>,
    stream: &mut TypedDistinctStream<FusedGroupKey>,
    arena: &mut ByteArena,
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<usize> {
    macro_rules! run_dict_group {
        ($dict:expr, $codes:expr) => {{
            dict_cache.try_bind($dict, budget)?;
            let flat = $dict.flat();
            let entry_hashes = $dict.entry_hashes();
            let code_vals = &$codes.values[..num_rows];
            let mut tile_hashes = 0usize;

            match stream {
                TypedDistinctStream::I64(s) => {
                    let mut stage = DistinctSwwcStage::from_stream(s.prepare_stage(budget)?);
                    if matches!($codes.validity, TileValidity::AllValid) {
                        if let Some(vals) = d_col.as_contiguous_i64_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(FusedGroupKey, i64)> = None;
                            for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    code,
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                let gk = FusedGroupKey::Str(Some(interned));
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                        if let Some(vals) = d_col.as_contiguous_i32_slice(num_rows) {
                            let mut prev: Option<(u32, i64)> = None;
                            let mut last_pushed: Option<(FusedGroupKey, i64)> = None;
                            for (&raw_code, &raw_val) in code_vals.iter().zip(vals.iter()) {
                                let code = u32::from(raw_code);
                                let val = i64::from(raw_val);
                                if prev == Some((code, val)) {
                                    #[cfg(test)]
                                    {
                                        dict_cache.dedup_skips =
                                            dict_cache.dedup_skips.saturating_add(1);
                                    }
                                    continue;
                                }
                                let is_first = prev.is_none();
                                prev = Some((code, val));
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    code,
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                let gk = FusedGroupKey::Str(Some(interned));
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                if is_first {
                                    stage.try_push(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                } else {
                                    stage.try_push_skip_last(
                                        (gk, interned.hash),
                                        (val, vh),
                                        arena,
                                        s,
                                        budget,
                                    )?;
                                }
                                last_pushed = Some((gk, val));
                            }
                            stage.set_staged_last(last_pushed);
                            stage.try_flush(s, budget)?;
                            return Ok(tile_hashes);
                        }
                    }
                    // General validity / nullable distinct fallback for I64.
                    for r in 0..num_rows {
                        let (gk, gh) = match $codes.validity {
                            TileValidity::AllValid => {
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    u32::from(code_vals[r]),
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                (FusedGroupKey::Str(Some(interned)), interned.hash)
                            }
                            TileValidity::AllNull => (FusedGroupKey::Str(None), NULL_KEY_HASH),
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let interned = dict_cache.resolve_or_intern(
                                        flat,
                                        entry_hashes,
                                        u32::from(code_vals[r]),
                                        arena,
                                        hasher,
                                        budget,
                                    )?;
                                    (FusedGroupKey::Str(Some(interned)), interned.hash)
                                } else {
                                    (FusedGroupKey::Str(None), NULL_KEY_HASH)
                                }
                            }
                        };
                        if let Some(val) = d_col.extract_i64(r)? {
                            let vh = mix_u64(val.cast_unsigned());
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, s, budget)?;
                        } else {
                            let _ = groups.try_probe_or_insert(gk, gh, arena, budget)?;
                        }
                    }
                    stage.try_flush(s, budget)?;
                    Ok(tile_hashes)
                }
                TypedDistinctStream::I32(s) => {
                    let mut stage = DistinctSwwcStage::from_stream(s.prepare_stage(budget)?);
                    if matches!($codes.validity, TileValidity::AllValid)
                        && let Some(vals) = d_col.as_contiguous_i32_slice(num_rows)
                    {
                        let mut prev: Option<(u32, i32)> = None;
                        let mut last_pushed: Option<(FusedGroupKey, i32)> = None;
                        for (&raw_code, &val) in code_vals.iter().zip(vals.iter()) {
                            let code = u32::from(raw_code);
                            if prev == Some((code, val)) {
                                #[cfg(test)]
                                {
                                    dict_cache.dedup_skips =
                                        dict_cache.dedup_skips.saturating_add(1);
                                }
                                continue;
                            }
                            let is_first = prev.is_none();
                            prev = Some((code, val));
                            let interned = dict_cache.resolve_or_intern(
                                flat,
                                entry_hashes,
                                code,
                                arena,
                                hasher,
                                budget,
                            )?;
                            let gk = FusedGroupKey::Str(Some(interned));
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            if is_first {
                                stage.try_push((gk, interned.hash), (val, vh), arena, s, budget)?;
                            } else {
                                stage.try_push_skip_last(
                                    (gk, interned.hash),
                                    (val, vh),
                                    arena,
                                    s,
                                    budget,
                                )?;
                            }
                            last_pushed = Some((gk, val));
                        }
                        stage.set_staged_last(last_pushed);
                        stage.try_flush(s, budget)?;
                        return Ok(tile_hashes);
                    }
                    for r in 0..num_rows {
                        let (gk, gh) = match $codes.validity {
                            TileValidity::AllValid => {
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    u32::from(code_vals[r]),
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                (FusedGroupKey::Str(Some(interned)), interned.hash)
                            }
                            TileValidity::AllNull => (FusedGroupKey::Str(None), NULL_KEY_HASH),
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let interned = dict_cache.resolve_or_intern(
                                        flat,
                                        entry_hashes,
                                        u32::from(code_vals[r]),
                                        arena,
                                        hasher,
                                        budget,
                                    )?;
                                    (FusedGroupKey::Str(Some(interned)), interned.hash)
                                } else {
                                    (FusedGroupKey::Str(None), NULL_KEY_HASH)
                                }
                            }
                        };
                        if let Some(val) = d_col.extract_i32(r)? {
                            let vh = mix_u64(u64::from(val.cast_unsigned()));
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, s, budget)?;
                        } else {
                            let _ = groups.try_probe_or_insert(gk, gh, arena, budget)?;
                        }
                    }
                    stage.try_flush(s, budget)?;
                    Ok(tile_hashes)
                }
                TypedDistinctStream::U64(s) => {
                    let mut stage = DistinctSwwcStage::from_stream(s.prepare_stage(budget)?);
                    for r in 0..num_rows {
                        let (gk, gh) = match $codes.validity {
                            TileValidity::AllValid => {
                                let interned = dict_cache.resolve_or_intern(
                                    flat,
                                    entry_hashes,
                                    u32::from(code_vals[r]),
                                    arena,
                                    hasher,
                                    budget,
                                )?;
                                (FusedGroupKey::Str(Some(interned)), interned.hash)
                            }
                            TileValidity::AllNull => (FusedGroupKey::Str(None), NULL_KEY_HASH),
                            TileValidity::Mask(mask) => {
                                if mask[r] {
                                    let interned = dict_cache.resolve_or_intern(
                                        flat,
                                        entry_hashes,
                                        u32::from(code_vals[r]),
                                        arena,
                                        hasher,
                                        budget,
                                    )?;
                                    (FusedGroupKey::Str(Some(interned)), interned.hash)
                                } else {
                                    (FusedGroupKey::Str(None), NULL_KEY_HASH)
                                }
                            }
                        };
                        if let Some(val) = d_col.extract_u64(r)? {
                            let vh = mix_u64(val);
                            tile_hashes = tile_hashes.saturating_add(1);
                            stage.try_push((gk, gh), (val, vh), arena, s, budget)?;
                        } else {
                            let _ = groups.try_probe_or_insert(gk, gh, arena, budget)?;
                        }
                    }
                    stage.try_flush(s, budget)?;
                    Ok(tile_hashes)
                }
                TypedDistinctStream::Bytes(_) => Err(DataFusionError::Internal(
                    "ingest_dict_grouped_single_prim_distinct called for Bytes distinct stream"
                        .to_owned(),
                )),
            }
        }};
    }

    match g_col {
        TileColumn::DictFlatU32 { dict, codes } => run_dict_group!(dict, codes),
        TileColumn::DictFlatU16 { dict, codes } => run_dict_group!(dict, codes),
        TileColumn::DictFlatU8 { dict, codes } => run_dict_group!(dict, codes),
        _ => Err(DataFusionError::Internal(
            "ingest_dict_grouped_single_prim_distinct called on non-dictionary group column"
                .to_owned(),
        )),
    }
}
