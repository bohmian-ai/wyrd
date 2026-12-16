/// Shared read-only state across [`run_front_light_scan_worker`] tasks.
struct FrontLightScanShared {
    scheduler: Arc<MorselScheduler>,
    scan_pool: Arc<SharedFileScanPool>,
    parallel_row_range: bool,
    vortex_source: Arc<VortexSource>,
    file_scan_config: FileScanConfig,
    key_scan_cols: Vec<usize>,
    key_fields: Vec<arrow::datatypes::FieldRef>,
    layout: Arc<EngineCountLayout>,
    object_store: Arc<dyn ObjectStore>,
    cancel: Option<CancellationToken>,
    work_diag: Option<DictWorkDiagnosticCounts>,
    substrate: Option<DictGroupSubstrateMetrics>,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    next_part_id: Arc<std::sync::atomic::AtomicU32>,
    allow_fp_only: bool,
    t1_plan: crate::oracle::engine::t1::T1Plan,
    pbits: u8,
    t1_words: usize,
    front_words: usize,
    slab_depot: Arc<crate::oracle::engine::block_store::SlabDepot>,
    #[cfg(test)]
    worker_barrier: Option<Arc<tokio::sync::Barrier>>,
    #[cfg(test)]
    active_workers: Option<Arc<AtomicUsize>>,
}

/// Cached per-worker dictionary binding keyed by `DictValuesSlice::identity_key`.
struct CachedWorkerDict {
    _source: vortex::array::ArrayRef,
    single_part_id: Option<u32>,
    dict_len: usize,
    dict_id: u64,
    binding: Arc<crate::oracle::vortex_scan::prepared_lanes::dict::PreparedDictBinding>,
    dict_validity: crate::oracle::engine::front_light::DictEntryValidity,
    dict_slice: DictValuesSlice,
}

/// Worker-local output returned from [`run_front_light_scan_worker`].
struct FrontLightWorkerOutput {
    store: crate::oracle::engine::block_store::BlockStore,
    parts: Vec<(u32, WorkerPartEntry)>,
    null_rows: u64,
}

/// Mutable state owned exclusively by one scan worker task.
struct FrontLightWorkerState<'a> {
    shared: &'a FrontLightScanShared,
    t1: crate::oracle::engine::t1::T1<'a>,
    front: crate::oracle::engine::front_light::FrontLight<'a>,
    store: crate::oracle::engine::block_store::BlockStore,
    lane: crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage,
    ctx: vortex::array::ExecutionCtx,
    dict_cache: HashMap<(u8, usize, usize), CachedWorkerDict>,
    tuple_part_cache: HashMap<Vec<(u8, usize, usize)>, u32>,
    local_parts: Vec<(u32, WorkerPartEntry)>,
    fl_code_counter: LocalCodeCounter,
    fl_counter_res: FusedReservation,
    local_fp_fold: LocalFrontLightFpFold,
    active_front_id_key: Option<(u8, usize, usize)>,
    fc_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    scan_counts: WorkerScanCounts,
    segments_scanned: usize,
    input_rows: usize,
    null_rows: u64,
    multi_u32_scratch: Vec<[u32; crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS]>,
    multi_mask_scratch: Vec<[bool; crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS]>,
}

/// Returns `true` when single-key [`FrontLight`] will admit `(claim_rows, dict_len)`
/// within `front_words` without triggering immediate decline.
fn front_light_will_admit_single(
    plan: &crate::oracle::engine::front_light::FrontPlan,
    front_words: usize,
    claim_rows: usize,
    dict_len: usize,
) -> bool {
    use crate::oracle::engine::front_light::LIGHT_MAX_CODES;

    if claim_rows == 0 || dict_len == 0 || dict_len > LIGHT_MAX_CODES {
        return false;
    }
    let rows = claim_rows as u64;
    if !plan.cost.claim_takes(rows, dict_len) {
        return false;
    }
    let four_way = plan.cost.ways_eligible(1, rows, dict_len, plan.groups);
    let words_needed = if four_way {
        dict_len.saturating_mul(2)
    } else {
        dict_len.div_ceil(2).saturating_mul(2)
    };
    words_needed <= front_words
}

/// Unwraps `Shared`/`Slice`/`Filter` layers around a `Dict` leaf on `range` into
/// `(values, codes_span, extra_ancestors)` without losing dictionary identity.
fn unwrap_dict_or_filter_span(
    col_leaf: vortex::array::ArrayRef,
    range: std::ops::Range<usize>,
) -> DataFusionResult<
    Option<(
        vortex::array::ArrayRef,
        vortex::array::ArrayRef,
        Vec<vortex::array::validity::Validity>,
    )>,
> {
    let mut leaves = Vec::new();
    unwrap_dict_leaves(col_leaf, range, Vec::new(), &mut leaves)?;
    if leaves.len() == 1
        && let Some(UnwrappedDictLeaf::Dict {
            values,
            codes_span,
            ancestors,
        }) = leaves.into_iter().next()
    {
        return Ok(Some((values, codes_span, ancestors)));
    }
    Ok(None)
}

/// Owned tile validity avoiding overlapping borrows with [`PreparedLaneStorage`].
#[derive(Clone, Copy)]
enum OwnedTileValidity {
    AllValid,
    AllNull,
    Mask(usize),
}

/// Decodes one [`PreparedPrimitiveTile`] into `dst` and `mask_dst` with zero heap allocation.
fn decode_tile_into_u32_buf(
    tile: crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveTile<'_>,
    dst: &mut [u32; crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS],
    mask_dst: &mut [bool; crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS],
) -> DataFusionResult<Option<(usize, OwnedTileValidity)>> {
    use crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveTile;
    use vortex::encodings::fastlanes::TileValidity;

    let copy_val = |v: TileValidity<'_>, mask_dst: &mut [bool; 1024]| match v {
        TileValidity::AllValid => OwnedTileValidity::AllValid,
        TileValidity::AllNull => OwnedTileValidity::AllNull,
        TileValidity::Mask(m) => {
            mask_dst[..m.len()].copy_from_slice(m);
            OwnedTileValidity::Mask(m.len())
        }
    };
    Ok(match tile {
        PreparedPrimitiveTile::U32(t) => {
            dst[..t.values.len()].copy_from_slice(t.values);
            Some((t.values.len(), copy_val(t.validity, mask_dst)))
        }
        PreparedPrimitiveTile::U8(t) => {
            dst.iter_mut().zip(t.values).for_each(|(d, &v)| *d = u32::from(v));
            Some((t.values.len(), copy_val(t.validity, mask_dst)))
        }
        PreparedPrimitiveTile::U16(t) => {
            dst.iter_mut().zip(t.values).for_each(|(d, &v)| *d = u32::from(v));
            Some((t.values.len(), copy_val(t.validity, mask_dst)))
        }
        PreparedPrimitiveTile::U64(t) => {
            for (d, &v) in dst.iter_mut().zip(t.values) {
                *d = u32::try_from(v).map_err(|_| {
                    DataFusionError::Execution(format!("u64 dict code {v} overflows u32"))
                })?;
            }
            Some((t.values.len(), copy_val(t.validity, mask_dst)))
        }
        _ => None,
    })
}

/// Extracts dictionary entry validity mask from a [`DictValuesSlice`].
fn dict_validity_from_slice(
    dict_slice: &DictValuesSlice,
) -> crate::oracle::engine::front_light::DictEntryValidity {
    use crate::oracle::engine::front_light::DictEntryValidity;

    let dict_len = dict_slice.len();
    let from_buf = |opt: Option<&vortex::buffer::BitBuffer>| match opt {
        Some(buf) => DictEntryValidity::ArcMask(Arc::from(
            (0..dict_len).map(|i| buf.value(i)).collect::<Vec<bool>>(),
        )),
        None => DictEntryValidity::AllValid,
    };
    match dict_slice {
        DictValuesSlice::Flat(r) => from_buf(r.validity()),
        DictValuesSlice::FrontCodedFingerprints(e) => from_buf(e.table.validity.as_ref()),
        DictValuesSlice::VarBinView { values, validity }
            if !matches!(validity, vortex::mask::Mask::AllTrue(_)) =>
        {
            DictEntryValidity::ArcMask(Arc::from(
                (0..values.len()).map(|i| validity.value(i)).collect::<Vec<bool>>(),
            ))
        }
        DictValuesSlice::VarBinView { .. } => DictEntryValidity::AllValid,
    }
}

/// Target writer for draining [`LocalCodeCounter`] entries into `T1`.
enum FlDrainTarget<'w, 'a> {
    Bypass4(crate::oracle::engine::t1::T1Bypass4Writer<'w, 'a>),
    General(&'w mut crate::oracle::engine::t1::T1<'a>),
}

impl FlDrainTarget<'_, '_> {
    /// Flushes any staged 4-word bypass records to `store`.
    #[inline]
    fn flush(
        slot: &mut Option<Self>,
        batch: &mut crate::oracle::engine::t1_batch::T1Bypass4Batch,
        store: &mut crate::oracle::engine::block_store::BlockStore,
    ) -> DataFusionResult<()> {
        if let Some(Self::Bypass4(writer)) = slot.as_mut() {
            writer.flush(batch, store)?;
        }
        Ok(())
    }

    /// Emits one resolved `(fp, code, count)` entry into `T1`, transitioning
    /// immediately from general probing into [`T1Bypass4Writer`] when `T1`
    /// enters 4-word bypass mode mid-drain.
    #[inline]
    fn push_entry(
        slot: &mut Option<Self>,
        batch: &mut crate::oracle::engine::t1_batch::T1Bypass4Batch,
        lay: &EngineCountLayout,
        (is_compact_4w, is_compact_single, has_nonnull): (bool, bool, bool),
        (part_id, fp, code, count): (u32, [u64; 2], u32, u64),
        store: &mut crate::oracle::engine::block_store::BlockStore,
        #[cfg(test)] obs: &mut (usize, usize, usize),
    ) -> DataFusionResult<()> {
        use crate::oracle::engine::key::CodeRepresentative;

        match slot.as_mut() {
            Some(Self::Bypass4(writer)) => {
                #[cfg(test)]
                {
                    obs.1 += 1;
                }
                let rep = CodeRepresentative::new(part_id, code).word();
                writer.stage(batch, (fp[0], fp[1], count, rep), store)
            }
            Some(Self::General(t1)) => {
                #[cfg(test)]
                {
                    obs.0 += 1;
                }
                if is_compact_4w {
                    let rep_word = CodeRepresentative::new(part_id, code).word();
                    t1.push(&[fp[0], fp[1], count, rep_word], store)?;
                    if t1.is_bypass_4w_eligible()
                        && let Some(Self::General(t1_owned)) = slot.take()
                    {
                        *slot = Some(match t1_owned.open_bypass_4w_or_general() {
                            Ok(writer) => {
                                #[cfg(test)]
                                {
                                    obs.2 += 1;
                                }
                                Self::Bypass4(writer)
                            }
                            Err(general) => Self::General(general),
                        });
                    }
                    Ok(())
                } else if is_compact_single {
                    let rep_word = CodeRepresentative::new(part_id, code).word();
                    let rec = if has_nonnull {
                        [fp[0], fp[1], 0, count, rep_word, count, 0b111, 0]
                    } else {
                        [fp[0], fp[1], 0, count, rep_word, 0b11, 0, 0]
                    };
                    t1.push(&rec[..lay.desc.words], store)
                } else {
                    let (keys, row_codes) = ([fp[0], fp[1], 0], [code]);
                    let rec = EngineRowWrite { part_id, keys: &keys[..lay.desc.key_words], null_bits: 0, codes: &row_codes, count };
                    push_engine_row_rec(lay, &rec, t1, store)
                }
            }
            None => Err(DataFusionError::Internal("missing FrontLight drain target".to_owned())),
        }
    }
}

impl FrontLightWorkerState<'_> {
    /// Allocates one globally unique `part_id` and records `source`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `part_id` wraps `u32::MAX`.
    fn register_part(&mut self, source: WorkerPartEntry) -> DataFusionResult<u32> {
        let part_id = self.shared.next_part_id.fetch_add(1, Ordering::Relaxed);
        if part_id == u32::MAX {
            return Err(DataFusionError::ResourcesExhausted(
                "part_id space exhausted".to_owned(),
            ));
        }
        self.local_parts.push((part_id, source));
        Ok(part_id)
    }

    /// Routes one [`VortexScanBatch`] into [`FrontLight`] or fallback row emission.
    fn consume_scan_batch(&mut self, batch: VortexScanBatch) -> DataFusionResult<()> {
        let rows = match &batch {
            VortexScanBatch::Vortex(arr) => arr.len(),
            VortexScanBatch::Arrow(rb) => rb.num_rows(),
        };
        self.segments_scanned = self.segments_scanned.saturating_add(1);
        self.input_rows = self.input_rows.saturating_add(rows);
        match batch {
            VortexScanBatch::Arrow(rb) if rows > 0 => {
                let cols: Vec<_> = self
                    .shared
                    .key_scan_cols
                    .iter()
                    .map(|&idx| Arc::clone(rb.column(idx)))
                    .collect();
                self.push_arrow_fallback(&cols, None)
            }
            VortexScanBatch::Vortex(chunk) if rows > 0 => self.consume_vortex_chunk(&chunk),
            _ => Ok(()),
        }
    }

    /// Walks peeled `Chunked`/`Slice`/`Shared`/`StructArray` leaves preserving
    /// ancestor validity across all grouping keys (`K = 1..=16`).
    ///
    /// # Errors
    ///
    /// Propagates Vortex peel/slice errors or leaf consumption errors.
    fn consume_vortex_chunk(&mut self, chunk: &vortex::array::ArrayRef) -> DataFusionResult<()> {
        use crate::oracle::vortex_engine::vector::{peel_chunked_and_slice, slice_validity};
        use vortex::array::arrays::StructArray;
        use vortex::array::arrays::struct_::StructArrayExt as _;
        use vortex::array::validity::Validity;

        let to_ext = |e| DataFusionError::External(Box::new(e));
        let mut outer_spans = Vec::new();
        peel_chunked_and_slice(chunk, 0, chunk.len(), 0, &mut outer_spans);
        for (leaf, base_off, base_len, _) in outer_spans {
            if base_len == 0 {
                continue;
            }
            if self.shared.cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let struct_arr = leaf.execute::<StructArray>(&mut self.ctx).map_err(to_ext)?;
            let struct_val = struct_arr.as_ref().validity().map_err(to_ext)?;
            let base_anc = if base_off == 0 && base_len == struct_arr.len() {
                struct_val
            } else {
                slice_validity(&struct_val, base_off, base_len)?
            };
            if matches!(base_anc, Validity::AllInvalid) {
                self.push_all_null_rows(base_len)?;
                continue;
            }
            let spans_per_key: Vec<_> = self
                .shared
                .key_scan_cols
                .iter()
                .map(|&col_idx| {
                    let mut col_spans = Vec::new();
                    peel_chunked_and_slice(
                        struct_arr.unmasked_field(col_idx),
                        base_off,
                        base_len,
                        0,
                        &mut col_spans,
                    );
                    col_spans
                })
                .collect();
            self.consume_aligned_spans(&spans_per_key, base_len, &base_anc)?;
        }
        Ok(())
    }

    /// Intersects per-column leaf spans across `0..base_len` and dispatches each aligned span.
    fn consume_aligned_spans(
        &mut self,
        spans_per_key: &[Vec<(vortex::array::ArrayRef, usize, usize, usize)>],
        base_len: usize,
        base_anc: &vortex::array::validity::Validity,
    ) -> DataFusionResult<()> {
        use crate::oracle::engine::front_light::MAX_LIGHT_KEYS;
        use crate::oracle::vortex_engine::vector::slice_validity;
        use vortex::array::validity::Validity;

        let nkeys = spans_per_key.len();
        let (mut idx, mut used, mut pos) = ([0_usize; MAX_LIGHT_KEYS], [0_usize; MAX_LIGHT_KEYS], 0_usize);
        while pos < base_len {
            let step = (0..nkeys).map(|k| spans_per_key[k][idx[k]].2 - used[k]).min().unwrap_or(0);
            if step == 0 {
                break;
            }
            let span_anc = if pos == 0 && step == base_len {
                base_anc.clone()
            } else {
                slice_validity(base_anc, pos, step)?
            };
            if matches!(span_anc, Validity::AllInvalid) {
                self.push_all_null_rows(step)?;
            } else if nkeys == 1 {
                let (ref leaf, off, _, _) = spans_per_key[0][idx[0]];
                let start = off + used[0];
                self.consume_single_key_leaf(leaf.clone(), start..start + step, &span_anc)?;
            } else {
                let key_slices: Vec<_> = (0..nkeys)
                    .map(|k| {
                        let (ref leaf, off, _, _) = spans_per_key[k][idx[k]];
                        let start = off + used[k];
                        (leaf.clone(), start..start + step)
                    })
                    .collect();
                if !self.try_consume_dict_span(&key_slices, step, &span_anc)? {
                    self.consume_arrow_span(&key_slices, step, &span_anc)?;
                }
            }
            for k in 0..nkeys {
                used[k] += step;
                if used[k] == spans_per_key[k][idx[k]].2 {
                    idx[k] += 1;
                    used[k] = 0;
                }
            }
            pos += step;
        }
        Ok(())
    }

    /// Materializes `key_slices` to Arrow and pushes fallback rows (`K = 1..=16`).
    fn consume_arrow_span(
        &mut self,
        key_slices: &[(vortex::array::ArrayRef, std::ops::Range<usize>)],
        step: usize,
        ancestor: &vortex::array::validity::Validity,
    ) -> DataFusionResult<()> {
        use vortex::array::validity::Validity;
        use vortex::arrow::ExecuteArrowExt as _;
        use vortex::mask::Mask;

        let to_ext = |e| DataFusionError::External(Box::new(e));
        let cols: Vec<_> = key_slices
            .iter()
            .enumerate()
            .map(|(k, (leaf, range))| {
                let sliced = if range.start == 0 && range.end == leaf.len() {
                    leaf.clone()
                } else {
                    leaf.slice(range.clone()).map_err(to_ext)?
                };
                sliced
                    .execute_arrow(Some(self.shared.key_fields[k].as_ref()), &mut self.ctx)
                    .map_err(to_ext)
            })
            .collect::<DataFusionResult<_>>()?;
        let anc_mask = match ancestor {
            Validity::NonNullable | Validity::AllValid => None,
            Validity::AllInvalid => Some(Mask::new_false(step)),
            v @ Validity::Array(_) => Some(v.execute_mask(step, &mut self.ctx).map_err(to_ext)?),
        };
        self.push_arrow_fallback(&cols, anc_mask.as_ref())
    }
}

/// Prepared dictionary lanes, temporary materialization holds, and dictionary
/// identity keys for one aligned span in [`FrontLightWorkerState`].
struct PreparedSpanKeys {
    part_id: u32,
    preps: Vec<crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveAny>,
    _mat_res: Vec<FusedReservation>,
    id_keys: Vec<(u8, usize, usize)>,
}

impl FrontLightWorkerState<'_> {
    /// Consumes one single-key leaf while preserving dictionary identity across
    /// `Shared`, `Slice`, `Masked`, `Filter`, and `Chunked` layers.
    fn consume_single_key_leaf(
        &mut self,
        leaf: vortex::array::ArrayRef,
        range: std::ops::Range<usize>,
        ancestor: &vortex::array::validity::Validity,
    ) -> DataFusionResult<()> {
        use vortex::array::{IntoArray as _, arrays::DictArray};
        use vortex::arrow::ExecuteArrowExt as _;

        let mut leaves = Vec::new();
        unwrap_dict_leaves(leaf, range, vec![ancestor.clone()], &mut leaves)?;
        for item in leaves {
            match item {
                UnwrappedDictLeaf::AllNull(n) => {
                    if self.shared.layout.desc.key_words == 2 {
                        self.null_rows = self.null_rows.saturating_add(n as u64);
                    } else {
                        self.push_all_null_rows(n)?;
                    }
                }
                UnwrappedDictLeaf::Dict {
                    values,
                    codes_span,
                    ancestors,
                } => {
                    if !self.try_consume_single_dict_leaf(&values, codes_span.clone(), &ancestors)? {
                        let real_values =
                            crate::oracle::vortex_scan::extract_front_coded_fingerprints(&values)
                                .map_or(values, |fp_entry| fp_entry.raw_encoded().clone());
                        let arr = DictArray::try_new(codes_span, real_values)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                            .into_array();
                        let mask = conjoin_ancestors_mask(&ancestors, arr.len(), &mut self.ctx)?;
                        let arrow_col = arr
                            .execute_arrow(Some(self.shared.key_fields[0].as_ref()), &mut self.ctx)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?;
                        self.push_arrow_fallback(&[arrow_col], mask.as_ref())?;
                    }
                }
                UnwrappedDictLeaf::NonDict { leaf, ancestors } => {
                    let real_leaf =
                        crate::oracle::vortex_scan::extract_front_coded_fingerprints(&leaf)
                            .map_or(leaf, |fp_entry| fp_entry.raw_encoded().clone());
                    let mask = conjoin_ancestors_mask(&ancestors, real_leaf.len(), &mut self.ctx)?;
                    let arrow_col = real_leaf
                        .execute_arrow(Some(self.shared.key_fields[0].as_ref()), &mut self.ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    self.push_arrow_fallback(&[arrow_col], mask.as_ref())?;
                }
            }
        }
        Ok(())
    }

    /// Consumes one single-key dictionary leaf via [`FrontLight`] when admitted or
    /// worker-local code counting (without precomputing all fingerprints) otherwise.
    fn try_consume_single_dict_leaf(
        &mut self,
        values: &vortex::array::ArrayRef,
        codes_span: vortex::array::ArrayRef,
        ancestors: &[vortex::array::validity::Validity],
    ) -> DataFusionResult<bool> {
        use crate::oracle::engine::FrontDecision;
        use crate::oracle::engine::front_light::{CodeFingerprints, CodeKeyWindow, CodeWindow};
        use crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS;

        let span_len = codes_span.len();
        let Some(id_key) = self.ensure_cached_dict_binding(values, true)? else {
            return Ok(false);
        };
        let keep_in_counter =
            !self.fl_code_counter.is_empty() && self.fl_code_counter.id_key == id_key;
        let bound_in_front = self.fl_code_counter.is_empty()
            && self.active_front_id_key == Some(id_key)
            && span_len > 0
            && values.len() <= crate::oracle::engine::front_light::LIGHT_MAX_CODES;
        let will_admit = !keep_in_counter
            && (bound_in_front
                || front_light_will_admit_single(
                    &self.shared.layout.front_plan,
                    self.shared.front_words,
                    span_len,
                    values.len(),
                ));
        let Some((prep, _mat_res)) = self.prepare_dict_code_lane(codes_span, ancestors)? else {
            return Ok(false);
        };
        if !will_admit {
            return self.consume_single_via_local_counter_from(id_key, &prep, 0);
        }
        if !self.fl_code_counter.is_empty() {
            self.drain_local_code_counter_to_fp_fold()?;
        }
        let part_id = self.register_or_get_tuple_part(&[id_key])?;
        let (dict_len, dict_id, binding, dv) = {
            let c = &self.dict_cache[&id_key];
            (c.dict_len, c.dict_id, Arc::clone(&c.binding), c.dict_validity.clone())
        };
        let mut off = 0_usize;
        while off < span_len {
            let end = (off + TILE_ROWS).min(span_len);
            let tile_len = end - off;
            let tile = prep.decode_tile(off..end, &mut self.lane).map_err(|e| DataFusionError::External(Box::new(e)))?;
            let Some((len, validity)) = decode_tile_into_u32_buf(tile, &mut self.multi_u32_scratch[0], &mut self.multi_mask_scratch[0])? else {
                return Ok(false);
            };
            let Some((win_len, tile_val, win_dv)) = prepare_single_tile_window(
                self.shared.layout.desc.key_words,
                validity,
                len,
                (&mut self.multi_u32_scratch[0], &self.multi_mask_scratch[0]),
                (&dv, &binding),
                &mut self.null_rows,
            ) else {
                off = end;
                continue;
            };
            let kw = [CodeKeyWindow {
                codes: &self.multi_u32_scratch[0][..win_len], validity: tile_val,
                dict_len, dict_id, dict_validity: win_dv, fingerprints: CodeFingerprints::Binding(Arc::clone(&binding)),
            }];
            let win = CodeWindow { part_id, claim_rows: span_len as u64, window_rows: win_len as u64, bounds: 0..win_len, selection: None, keys: &kw };
            let decision = crate::oracle::fused::worker_span::run_in_worker_hot_loop_scope(|| self.front.consume(win, &mut self.t1, &mut self.store))?;
            if matches!(decision, FrontDecision::Declined) {
                self.active_front_id_key = None;
                return self.consume_single_via_local_counter_from(id_key, &prep, off);
            }
            self.active_front_id_key = Some(id_key);
            if let Some(diag) = self.shared.work_diag.as_ref() {
                diag.code_domain_rows.add(tile_len);
            }
            off = end;
        }
        Ok(true)
    }

    /// Counts touched codes in [`Self::fl_code_counter`] starting at `start_off`
    /// for domains outside [`FrontLight`] admission, collapsing duplicate group
    /// records locally across compatible batches before emission to `T1`.
    fn consume_single_via_local_counter_from(
        &mut self,
        id_key: (u8, usize, usize),
        prep: &crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
        start_off: usize,
    ) -> DataFusionResult<bool> {
        use crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS;

        let dict_len = self.dict_cache[&id_key].dict_len;
        if self.fl_code_counter.id_key != id_key {
            if !self.fl_code_counter.is_empty() {
                self.drain_local_code_counter_to_fp_fold()?;
            }
            self.fl_code_counter
                .reset_for_dict(id_key, dict_len, &mut self.fl_counter_res)?;
        }
        let (span_len, mut off) = (prep.len(), start_off);
        while off < span_len {
            check_cw_cancel(self.shared.cancel.as_ref())?;
            let end = (off + TILE_ROWS).min(span_len);
            let (null_rows, valid_rows) = {
                let tile = prep
                    .decode_tile(off..end, &mut self.lane)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let Some((codes, validity)) =
                    extract_u32_slice_opt(tile, &mut self.multi_u32_scratch[0])?
                else {
                    return Ok(false);
                };
                self.fl_code_counter
                    .record_tile(dict_len, codes, validity)?
            };
            if null_rows > 0 {
                if self.shared.layout.desc.key_words == 2 {
                    self.null_rows = self.null_rows.saturating_add(null_rows as u64);
                } else {
                    self.push_all_null_rows(null_rows)?;
                }
            }
            if valid_rows > 0
                && let Some(diag) = self.shared.work_diag.as_ref()
            {
                diag.code_domain_rows.add(valid_rows);
            }
            if !self.fl_code_counter.is_dense
                && self.fl_code_counter.live_len() >= COUNTWALK_SPARSE_FLUSH_CODES
            {
                self.drain_local_code_counter_to_fp_fold()?;
            }
            off = end;
        }
        Ok(true)
    }

    /// Drains [`Self::fl_code_counter`] directly into `T1` without sorting
    /// or copying live entries, hoisting dictionary lookups and constructing
    /// compact stack records in place.
    fn drain_local_code_counter_to_fp_fold(&mut self) -> DataFusionResult<()> {
        #[cfg(test)]
        let mut obs = (0_usize, 0_usize, 0_usize);
        self.drain_local_code_counter_inner(
            #[cfg(test)]
            &mut obs,
        )
    }

    /// Inner implementation of [`Self::drain_local_code_counter_to_fp_fold`].
    fn drain_local_code_counter_inner(
        &mut self,
        #[cfg(test)] obs: &mut (usize, usize, usize),
    ) -> DataFusionResult<()> {
        use crate::oracle::engine::front_light::DictEntryValidity;
        use crate::oracle::engine::key::fp128_bytes;

        if self.fl_code_counter.is_empty() {
            return Ok(());
        }
        let id_key = self.fl_code_counter.id_key;
        let part_id = self.register_or_get_tuple_part(&[id_key])?;
        let cached = self.dict_cache.get(&id_key).ok_or_else(|| {
            DataFusionError::Internal("missing cached dict for FrontLight local counter".to_owned())
        })?;
        let (binding, dict_slice) = (&cached.binding, &cached.dict_slice);
        let fps_slice = binding.fingerprints_slice();
        let dict_mask = match &cached.dict_validity {
            DictEntryValidity::AllValid => None,
            DictEntryValidity::ArcMask(m) => Some(m.as_ref()),
        };
        let lay = &self.shared.layout;
        let has_nonnull = lay.nonnull_count_slot.is_some();
        let is_compact_4w = lay.desc.key_words == 2
            && lay.count_slot == 0
            && lay.rep_slots.len() == 1
            && lay.rep_slot == 1
            && lay.desc.validity.is_none()
            && lay.desc.words == 4;
        let is_compact_single = lay.desc.key_words == 3
            && lay.count_slot == 0
            && lay.rep_slots.len() == 1
            && lay.rep_slot == 1
            && lay.desc.validity == Some(if has_nonnull { 6 } else { 5 })
            && lay.desc.words == if has_nonnull { 7 } else { 6 };
        let (cancel, mut null_rows) = (self.shared.cancel.as_ref(), 0_u64);
        let (fl_cc, t1, store) = (&mut self.fl_code_counter, &mut self.t1, &mut self.store);
        let (fold, fc) = (&mut self.local_fp_fold, &mut self.fc_scratch);
        let mut bypass_batch = crate::oracle::engine::t1_batch::T1Bypass4Batch::new();
        let mut target = Some(if is_compact_4w {
            match t1.open_bypass_4w_or_general() {
                Ok(writer) => FlDrainTarget::Bypass4(writer),
                Err(general) => FlDrainTarget::General(general),
            }
        } else {
            FlDrainTarget::General(t1)
        });
        let drain_res = fl_cc.for_each_live_and_clear(fps_slice, cancel, |code, count| {
            let dict_valid = dict_mask
                .is_none_or(|m| m.get(code as usize).copied().unwrap_or(false))
                && binding.is_valid(code);
            let fp = if !dict_valid {
                None
            } else if let Some(fps) = fps_slice {
                fps.get(code as usize).copied()
            } else {
                resolve_dict_code_opt_bytes(dict_slice, code, &mut fold.tmp_buf, fc)?
                    .map(fp128_bytes)
            };
            let Some(fp) = fp else {
                null_rows = null_rows.saturating_add(count);
                return Ok(());
            };
            FlDrainTarget::push_entry(
                &mut target,
                &mut bypass_batch,
                lay,
                (is_compact_4w, is_compact_single, has_nonnull),
                (part_id, fp, code, count),
                store,
                #[cfg(test)]
                obs,
            )
        });
        let flush_res = FlDrainTarget::flush(&mut target, &mut bypass_batch, store);
        drain_res?;
        flush_res?;
        if null_rows > 0 {
            if self.shared.layout.desc.key_words == 2 {
                self.null_rows = self.null_rows.saturating_add(null_rows);
            } else {
                self.push_all_null_rows(usize::try_from(null_rows).unwrap_or(usize::MAX))?;
            }
        }
        Ok(())
    }

    /// Emits all collapsed fingerprint group records from [`Self::local_fp_fold`]
    /// into `T1` and clears the fold table while retaining its backing buffers.
    fn flush_local_fp_fold_to_t1(&mut self) -> DataFusionResult<()> {
        if self.local_fp_fold.rows.is_empty() {
            return Ok(());
        }
        let (mut keys, mut row_codes) = ([0_u64; 3], [0_u32; 1]);
        for (idx, entry) in self.local_fp_fold.rows.iter().enumerate() {
            if idx.trailing_zeros() >= 10 {
                check_cw_cancel(self.shared.cancel.as_ref())?;
            }
            (keys[0], keys[1], keys[2], row_codes[0]) =
                (entry.fp[0], entry.fp[1], 0, entry.code);
            let rec = EngineRowWrite {
                part_id: entry.part_id,
                keys: &keys[..self.shared.layout.desc.key_words],
                null_bits: 0,
                codes: &row_codes,
                count: entry.count,
            };
            push_engine_row_rec(&self.shared.layout, &rec, &mut self.t1, &mut self.store)?;
        }
        self.local_fp_fold.clear();
        Ok(())
    }

    /// Drains [`Self::fl_code_counter`] and [`Self::local_fp_fold`] into `T1`.
    fn flush_local_code_counter(&mut self) -> DataFusionResult<()> {
        self.drain_local_code_counter_to_fp_fold()?;
        self.flush_local_fp_fold_to_t1()
    }

    /// Prepares code lanes, dictionary bindings, and shared `part_id` for `key_slices`.
    fn prepare_dict_span_keys(
        &mut self,
        key_slices: &[(vortex::array::ArrayRef, std::ops::Range<usize>)],
        ancestor: &vortex::array::validity::Validity,
    ) -> DataFusionResult<Option<PreparedSpanKeys>> {
        let (mut preps, mut mat_res, mut id_keys) = (Vec::with_capacity(key_slices.len()), Vec::new(), Vec::with_capacity(key_slices.len()));
        for (leaf, range) in key_slices {
            let Some((values, codes_span, mut anc)) = unwrap_dict_or_filter_span(leaf.clone(), range.clone())? else { return Ok(None); };
            anc.insert(0, ancestor.clone());
            let Some((prep, res_opt)) = self.prepare_dict_code_lane(codes_span, &anc)? else { return Ok(None); };
            if let Some(r) = res_opt { mat_res.push(r); }
            let Some(id_key) = self.ensure_cached_dict_binding(&values, true)? else { return Ok(None); };
            preps.push(prep);
            id_keys.push(id_key);
        }
        let part_id = self.register_or_get_tuple_part(&id_keys)?;
        Ok(Some(PreparedSpanKeys { part_id, preps, _mat_res: mat_res, id_keys }))
    }

    /// Streams aligned dictionary code tiles (`K = 1..=16`) into [`FrontLight::consume`],
    /// pushing declined tiles directly into `T1` without storage rescan.
    fn try_consume_dict_span(
        &mut self,
        key_slices: &[(vortex::array::ArrayRef, std::ops::Range<usize>)],
        span_len: usize,
        ancestor: &vortex::array::validity::Validity,
    ) -> DataFusionResult<bool> {
        use crate::oracle::engine::FrontDecision;
        use crate::oracle::engine::front_light::{CodeFingerprints, CodeKeyWindow, CodeWindow};
        use crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS;

        let Some(PreparedSpanKeys { part_id, preps, _mat_res, id_keys }) =
            self.prepare_dict_span_keys(key_slices, ancestor)?
        else {
            return Ok(false);
        };
        let bound_dicts: Vec<_> = id_keys
            .iter()
            .map(|id_key| {
                let c = &self.dict_cache[id_key];
                (c.dict_len, c.dict_id, Arc::clone(&c.binding), c.dict_validity.clone())
            })
            .collect();
        let nkeys = key_slices.len();
        let mut off = 0_usize;
        while off < span_len {
            let end = (off + TILE_ROWS).min(span_len);
            let tile_len = end - off;
            let mut tile_validities = Vec::with_capacity(nkeys);
            for (k, prep) in preps.iter().enumerate() {
                let tile = prep.decode_tile(off..end, &mut self.lane).map_err(|e| DataFusionError::External(Box::new(e)))?;
                let Some((len, validity)) = decode_tile_into_u32_buf(tile, &mut self.multi_u32_scratch[k], &mut self.multi_mask_scratch[k])? else { return Ok(false); };
                tile_validities.push((len, validity));
            }
            let key_wins: Vec<_> = tile_validities.iter().enumerate().map(|(k, &(len, validity))| {
                let (dict_len, dict_id, ref binding, ref dv) = bound_dicts[k];
                let tile_val = match validity {
                    OwnedTileValidity::AllValid => vortex::encodings::fastlanes::TileValidity::AllValid,
                    OwnedTileValidity::AllNull => vortex::encodings::fastlanes::TileValidity::AllNull,
                    OwnedTileValidity::Mask(m_len) => vortex::encodings::fastlanes::TileValidity::Mask(&self.multi_mask_scratch[k][..m_len]),
                };
                CodeKeyWindow {
                    codes: &self.multi_u32_scratch[k][..len], validity: tile_val,
                    dict_len, dict_id, dict_validity: dv.clone(), fingerprints: CodeFingerprints::Binding(Arc::clone(binding)),
                }
            }).collect();
            let win = CodeWindow { part_id, claim_rows: span_len as u64, window_rows: tile_len as u64, bounds: 0..tile_len, selection: None, keys: &key_wins };
            let decision = crate::oracle::fused::worker_span::run_in_worker_hot_loop_scope(|| self.front.consume(win, &mut self.t1, &mut self.store))?;
            if matches!(decision, FrontDecision::Declined) {
                push_declined_window_rows(&self.shared.layout, part_id, &key_wins, tile_len, &mut self.t1, &mut self.store)?;
            } else if let Some(diag) = self.shared.work_diag.as_ref() {
                diag.code_domain_rows.add(tile_len);
            }
            off = end;
        }
        Ok(true)
    }

    /// Checks retained identity BEFORE resolving/decoding `values`, requesting
    /// `compute_fingerprints` only when `need_fingerprints` is `true`.
    fn ensure_cached_dict_binding(
        &mut self,
        values: &vortex::array::ArrayRef,
        need_fingerprints: bool,
    ) -> DataFusionResult<Option<(u8, usize, usize)>> {
        use crate::oracle::engine::key::FingerprintKeys;
        use crate::oracle::fused::dictionary::resolve_dict_values_slice;
        use crate::oracle::vortex_scan::prepared_lanes::dict::{
            PreparedDictBinding, PreparedDictOptions,
        };

        let (unwrapped, pre_id_key) = dict_values_identity_key(values);
        let prev_part_id = if let Some(existing) = self.dict_cache.get(&pre_id_key) {
            if !need_fingerprints || existing.binding.fingerprints_slice().is_some() {
                return Ok(Some(pre_id_key));
            }
            existing.single_part_id
        } else {
            None
        };
        let Some(dict_slice) = resolve_dict_values_slice(
            values,
            &mut self.ctx,
            self.shared.cancel.as_ref(),
            self.shared.allow_fp_only,
        )?
        else {
            return Ok(None);
        };
        let id_key = dict_slice.identity_key();
        let prev_part_id = prev_part_id.or_else(|| self.dict_cache.get(&id_key).and_then(|e| e.single_part_id));
        if let Some(existing) = self.dict_cache.get(&id_key)
            && (!need_fingerprints || existing.binding.fingerprints_slice().is_some())
        {
            return Ok(Some(id_key));
        }
        let dict_len = dict_slice.len();
        let opts = PreparedDictOptions {
            keys: FingerprintKeys::process(),
            compute_fingerprints: need_fingerprints,
            compute_byte_lengths: false,
            front_coded: matches!(&dict_slice, DictValuesSlice::FrontCodedFingerprints(_)),
            pool: Some(&self.shared.pool),
            cancel: self.shared.cancel.as_ref(),
        };
        let binding = match &dict_slice {
            DictValuesSlice::Flat(retained) => {
                PreparedDictBinding::from_retained_flat_dict(retained, opts)?
            }
            DictValuesSlice::FrontCodedFingerprints(_) | DictValuesSlice::VarBinView { .. } => {
                PreparedDictBinding::from_values_array(values, opts, &mut self.ctx)?
            }
        };
        let dict_validity = dict_validity_from_slice(&dict_slice);
        let dict_id = (u64::from(id_key.0) << 56) ^ (id_key.1 as u64);
        let entry = CachedWorkerDict {
            _source: unwrapped,
            single_part_id: prev_part_id,
            dict_len,
            dict_id,
            binding: Arc::new(binding),
            dict_validity,
            dict_slice,
        };
        self.dict_cache.insert(id_key, entry);
        Ok(Some(id_key))
    }

    /// Registers or reuses one `part_id` representing `id_keys` (`K = 1` or multi-key tuple).
    fn register_or_get_tuple_part(&mut self, id_keys: &[(u8, usize, usize)]) -> DataFusionResult<u32> {
        if id_keys.len() == 1 {
            let k0 = id_keys[0];
            if let Some(pid) = self.dict_cache[&k0].single_part_id {
                return Ok(pid);
            }
            let slice = self.dict_cache[&k0].dict_slice.clone();
            let pid = self.register_part(WorkerPartEntry::Single(RetainedPartSource::Dict(slice)))?;
            if let Some(entry) = self.dict_cache.get_mut(&k0) {
                entry.single_part_id = Some(pid);
            }
            return Ok(pid);
        }
        if let Some(&pid) = self.tuple_part_cache.get(id_keys) {
            return Ok(pid);
        }
        let slices: Vec<DictValuesSlice> = id_keys
            .iter()
            .map(|k| self.dict_cache[k].dict_slice.clone())
            .collect();
        let pid = self.register_part(WorkerPartEntry::Multi(MultiKeyPartSource::Dict(slices)))?;
        self.tuple_part_cache.insert(id_keys.to_vec(), pid);
        Ok(pid)
    }

    /// Prepares `codes_span` into a [`PreparedPrimitiveAny`], materializing
    /// filtered/masked unsigned code streams under a temporary reservation.
    ///
    /// # Errors
    ///
    /// Propagates reservation refusals or Vortex decoding errors.
    fn prepare_dict_code_lane(
        &mut self,
        codes_span: vortex::array::ArrayRef,
        ancestors: &[vortex::array::validity::Validity],
    ) -> DataFusionResult<
        Option<(
            crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
            Option<FusedReservation>,
        )>,
    > {
        use crate::oracle::vortex_scan::prepared_lanes::PreparedPrimitiveAny;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::PrimitiveArray;
        use vortex::dtype::DType;

        if let Some(p) = PreparedPrimitiveAny::try_open(
            codes_span.clone(),
            ancestors,
            &mut self.ctx,
        )
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        {
            return Ok(Some((p, None)));
        }
        let DType::Primitive(ptype, _) = codes_span.dtype() else {
            return Ok(None);
        };
        if !ptype.is_unsigned_int() {
            return Ok(None);
        }
        let est_bytes = codes_span
            .len()
            .saturating_mul(ptype.byte_width())
            .saturating_add(codes_span.len().div_ceil(8))
            .max(MIN_SCRATCH_RESERVATION_BYTES);
        let mut res = FusedReservation::new("FusedDictGroupExec[mat_codes]", &self.shared.pool);
        res.sync_exact(est_bytes)?;
        let mat = codes_span
            .execute::<PrimitiveArray>(&mut self.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .into_array();
        Ok(
            PreparedPrimitiveAny::try_open(mat, ancestors, &mut self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .map(|p| (p, Some(res))),
        )
    }

    /// Emits `len` all-`NULL` grouping rows directly into `T1` (`K = 1..=16`).
    fn push_all_null_rows(&mut self, len: usize) -> DataFusionResult<()> {
        use crate::oracle::engine::front_light::MAX_LIGHT_KEYS;

        if len == 0 {
            return Ok(());
        }
        let nkeys = self.shared.layout.rep_slots.len();
        let mut keys = [0_u64; MAX_LIGHT_KEYS * 2 + 1];
        let null_bits = (1_u64 << nkeys) - 1;
        keys[2 * nkeys] = null_bits;
        let row = EngineRowWrite {
            part_id: 0,
            keys: &keys[..self.shared.layout.desc.key_words],
            null_bits,
            codes: &[0_u32; MAX_LIGHT_KEYS][..nkeys],
            count: len as u64,
        };
        push_engine_row_rec(&self.shared.layout, &row, &mut self.t1, &mut self.store)
    }

    /// Pushes fallback string/binary Arrow columns once into `T1` (`K = 1..=16`).
    fn push_arrow_fallback(
        &mut self,
        cols: &[arrow::array::ArrayRef],
        anc_mask: Option<&vortex::mask::Mask>,
    ) -> DataFusionResult<()> {
        use crate::oracle::engine::front_light::MAX_LIGHT_KEYS;
        use crate::oracle::engine::key::fp128_bytes;

        let len = cols.first().map_or(0, |c| c.len());
        if len == 0 {
            return Ok(());
        }
        if let Some(diag) = self.shared.work_diag.as_ref() {
            diag.full_string_fallback_rows.add(len);
        }
        let source = if cols.len() == 1 {
            WorkerPartEntry::Single(RetainedPartSource::Arrow(Arc::clone(&cols[0])))
        } else {
            WorkerPartEntry::Multi(MultiKeyPartSource::Arrow(cols.to_vec()))
        };
        let part_id = self.register_part(source)?;
        let nkeys = cols.len();
        if nkeys == 1 && self.shared.layout.desc.key_words == 2 {
            for row in 0..len {
                let row_u32 = u32::try_from(row).map_err(|_| {
                    DataFusionError::Execution("Arrow row index exceeds u32".to_owned())
                })?;
                let anc_valid = anc_mask.is_none_or(|m| m.value(row));
                if anc_valid && let Some(b) = arrow_bytes_at(&cols[0], row)? {
                    let fp = fp128_bytes(b);
                    let rep_word =
                        crate::oracle::engine::key::CodeRepresentative::new(part_id, row_u32)
                            .word();
                    self.t1.push(&[fp[0], fp[1], 1, rep_word], &mut self.store)?;
                } else {
                    self.null_rows = self.null_rows.saturating_add(1);
                }
            }
            return Ok(());
        }
        let mut keys = [0_u64; MAX_LIGHT_KEYS * 2 + 1];
        let mut row_codes = [0_u32; MAX_LIGHT_KEYS];
        for row in 0..len {
            let row_u32 = u32::try_from(row)
                .map_err(|_| DataFusionError::Execution("Arrow row index exceeds u32".to_owned()))?;
            let anc_valid = anc_mask.is_none_or(|m| m.value(row));
            keys[..self.shared.layout.desc.key_words].fill(0);
            let mut null_bits = 0_u64;
            for (k, col) in cols.iter().enumerate() {
                if anc_valid && let Some(b) = arrow_bytes_at(col, row)? {
                    let fp = fp128_bytes(b);
                    keys[2 * k] = fp[0];
                    keys[2 * k + 1] = fp[1];
                    row_codes[k] = row_u32;
                } else {
                    null_bits |= 1_u64 << k;
                }
            }
            keys[2 * nkeys] = null_bits;
            let row_rec = EngineRowWrite {
                part_id,
                keys: &keys[..self.shared.layout.desc.key_words],
                null_bits,
                codes: &row_codes[..nkeys],
                count: 1,
            };
            push_engine_row_rec(&self.shared.layout, &row_rec, &mut self.t1, &mut self.store)?;
        }
        Ok(())
    }
}

/// Parameters for encoding one single- or multi-key group row into `T1`.
struct EngineRowWrite<'a> {
    part_id: u32,
    keys: &'a [u64],
    null_bits: u64,
    codes: &'a [u32],
    count: u64,
}

/// Encodes one single- or multi-key group record and pushes it into `t1`.
fn push_engine_row_rec(
    layout: &EngineCountLayout,
    row: &EngineRowWrite<'_>,
    t1: &mut crate::oracle::engine::t1::T1<'_>,
    sink: &mut impl crate::oracle::engine::t1::BlockSink,
) -> DataFusionResult<()> {
    use crate::oracle::engine::key::CodeRepresentative;
    use crate::oracle::engine::{
        MINCODE_NONE, open_record_keys, set_record_null_seen, set_record_valid,
    };

    let mut rec = [0_u64; 64];
    let rec_slice = &mut rec[..layout.desc.words];
    open_record_keys(&layout.desc, rec_slice, row.keys);
    rec_slice[layout.desc.slots[layout.count_slot].offset] = row.count;
    set_record_valid(&layout.desc, rec_slice, layout.count_slot);
    for (k, &rep_slot) in layout.rep_slots.iter().enumerate() {
        let is_null = (row.null_bits & (1_u64 << k)) != 0;
        let nn_val = if is_null { 0 } else { row.count };
        rec_slice[layout.desc.slots[rep_slot].offset] = if is_null {
            MINCODE_NONE
        } else {
            set_record_valid(&layout.desc, rec_slice, rep_slot);
            CodeRepresentative::new(row.part_id, row.codes[k]).word()
        };
        if let Some(nn) = layout.nonnull_slots[k] {
            rec_slice[layout.desc.slots[nn].offset] = nn_val;
            set_record_valid(&layout.desc, rec_slice, nn);
        }
    }
    if row.null_bits != 0 {
        set_record_null_seen(&layout.desc, rec_slice);
    }
    t1.push(rec_slice, sink)
}

/// Emits one declined single- or multi-key code window directly through `T1::push`.
fn push_declined_window_rows(
    layout: &EngineCountLayout,
    part_id: u32,
    key_wins: &[crate::oracle::engine::front_light::CodeKeyWindow<'_>],
    rows: usize,
    t1: &mut crate::oracle::engine::t1::T1<'_>,
    sink: &mut impl crate::oracle::engine::t1::BlockSink,
) -> DataFusionResult<()> {
    use crate::oracle::engine::front_light::{CodeFingerprints, DictEntryValidity, MAX_LIGHT_KEYS};

    let nkeys = key_wins.len();
    let mut keys = [0_u64; MAX_LIGHT_KEYS * 2 + 1];
    let mut row_codes = [0_u32; MAX_LIGHT_KEYS];
    for row in 0..rows {
        keys[..layout.desc.key_words].fill(0);
        let mut null_bits = 0_u64;
        for (k, kw) in key_wins.iter().enumerate() {
            let row_valid = match kw.validity {
                vortex::encodings::fastlanes::TileValidity::AllValid => true,
                vortex::encodings::fastlanes::TileValidity::AllNull => false,
                vortex::encodings::fastlanes::TileValidity::Mask(mask) => mask[row],
            };
            let code = kw.codes[row];
            let dv = match &kw.dict_validity {
                DictEntryValidity::AllValid => true,
                DictEntryValidity::ArcMask(m) => m.get(code as usize).copied().unwrap_or(false),
            };
            let valid = row_valid && {
                if (code as usize) >= kw.dict_len {
                    return Err(DataFusionError::Execution(format!(
                        "declined dict code {code} exceeds dict_len {}",
                        kw.dict_len
                    )));
                }
                dv && kw.fingerprints.is_dict_entry_valid(code)
            };
            if valid {
                row_codes[k] = code;
                let fp = match &kw.fingerprints {
                    CodeFingerprints::Binding(b) => b.fingerprint(code),
                    #[cfg(test)]
                    CodeFingerprints::ArcSlice(s) => s.get(code as usize).copied(),
                }
                .ok_or_else(|| {
                    DataFusionError::Execution(format!("missing fingerprint for code {code}"))
                })?;
                keys[2 * k] = fp[0];
                keys[2 * k + 1] = fp[1];
            } else {
                null_bits |= 1_u64 << k;
            }
        }
        keys[2 * nkeys] = null_bits;
        let row_rec = EngineRowWrite {
            part_id,
            keys: &keys[..layout.desc.key_words],
            null_bits,
            codes: &row_codes[..nkeys],
            count: 1,
        };
        push_engine_row_rec(layout, &row_rec, t1, sink)?;
    }
    Ok(())
}

/// Worker-local pre-allocated `T1`, [`FrontLight`], lane, and [`BlockStore`] state.
struct WorkerEngineScratch {
    reservations: [FusedReservation; 2],
    t1_buf: Vec<u64>,
    front_buf: Vec<u64>,
    lane: crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage,
    store: crate::oracle::engine::block_store::BlockStore,
}

/// Reserves worker-local `T1`, [`FrontLight`], lane, and [`BlockStore`] buffers.
///
/// # Errors
///
/// Propagates reservation refusals from the query memory pool.
fn alloc_worker_engine_scratch(
    worker_idx: usize,
    shared: &FrontLightScanShared,
) -> DataFusionResult<WorkerEngineScratch> {
    use crate::oracle::engine::block_store::BlockStore;
    use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;

    let (t1_buf, t1_res) = shared.slab_depot.checkout_scratch(
        shared.t1_words,
        &format!("FusedDictGroupExec[t1:{worker_idx}]"),
        &shared.pool,
    )?;
    let (front_buf, front_res) = shared.slab_depot.checkout_scratch(
        shared.front_words,
        &format!("FusedDictGroupExec[front:{worker_idx}]"),
        &shared.pool,
    )?;

    let lane = PreparedLaneStorage::try_new(None)?;
    let block_res = FusedReservation::new(
        format!("FusedDictGroupExec[blocks:{worker_idx}]"),
        &shared.pool,
    );
    let parts = 1_usize << shared.pbits;
    let store = BlockStore::with_depot(
        parts,
        shared.layout.desc.words,
        block_res,
        Some(Arc::clone(&shared.slab_depot)),
    )?;
    Ok(WorkerEngineScratch {
        reservations: [t1_res, front_res],
        t1_buf,
        front_buf,
        lane,
        store,
    })
}

/// Executes one parallel [`FrontLight`] scan worker over claimed [`Morsel`]s.
///
/// # Errors
///
/// Propagates reservation refusals, cancellation, decode errors, or `T1` errors.
async fn run_front_light_scan_worker(
    worker_idx: usize,
    seed: GroupedWorkerSeed,
    shared: Arc<FrontLightScanShared>,
) -> DataFusionResult<FrontLightWorkerOutput> {
    use crate::oracle::engine::front_light::FrontLight;
    use crate::oracle::engine::t1::T1;
    use crate::oracle::vortex_scan::prepared_lanes::TILE_ROWS;

    #[cfg(test)]
    let _worker_guard = shared.scheduler.enter_worker();
    let mut scratch = alloc_worker_engine_scratch(worker_idx, &shared)?;

    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        wait_worker_barrier(barrier, shared.cancel.as_ref()).await?;
    }

    let t1 = T1::try_open(&mut scratch.t1_buf, &shared.layout.desc, shared.t1_plan)?;
    let front = FrontLight::try_open(&mut scratch.front_buf, shared.layout.front_plan.clone())?;
    let ctx = shared.vortex_source.vortex_session().create_execution_ctx();
    let nkeys = shared.key_scan_cols.len();
    let mut worker = FrontLightWorkerState {
        shared: &shared,
        t1,
        front,
        store: scratch.store,
        lane: scratch.lane,
        ctx,
        dict_cache: HashMap::new(),
        tuple_part_cache: HashMap::new(),
        local_parts: Vec::new(),
        fl_code_counter: LocalCodeCounter::new(),
        fl_counter_res: FusedReservation::new(
            format!("FusedDictGroupExec[fl_local_cnt:{worker_idx}]"),
            &shared.pool,
        ),
        local_fp_fold: LocalFrontLightFpFold::new(),
        active_front_id_key: None,
        fc_scratch: None,
        scan_counts: WorkerScanCounts::default(),
        segments_scanned: 0,
        input_rows: 0,
        null_rows: 0,
        multi_u32_scratch: vec![[0_u32; TILE_ROWS]; nkeys],
        multi_mask_scratch: vec![[false; TILE_ROWS]; nkeys],
    };

    let mut cursor = GroupedMorselCursor::new(
        worker_idx,
        seed,
        Arc::clone(&shared.scheduler),
        Arc::clone(&shared.scan_pool),
        shared.parallel_row_range,
    );
    let mut scan_counts = WorkerScanCounts::default();
    cursor
        .drain_all(
            &shared.vortex_source,
            &shared.object_store,
            &shared.file_scan_config,
            shared.cancel.as_ref(),
            &mut scan_counts,
            |batch| worker.consume_scan_batch(batch),
        )
        .await?;
    worker.flush_local_code_counter()?;
    worker.scan_counts = scan_counts;
    record_worker_substrate_metrics(&shared, &worker);

    let FrontLightWorkerState {
        mut t1,
        front,
        mut store,
        local_parts,
        mut fl_counter_res,
        mut local_fp_fold,
        fc_scratch,
        null_rows,
        ..
    } = worker;
    local_fp_fold.release();
    drop((local_fp_fold, fc_scratch));
    let _ = fl_counter_res.sync_exact(0);
    drop(fl_counter_res);
    front.finish(&mut t1, &mut store)?;
    t1.finish(&mut store)?;
    let [t1_res, front_res] = scratch.reservations;
    shared.slab_depot.checkin(scratch.front_buf, front_res);
    shared.slab_depot.checkin(scratch.t1_buf, t1_res);
    Ok(FrontLightWorkerOutput {
        store,
        parts: local_parts,
        null_rows,
    })
}

/// Publishes one finished worker's scan substrate counters.
fn record_worker_substrate_metrics(
    shared: &FrontLightScanShared,
    worker: &FrontLightWorkerState<'_>,
) {
    if worker.segments_scanned > 0 {
        #[cfg(test)]
        if let Some(active) = &shared.active_workers {
            active.fetch_add(1, Ordering::Relaxed);
        }
    }
    let Some(ref substrate) = shared.substrate else {
        return;
    };
    substrate.files_opened.add(worker.scan_counts.files_opened);
    substrate.scans_built.add(worker.scan_counts.scans_built);
    GROUPED_EXEC_SCANS_BUILT.fetch_add(
        u64::try_from(worker.scan_counts.scans_built).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    substrate.segments_scanned.add(worker.segments_scanned);
    substrate.bytes_read.add(worker.scan_counts.bytes_read);
    substrate.input_rows.add(worker.input_rows);
}

use crate::oracle::fused::distinct_exec::merge::CombinedBlockStores;

/// Surviving folded group candidate carried from [`OwnerFold`] into Top-K
/// boundary tie selection and final Arrow output rendering.
#[derive(Clone)]
struct EngineCandidateRow {
    is_null: bool,
    count_star: u64,
    count_nonnull: u64,
    sort_cnt: u64,
    rep: crate::oracle::engine::key::CodeRepresentative,
    resolved_bytes: Option<Vec<u8>>,
}

/// Shared immutable inputs for parallel [`OwnerFold`] partition merge workers.
struct EngineMergeShared {
    stores: Vec<crate::oracle::engine::block_store::BlockStore>,
    parts_by_id: Vec<Option<RetainedPartSource>>,
    layout: Arc<EngineCountLayout>,
    spec: Arc<FusedDictGroupSpec>,
    pbits: u8,
    top_k: Option<DictTopKSpec>,
    global_floor: Option<RadixTopKGlobalFloor>,
    next_part: AtomicUsize,
    cancel: CancellationToken,
    cancel_flag: crate::oracle::engine::topk::CancelFlag,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    work_diag: Option<DictWorkDiagnosticCounts>,
    #[cfg(test)]
    render_metrics: Option<Arc<TopKRenderMetrics>>,
}

/// Selects bounded [`ResultForm::CountTopK`] inside [`OwnerFold`] when the
/// query uses descending count ordering with compatible `HAVING`, no secondary
/// key tie-break, and `limit > 0`; otherwise preserves [`ResultForm::Runs`].
fn front_light_result_form(
    shared: &EngineMergeShared,
    est: usize,
) -> crate::oracle::engine::region::ResultForm {
    use crate::oracle::engine::region::ResultForm;
    let Some(tk) = shared.top_k else {
        return ResultForm::Runs;
    };
    if tk.limit == 0
        || tk.key_tie_break.is_some()
        || shared
            .layout
            .having_count_agg_offset
            .is_some_and(|off| off != shared.layout.sort_count_agg_offset)
    {
        return ResultForm::Runs;
    }
    let count_slot = match shared.spec.aggs.get(tk.count_agg_idx) {
        Some(DictGroupAggKind::CountSameCol) => {
            shared.layout.nonnull_count_slot.unwrap_or(shared.layout.count_slot)
        }
        _ => shared.layout.count_slot,
    };
    ResultForm::CountTopK {
        k: tk.limit.min(est.max(1)),
        count_slot,
    }
}

/// Folds one non-empty radix partition via [`OwnerFold`] and appends Top-K
/// candidates or an emitted batch to `out`.
///
/// # Errors
///
/// Propagates memory-pool refusal, fold errors, or Arrow build errors.
fn fold_engine_partition(
    (worker_idx, part_idx, est): (usize, usize, usize),
    combined: &CombinedBlockStores<'_>,
    shared: &EngineMergeShared,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    reusable_region: &mut Option<crate::oracle::engine::region::OwnerRegion>,
    out: &mut MergeWorkerOut<EngineCandidateRow>,
) -> DataFusionResult<()> {
    use crate::oracle::engine::FoldDesc;
    use crate::oracle::engine::owner::{fold_one_round_with_recovery_reusing, owned_result_records};
    use crate::oracle::engine::region::{GroupKeyKind, OwnerPlan};
    use crate::oracle::engine::topk::{KeyTieCmp, KeyWordOrder};

    let result_form = front_light_result_form(shared, est);
    let owner_plan = OwnerPlan {
        fold: FoldDesc::ordinary(shared.layout.desc.clone()),
        group_key: GroupKeyKind::Bytes,
        groups: est.max(64),
        rows: None,
        pbits: shared.pbits,
        result: result_form,
        dense: None,
        owners: 1,
        table_cap_override: None,
        key_cmp: Some(KeyTieCmp::uniform(
            KeyWordOrder::Fingerprint128,
            (shared.layout.desc.key_words > 2).then_some(2),
        )),
    };
    let part_u32 = u32::try_from(part_idx).unwrap_or(u32::MAX);
    let rw = shared.layout.desc.words;
    let mut pending_rows: Option<ReservedCandidates<EngineCandidateRow>> = None;
    fold_one_round_with_recovery_reusing(
        "FusedDictGroupExec[owner]",
        &owner_plan,
        combined,
        &[part_u32],
        (&shared.pool, &shared.cancel),
        reusable_region,
        |words| {
            let (rec_words, dropped) = owned_result_records(words, result_form, rw);
            #[cfg(test)]
            if dropped > 0
                && let Some(metrics) = &shared.render_metrics
            {
                metrics.globally_eliminated_candidates.fetch_add(dropped, Ordering::Relaxed);
            }
            let _ = dropped;
            if rec_words.is_empty() {
                return Ok(());
            }
            if let Some(tk) = shared.top_k {
                return extract_partition_top_k_candidates(
                    rec_words,
                    shared,
                    tk,
                    &mut out.candidates,
                );
            }
            let (rows, _) = collect_partition_candidates(rec_words, shared, 0)?;
            if !rows.rows.is_empty() {
                pending_rows = Some(rows);
            }
            Ok(())
        },
    )?;
    if let Some(mut rows) = pending_rows {
        let label = format!("FusedDictGroupExec[part_batch:{worker_idx}:{part_idx}]");
        let mut res = FusedReservation::new(label, &shared.pool);
        let batch = match build_engine_output_batch(&mut rows.rows, shared, fc_scratch, &mut res, false) {
            Ok(b) => b,
            Err(DataFusionError::ResourcesExhausted(_)) if reusable_region.is_some() => {
                *reusable_region = None;
                build_engine_output_batch(&mut rows.rows, shared, fc_scratch, &mut res, false)?
            }
            Err(e) => return Err(e),
        };
        drop(rows);
        out.batches.push(batch);
        out.batch_res.push(res);
    }
    Ok(())
}

/// Executes one parallel merge worker claiming radix partitions and
/// folding each via [`OwnerFold`].
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, fold errors, or Arrow build errors.
fn run_engine_merge_worker(
    worker_idx: usize,
    shared: Arc<EngineMergeShared>,
) -> DataFusionResult<MergeWorkerOut<EngineCandidateRow>> {
    use crate::oracle::engine::owner::PartitionInput as _;

    let combined = CombinedBlockStores { stores: &shared.stores };
    let mut fc_scratch = None;
    let mut reusable_region = None;
    let num_parts = 1_usize << shared.pbits;
    let mut out = MergeWorkerOut::new("FusedDictGroupExec[engine_worker_cand]", &shared.pool);
    loop {
        shared.cancel_flag.check_boundary()?;
        let part_idx = shared.next_part.fetch_add(1, Ordering::Relaxed);
        if part_idx >= num_parts {
            break;
        }
        let part_u32 = u32::try_from(part_idx).unwrap_or(u32::MAX);
        let est = combined.estimated_records(part_u32);
        if est == 0 {
            continue;
        }
        fold_engine_partition(
            (worker_idx, part_idx, est),
            &combined,
            &shared,
            &mut fc_scratch,
            &mut reusable_region,
            &mut out,
        )?;
    }
    Ok(out)
}

/// Extracts post-`HAVING` and post-`floor` [`EngineCandidateRow`]s from `run_words`
/// under a query-owned [`FusedReservation`], polling cancellation every `1,024` steps.
///
/// # Errors
///
/// Propagates cancellation or memory-pool refusal.
fn collect_partition_candidates(
    run_words: &[u64],
    shared: &EngineMergeShared,
    floor: u64,
) -> DataFusionResult<(ReservedCandidates<EngineCandidateRow>, usize)> {
    use crate::oracle::engine::key::CodeRepresentative;
    use crate::oracle::engine::topk::CANCEL_POLL_INTERVAL;

    let count_off = shared.layout.desc.slots[shared.layout.count_slot].offset;
    let rep_off = shared.layout.desc.slots[shared.layout.rep_slot].offset;
    let nn_off = shared
        .layout
        .nonnull_count_slot
        .map_or(count_off, |s| shared.layout.desc.slots[s].offset);
    let rw = shared.layout.desc.words;
    let mut candidates =
        ReservedCandidates::new("FusedDictGroupExec[part_candidates]", &shared.pool);
    let mut eliminated = 0_usize;
    for (idx, rec) in run_words.chunks_exact(rw).enumerate() {
        if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
            shared.cancel_flag.check_hot(idx)?;
        }
        if let Some(having_off) = shared.layout.having_count_agg_offset
            && rec[having_off] < shared.layout.having_min_count
        {
            eliminated += 1;
            continue;
        }
        let sort_cnt = rec[shared.layout.sort_count_agg_offset];
        if sort_cnt < floor {
            eliminated += 1;
            continue;
        }
        candidates.push(
            EngineCandidateRow {
                is_null: shared.layout.desc.key_words > 2 && rec[2] != 0,
                count_star: rec[count_off],
                count_nonnull: rec[nn_off],
                sort_cnt,
                rep: CodeRepresentative::from_word(rec[rep_off]),
                resolved_bytes: None,
            },
            "front_light partition candidates",
        )?;
    }
    Ok((candidates, eliminated))
}

/// Extracts surviving partition Top-K candidates (keeping boundary ties and
/// raising `shared.global_floor` monotonically) before dropping `OwnedOutput`.
///
/// # Errors
///
/// Propagates cancellation or memory-pool refusal.
fn extract_partition_top_k_candidates(
    run_words: &[u64],
    shared: &EngineMergeShared,
    tk: DictTopKSpec,
    dst: &mut ReservedCandidates<EngineCandidateRow>,
) -> DataFusionResult<()> {
    let mut floor = shared.global_floor.as_ref().map_or(0, RadixTopKGlobalFloor::floor);
    if let Some(having_off) = shared.layout.having_count_agg_offset
        && having_off == shared.layout.sort_count_agg_offset
    {
        floor = floor.max(shared.layout.having_min_count);
    }
    let (mut part_rows, mut eliminated) = collect_partition_candidates(run_words, shared, floor)?;
    if part_rows.rows.len() > tk.limit {
        part_rows
            .rows
            .sort_unstable_by_key(|r| std::cmp::Reverse(r.sort_cnt));
        let cutoff = part_rows.rows[tk.limit - 1].sort_cnt;
        let keep_end = part_rows.rows.partition_point(|r| r.sort_cnt >= cutoff);
        eliminated += part_rows.rows.len() - keep_end;
        part_rows.rows.truncate(keep_end);
    }
    let _ = eliminated;
    #[cfg(test)]
    if let Some(metrics) = &shared.render_metrics
        && eliminated > 0
    {
        metrics
            .globally_eliminated_candidates
            .fetch_add(eliminated, Ordering::Relaxed);
    }
    observe_reserved_top_k_counts(
        shared.global_floor.as_ref(),
        &part_rows.rows,
        |r| r.sort_cnt,
        &shared.cancel,
        &shared.pool,
        "FusedDictGroupExec[engine_floor_counts]",
    )?;
    dst.absorb(part_rows, "front_light worker candidates")
}

/// Compares two resolved candidate keys under SQL `(key_desc, nulls_first)`.
fn cmp_sql_key_tie(
    a: &EngineCandidateRow,
    b: &EngineCandidateRow,
    (key_desc, nulls_first): (bool, bool),
) -> std::cmp::Ordering {
    match (a.is_null, b.is_null) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => if nulls_first { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater },
        (false, true) => if nulls_first { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Less },
        (false, false) => {
            let (ab, bb) = (a.resolved_bytes.as_deref().unwrap_or(&[]), b.resolved_bytes.as_deref().unwrap_or(&[]));
            if key_desc { bb.cmp(ab) } else { ab.cmp(bb) }
        }
    }
}

/// `(source_tag, dict_tag, ptr_addr, dict_len)` key grouping parts by retained source.
type BatchSourceKey = (u8, u8, usize, usize);
/// `(source_key, code, part_id, row_idx)` tuple sorted for batched resolution.
type BatchResolveWork = (BatchSourceKey, u32, usize, usize);
/// Previously resolved `(source_key, code, first_row_idx)` for intra-batch dedup.
type PrevResolvedKey = (BatchSourceKey, u32, Option<usize>);

/// Batch-resolves unresolved non-null [`EngineCandidateRow`] payloads by
/// grouping representatives by retained dictionary source identity and sorting
/// by ascending code, reusing `fc_scratch` and deduplicating repeated
/// `(source_key, code)` resolutions.
///
/// # Errors
///
/// Propagates missing part sources, memory-pool refusals, or decode errors.
fn resolve_candidate_rows_batched(
    rows: &mut [EngineCandidateRow],
    parts_by_id: &[Option<RetainedPartSource>],
    scratch: &mut Vec<u8>,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    #[cfg(test)] render_metrics: Option<&TopKRenderMetrics>,
    out_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    let mut work: Vec<BatchResolveWork> = Vec::new();
    for (row_idx, row) in rows.iter().enumerate() {
        if row.is_null || row.resolved_bytes.is_some() {
            continue;
        }
        let part_id = row.rep.part() as usize;
        let code = row.rep.code();
        let Some(Some(source)) = parts_by_id.get(part_id) else {
            return Err(DataFusionError::Internal(format!(
                "missing retained part source {part_id} for code {code}"
            )));
        };
        work.push((source.batch_source_key(part_id), code, part_id, row_idx));
    }
    if work.is_empty() {
        return Ok(());
    }
    work.sort_unstable_by_key(|&(src_key, code, _, row_idx)| (src_key, code, row_idx));
    let mut prev: Option<PrevResolvedKey> = None;
    for (src_key, code, part_id, row_idx) in work {
        if let Some((p_src, p_code, p_row)) = prev
            && p_src == src_key
            && p_code == code
        {
            match p_row {
                None => rows[row_idx].is_null = true,
                Some(src_row) => {
                    let (lo, hi) = if src_row < row_idx {
                        let (l, r) = rows.split_at_mut(row_idx);
                        (&l[src_row], &mut r[0])
                    } else {
                        let (l, r) = rows.split_at_mut(src_row);
                        (&r[0], &mut l[row_idx])
                    };
                    hi.resolved_bytes.clone_from(&lo.resolved_bytes);
                }
            }
            continue;
        }
        let source = parts_by_id[part_id].as_ref().expect("checked");
        let cur_res = out_res.reserved();
        let resolved = source.resolve_bytes_into(
            code,
            scratch,
            fc_scratch,
            #[cfg(test)]
            render_metrics,
            &mut |need| out_res.sync(cur_res.saturating_add(need)),
        )?;
        match resolved {
            Some(ResolvedPartBytes::Borrowed(bytes)) => {
                rows[row_idx].resolved_bytes = Some(bytes.to_vec());
                prev = Some((src_key, code, Some(row_idx)));
            }
            Some(ResolvedPartBytes::Scratch) => {
                rows[row_idx].resolved_bytes = Some(scratch.clone());
                prev = Some((src_key, code, Some(row_idx)));
            }
            None => {
                rows[row_idx].is_null = true;
                prev = Some((src_key, code, None));
            }
        }
    }
    Ok(())
}

/// Materializes `rows` into one Arrow [`RecordBatch`] charged onto `out_res`.
///
/// # Errors
///
/// Propagates reservation refusals, dictionary decode errors, or Arrow build errors.
fn build_engine_output_batch(
    rows: &mut [EngineCandidateRow],
    shared: &EngineMergeShared,
    fc_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    out_res: &mut FusedReservation,
    count_payload_metrics: bool,
) -> DataFusionResult<RecordBatch> {
    use arrow::array::{ArrayRef as ArrowArrayRef, Int64Array};

    if rows.is_empty() {
        return Ok(RecordBatch::new_empty(Arc::clone(
            &shared.spec.output_schema,
        )));
    }
    let mut scratch = Vec::new();
    resolve_candidate_rows_batched(
        rows,
        &shared.parts_by_id,
        &mut scratch,
        fc_scratch,
        #[cfg(test)]
        shared.render_metrics.as_deref(),
        out_res,
    )?;
    let aggs_bytes = rows
        .len()
        .saturating_mul(shared.spec.aggs.len() * size_of::<i64>());
    let mut total_payload = 0_usize;
    for r in rows.iter() {
        if !r.is_null {
            total_payload =
                total_payload.saturating_add(r.resolved_bytes.as_ref().map_or(0, Vec::len));
            if count_payload_metrics {
                if let Some(diag) = shared.work_diag.as_ref() {
                    diag.deferred_materializations.add(1);
                }
                #[cfg(test)]
                if let Some(metrics) = &shared.render_metrics {
                    metrics
                        .output_payload_renderings
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
    out_res.sync(
        total_payload
            .saturating_add(aggs_bytes)
            .saturating_add(rows.len() * 8),
    )?;
    let key_col = build_engine_key_col_from_fn(
        rows.len(),
        &shared.spec.key_output_type,
        total_payload,
        |i| (!rows[i].is_null).then(|| rows[i].resolved_bytes.as_deref().unwrap_or(&[])),
    )?;
    let mut cols: Vec<ArrowArrayRef> = Vec::with_capacity(1 + shared.spec.aggs.len());
    cols.push(key_col);
    for agg in &shared.spec.aggs {
        let vals: Vec<i64> = rows
            .iter()
            .map(|r| {
                let raw = match agg {
                    DictGroupAggKind::CountStar => r.count_star,
                    DictGroupAggKind::CountSameCol => r.count_nonnull,
                    _ => 0,
                };
                i64::try_from(raw)
                    .map_err(|_| DataFusionError::Execution("group count overflows i64".to_owned()))
            })
            .collect::<DataFusionResult<_>>()?;
        cols.push(Arc::new(Int64Array::from(vals)));
    }
    let batch = RecordBatch::try_new(Arc::clone(&shared.spec.output_schema), cols)?;
    out_res.sync_exact(batch.get_array_memory_size())?;
    Ok(batch)
}

#[cfg(test)]
fn reduce_and_emit_engine_top_k(
    candidates: Vec<EngineCandidateRow>,
    shared: &EngineMergeShared,
    tk: DictTopKSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    let cand = ReservedCandidates { rows: candidates, res: FusedReservation::new("test_cand", pool) };
    reduce_and_emit_engine_top_k_reserved(cand, shared, tk, pool)
}

/// Applies late global Top-K tie resolution ONLY on boundary-tied candidates,
/// sorts final winners, and renders `<= tk.limit` rows via batched dictionary
/// decoding.
///
/// # Errors
///
/// Propagates cancellation, memory refusal, or string resolution errors.
fn reduce_and_emit_engine_top_k_reserved(
    mut candidates: ReservedCandidates<EngineCandidateRow>,
    shared: &EngineMergeShared,
    tk: DictTopKSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    if candidates.rows.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(
            &shared.spec.output_schema,
        )));
    }
    candidates
        .rows
        .sort_unstable_by_key(|r| std::cmp::Reverse(r.sort_cnt));
    let mut fc_scratch = None;
    let mut scratch = Vec::new();
    let mut out_res = FusedReservation::new("FusedDictGroupExec[engine_topk_out]", pool);

    if candidates.rows.len() > tk.limit {
        let cutoff = candidates.rows[tk.limit - 1].sort_cnt;
        let tie_start = candidates.rows.partition_point(|c| c.sort_cnt > cutoff);
        let tie_end = candidates.rows.partition_point(|c| c.sort_cnt >= cutoff);
        let pruned = candidates.rows.len() - tie_end;
        #[cfg(test)]
        if let Some(metrics) = &shared.render_metrics
            && pruned > 0
        {
            metrics
                .globally_eliminated_candidates
                .fetch_add(pruned, Ordering::Relaxed);
        }
        let _ = pruned;
        candidates.rows.truncate(tie_end);
        if tie_end > tk.limit
            && let Some(tie_order) = tk.key_tie_break
        {
            let boundary = &mut candidates.rows[tie_start..tie_end];
            resolve_candidate_rows_batched(
                boundary,
                &shared.parts_by_id,
                &mut scratch,
                &mut fc_scratch,
                #[cfg(test)]
                shared.render_metrics.as_deref(),
                &mut out_res,
            )?;
            #[cfg(test)]
            if let Some(metrics) = &shared.render_metrics {
                let n = boundary.iter().filter(|r| !r.is_null).count();
                metrics.tie_comparison_decodes.fetch_add(n, Ordering::Relaxed);
            }
            boundary.sort_by(|a, b| cmp_sql_key_tie(a, b, tie_order));
        }
        candidates.rows.truncate(tk.limit);
    }

    if let Some(tie_order) = tk.key_tie_break {
        resolve_candidate_rows_batched(
            &mut candidates.rows,
            &shared.parts_by_id,
            &mut scratch,
            &mut fc_scratch,
            #[cfg(test)]
            shared.render_metrics.as_deref(),
            &mut out_res,
        )?;
        candidates.rows.sort_by(|a, b| {
            b.sort_cnt
                .cmp(&a.sort_cnt)
                .then_with(|| cmp_sql_key_tie(a, b, tie_order))
        });
    }

    let batch = build_engine_output_batch(
        &mut candidates.rows,
        shared,
        &mut fc_scratch,
        &mut out_res,
        true,
    )?;
    drop(fc_scratch);
    drop(candidates);
    Ok(RetainedBatches::single(batch, out_res))
}

/// Collects results from `join`, cancelling siblings and draining on cancel or error.
async fn collect_engine_join<T: 'static>(
    join: &mut JoinSet<DataFusionResult<T>>,
    wait_cancel: &CancellationToken,
    abort_cancel: &CancellationToken,
    label: &str,
    mut on_ok: impl FnMut(T) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    while let Some(joined) = tokio::select! {
        biased;
        () = wait_cancel.cancelled() => {
            abort_cancel.cancel();
            abort_and_drain_join_set(join).await;
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = join.join_next() => res,
    } {
        let res = match joined {
            Ok(Ok(out)) => on_ok(out),
            Ok(Err(err)) => Err(err),
            Err(join_err) => Err(DataFusionError::Execution(format!("{label}: {join_err}"))),
        };
        if let Err(err) = res {
            abort_cancel.cancel();
            abort_and_drain_join_set(join).await;
            return Err(err);
        }
    }
    Ok(())
}

/// Joins spawned [`FrontLight`] scan workers and merges their `(store, parts)` results.
async fn join_front_light_scan_workers(
    mut scan_join: JoinSet<DataFusionResult<FrontLightWorkerOutput>>,
    exec_cancel: &CancellationToken,
    worker_count: usize,
) -> DataFusionResult<(
    Vec<crate::oracle::engine::block_store::BlockStore>,
    Vec<(u32, WorkerPartEntry)>,
    u64,
)> {
    let mut stores = Vec::with_capacity(worker_count);
    let mut all_parts = Vec::new();
    let mut null_rows = 0_u64;
    collect_engine_join(
        &mut scan_join,
        exec_cancel,
        exec_cancel,
        "front_light worker join error",
        |out| {
            stores.push(out.store);
            all_parts.extend(out.parts);
            null_rows = null_rows.saturating_add(out.null_rows);
            Ok(())
        },
    )
    .await?;
    Ok((stores, all_parts, null_rows))
}

/// Joins parallel [`OwnerFold`] partition merge workers and returns merged outputs.
///
/// # Errors
///
/// Propagates cancellation, memory-pool refusal, worker fold errors, or join errors.
async fn run_engine_merge_phase(
    merge_shared: Arc<EngineMergeShared>,
    merge_workers: usize,
    exec_cancel: &CancellationToken,
) -> DataFusionResult<MergeWorkerOut<EngineCandidateRow>> {
    let mut merge_join = JoinSet::new();
    for m_idx in 0..merge_workers {
        let s = Arc::clone(&merge_shared);
        merge_join.spawn(async move { run_engine_merge_worker(m_idx, s) });
    }
    let mut merged = MergeWorkerOut::new("FusedDictGroupExec[engine_candidates]", &merge_shared.pool);
    collect_engine_join(
        &mut merge_join,
        exec_cancel,
        &merge_shared.cancel,
        "front_light merge join error",
        |out| merged.absorb_worker(out, "front_light merge candidates"),
    )
    .await?;
    Ok(merged)
}

/// Coalesces small non-Top-K partition batches into one [`RetainedBatches`] output.
///
/// # Errors
///
/// Propagates Top-K reduction, Arrow concat, or memory reservation errors.
fn finalize_engine_batches(
    ctx: &DictGroupScanCtx,
    merged: MergeWorkerOut<EngineCandidateRow>,
    merge_shared: &EngineMergeShared,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    if let Some(tk) = ctx.top_k {
        return reduce_and_emit_engine_top_k_reserved(merged.candidates, merge_shared, tk, pool);
    }
    if merged.batches.is_empty() {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    }
    if merged.batches.len() == 1 {
        return Ok(RetainedBatches::from_parts(merged.batches, merged.batch_res));
    }
    let total_rows: usize = merged.batches.iter().map(RecordBatch::num_rows).sum();
    if total_rows <= 8_192 {
        let out_batch = arrow::compute::concat_batches(&ctx.spec.output_schema, &merged.batches)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        let bytes = out_batch.get_array_memory_size();
        drop(merged);
        let mut out_res = FusedReservation::new("FusedDictGroupExec[out]", pool);
        out_res.sync(bytes)?;
        Ok(RetainedBatches::from_parts(vec![out_batch], vec![out_res]))
    } else {
        Ok(RetainedBatches::from_parts(merged.batches, merged.batch_res))
    }
}

/// Prepares worker seeds, spawns [`FrontLight`] workers, and collects raw parts.
async fn launch_front_light_workers(
    req: FrontLightScanReq,
    layout: Arc<EngineCountLayout>,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    scan_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    #[cfg(test)] spawned_workers: Option<&AtomicUsize>,
) -> DataFusionResult<Option<RawFrontLightWorkersOut>> {
    let Some(PreparedFrontLightSeeds {
        scheduler,
        scan_pool,
        parallel_row_range,
        bundle,
        t1_plan,
        pbits,
        t1_words,
        front_words,
    }) = prepare_front_light_seeds(
        &req.file_scan_config,
        &req.vortex_source,
        object_store,
        &layout,
        target_partitions,
        req.use_plan_phase,
        pool,
    )?
    else {
        return Ok(None);
    };
    #[cfg(test)]
    if let Some(counter) = spawned_workers {
        counter.store(bundle.seeds.len(), Ordering::Relaxed);
    }
    let shared_scan = Arc::new(FrontLightScanShared {
        scheduler,
        scan_pool,
        parallel_row_range,
        vortex_source: req.vortex_source,
        file_scan_config: req.file_scan_config,
        key_scan_cols: req.key_scan_cols,
        key_fields: req.key_fields,
        layout,
        object_store: Arc::clone(object_store),
        cancel: Some(scan_cancel.clone()),
        work_diag: req.work_diag,
        substrate: req.substrate,
        pool: Arc::clone(pool),
        next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        allow_fp_only: req.allow_fp_only,
        t1_plan,
        pbits,
        t1_words,
        front_words,
        slab_depot: crate::oracle::engine::block_store::SlabDepot::new(),
        #[cfg(test)]
        worker_barrier: req.worker_barrier,
        #[cfg(test)]
        active_workers: req.active_workers,
    });
    let worker_count = bundle.seeds.len();
    let next_part_id = Arc::clone(&shared_scan.next_part_id);
    let mut scan_join = JoinSet::new();
    for (worker_idx, seed) in bundle.seeds {
        scan_join.spawn(run_front_light_scan_worker(worker_idx, seed, Arc::clone(&shared_scan)));
    }
    let (stores, parts, null_rows) = join_front_light_scan_workers(scan_join, scan_cancel, worker_count).await?;
    drop((shared_scan, bundle.reservation));
    let total_parts = usize::try_from(next_part_id.load(Ordering::Relaxed)).unwrap_or(0);
    Ok(Some(RawFrontLightWorkersOut { stores, pbits, total_parts, parts, null_rows }))
}

/// Runs the parallel [`FrontLight`] scan phase for single-key queries.
async fn run_front_light_scan_phase(
    ctx: &DictGroupScanCtx,
    filtered_config: &FileScanConfig,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    exec_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    allow_fp_only: bool,
) -> DataFusionResult<Option<FrontLightScanPhaseOutput>> {
    let scan_cancel = exec_cancel.child_token();
    let layout = Arc::new(EngineCountLayout::try_new_with_config(
        &ctx.spec,
        filtered_config,
        ctx.top_k,
        ctx.having_count_floor,
        Some(scan_cancel.clone()),
    )?);
    let req = FrontLightScanReq {
        vortex_source: Arc::clone(&ctx.spec.vortex_source),
        file_scan_config: filtered_config.clone(),
        key_scan_cols: vec![ctx.spec.source_scan_col],
        key_fields: vec![Arc::clone(&ctx.spec.source_field)],
        work_diag: ctx.work_diag.clone(),
        substrate: Some(ctx.substrate.clone()),
        allow_fp_only,
        use_plan_phase: true,
        #[cfg(test)]
        worker_barrier: ctx.test_hooks.as_ref().and_then(|h| h.worker_barrier.clone()),
        #[cfg(test)]
        active_workers: ctx.test_hooks.as_ref().map(|h| Arc::clone(&h.active_workers)),
    };
    let Some(RawFrontLightWorkersOut { stores, pbits, total_parts, parts, null_rows }) = launch_front_light_workers(
        req,
        Arc::clone(&layout),
        object_store,
        target_partitions,
        &scan_cancel,
        pool,
        #[cfg(test)]
        ctx.test_hooks.as_ref().map(|h| h.spawned_workers.as_ref()),
    )
    .await?
    else {
        return Ok(None);
    };
    let parts_by_id = pack_parts_table(total_parts, parts, WorkerPartEntry::into_single);
    Ok(Some(FrontLightScanPhaseOutput { layout, pbits, stores, parts_by_id, null_rows }))
}

/// Runs Phase-1 multi-key [`FrontLight`] + `T1` + [`BlockStore`] ingestion for `VortexAggregateExec`.
///
/// # Errors
///
/// Propagates reservation refusals, cancellation, decode errors, or join errors.
pub(crate) async fn run_multi_key_front_light_scan(
    spec: &MultiKeyFrontLightSpec,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    exec_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<Option<MultiKeyFrontLightScanOutput>> {
    let scan_cancel = exec_cancel.child_token();
    let (layout, agg_slot_indices) = EngineCountLayout::try_new_multi_key(
        &spec.key_scan_cols,
        &spec.agg_key_indices,
        &spec.file_scan_config,
        Some(scan_cancel.clone()),
    )?;
    let layout = Arc::new(layout);
    let req = FrontLightScanReq {
        vortex_source: Arc::clone(&spec.vortex_source),
        file_scan_config: spec.file_scan_config.clone(),
        key_scan_cols: spec.key_scan_cols.clone(),
        key_fields: spec.key_fields.clone(),
        work_diag: None,
        substrate: None,
        allow_fp_only: false,
        use_plan_phase: false,
        #[cfg(test)]
        worker_barrier: None,
        #[cfg(test)]
        active_workers: None,
    };
    let Some(RawFrontLightWorkersOut { stores, total_parts, parts, .. }) = launch_front_light_workers(
        req,
        Arc::clone(&layout),
        object_store,
        target_partitions,
        &scan_cancel,
        pool,
        #[cfg(test)]
        None,
    )
    .await?
    else {
        return Ok(None);
    };
    let parts_by_id = pack_parts_table(total_parts, parts, |e| Some(e.into_multi()));
    Ok(Some(MultiKeyFrontLightScanOutput {
        desc: layout.desc.clone(),
        agg_slot_indices,
        rep_slots: layout.rep_slots.clone(),
        stores,
        parts_table: FrontLightPartTable { parts_by_id },
        groups_est: layout.groups_est,
    }))
}

/// Executes [`FrontLight`] + `T1` + [`BlockStore`] + [`OwnerFold`] end-to-end
/// for direct single-column `COUNT(*)` / `COUNT(col)` queries.
///
/// # Errors
///
/// Propagates reservation refusals, cancellation, decode/fold errors, or join errors.
async fn execute_front_light_count_group(
    ctx: &DictGroupScanCtx,
    filtered_config: &FileScanConfig,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    exec_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<RetainedBatches> {
    let (fc_guard, allow_fp_only) = bind_compact_front_coded_guard(&ctx.spec, false);
    let Some(scan_out) = run_front_light_scan_phase(
        ctx,
        filtered_config,
        object_store,
        target_partitions,
        exec_cancel,
        pool,
        allow_fp_only,
    )
    .await?
    else {
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    };
    let FrontLightScanPhaseOutput {
        layout,
        pbits,
        stores,
        parts_by_id,
        null_rows,
    } = scan_out;
    let num_parts = 1_usize << pbits;

    let mut floor_res = FusedReservation::new("FusedDictGroupExec[engine_floor]", pool);
    let global_floor = if let Some(tk) = ctx.top_k {
        RadixTopKGlobalFloor::try_new_reserved_bounded(tk.limit, usize::MAX, &mut floor_res)?
    } else {
        None
    };
    #[cfg(test)]
    let render_metrics = ctx
        .test_hooks
        .as_ref()
        .map(|h| Arc::clone(&h.compact_render_metrics));
    #[cfg(test)]
    if let Some(ref metrics) = render_metrics {
        metrics.radix_partitions.store(num_parts, Ordering::Relaxed);
    }
    let merge_cancel = exec_cancel.child_token();
    let cancel_flag = crate::oracle::engine::topk::CancelFlag::new(merge_cancel.clone());
    let merge_shared = Arc::new(EngineMergeShared {
        stores,
        parts_by_id,
        layout,
        spec: Arc::clone(&ctx.spec),
        pbits,
        top_k: ctx.top_k,
        global_floor,
        next_part: AtomicUsize::new(0),
        cancel: merge_cancel,
        cancel_flag,
        pool: Arc::clone(pool),
        work_diag: ctx.work_diag.clone(),
        #[cfg(test)]
        render_metrics,
    });
    let merge_workers = target_partitions.clamp(1, num_parts);
    let mut merged = run_engine_merge_phase(Arc::clone(&merge_shared), merge_workers, exec_cancel).await?;
    if null_rows > 0
        && (merge_shared.layout.having_count_agg_offset.is_none()
            || null_rows >= merge_shared.layout.having_min_count)
    {
        let mut null_cand = EngineCandidateRow {
            is_null: true,
            count_star: null_rows,
            count_nonnull: 0,
            sort_cnt: null_rows,
            rep: crate::oracle::engine::key::CodeRepresentative::from_word(
                crate::oracle::engine::MINCODE_NONE,
            ),
            resolved_bytes: None,
        };
        if ctx.top_k.is_some() {
            merged
                .candidates
                .push(null_cand, "front_light null group")?;
        } else {
            let mut null_res = FusedReservation::new("FusedDictGroupExec[null_batch]", pool);
            let mut fc_scratch = None;
            let b = build_engine_output_batch(
                std::slice::from_mut(&mut null_cand),
                &merge_shared,
                &mut fc_scratch,
                &mut null_res,
                false,
            )?;
            merged.batches.push(b);
            merged.batch_res.push(null_res);
        }
    }
    let result = finalize_engine_batches(ctx, merged, &merge_shared, pool)?;
    drop(fc_guard);
    drop(merge_shared);
    drop(floor_res);
    Ok(result)
}

#[cfg(test)]
mod fl_drain_tests {
    use super::*;

    #[test]
    fn test_fl_mid_drain_transition_to_bypass_4w_preserves_records_and_settles_zero() {
        use crate::oracle::engine::{block_store::{BlockStore, SlabDepot}, front_light::FrontLight, key::CodeRepresentative, owner::PartitionInput as _, t1::{T1, T1BypassPolicy, T1Plan}};
        use crate::oracle::vortex_scan::prepared_lanes::PreparedLaneStorage;
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
        use vortex::array::{IntoArray as _, arrays::{PrimitiveArray, VarBinViewArray}, validity::Validity};

        let f = Arc::new(Field::new("k", DataType::Utf8, true));
        let url = datafusion::execution::object_store::ObjectStoreUrl::parse("memory://t").expect("u");
        let src = Arc::new(vortex_datafusion::VortexSource::new(datafusion_datasource::TableSchema::from(Arc::new(Schema::new(vec![Arc::clone(&f)]))), vortex::session::VortexSession::empty()));
        let fsc = datafusion_datasource::file_scan_config::FileScanConfigBuilder::new(url, Arc::clone(&src) as Arc<_>).build();
        let spec = Arc::new(FusedDictGroupSpec {
            file_scan_config: fsc.clone(), vortex_source: src, source_scan_col: 0, source_field: f,
            key_expr: None, key_output_type: DataType::Utf8, aggs: vec![DictGroupAggKind::CountStar],
            output_schema: Arc::new(Schema::new(vec![Field::new("k", DataType::Utf8, true), Field::new("c", DataType::Int64, false)])),
            output_mode: AggregateOutputMode::Final, has_filter: false,
        });
        let lay = Arc::new(EngineCountLayout::try_new_with_config(&spec, &fsc, None, None, None).expect("lay"));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let t1_plan = T1Plan { groups: 16_385, width: 8, pinned_partition_bits: Some(FRONT_LIGHT_PBITS), policy: T1BypassPolicy::default(), ..T1Plan::default() };
        let shared = Arc::new(FrontLightScanShared {
            scheduler: Arc::new(MorselScheduler::new(&fsc, 1)), scan_pool: Arc::new(SharedFileScanPool::empty()),
            parallel_row_range: false, vortex_source: Arc::clone(&spec.vortex_source), file_scan_config: fsc,
            key_scan_cols: vec![0], key_fields: vec![Arc::clone(&spec.source_field)], layout: Arc::clone(&lay),
            object_store: Arc::new(object_store::memory::InMemory::new()), cancel: None, work_diag: None, substrate: None,
            pool: Arc::clone(&pool), next_part_id: Arc::new(std::sync::atomic::AtomicU32::new(0)), allow_fp_only: false,
            t1_plan, pbits: FRONT_LIGHT_PBITS, t1_words: 16_384, front_words: 1_024,
            slab_depot: SlabDepot::new(), worker_barrier: None, active_workers: None,
        });
        let (mut t1_buf, mut ref_buf, mut fl_buf) = (vec![0_u64; 16_384], vec![0_u64; 16_384], vec![0_u64; 1_024]);
        let mut w = FrontLightWorkerState {
            shared: &shared, t1: T1::try_open(&mut t1_buf, &lay.desc, t1_plan).expect("t1"),
            front: FrontLight::try_open(&mut fl_buf, lay.front_plan.clone()).expect("fl"),
            store: BlockStore::new(FRONT_LIGHT_PARTS, lay.desc.words, FusedReservation::new("b", &pool)).expect("bs"),
            lane: PreparedLaneStorage::try_new(Some(FusedReservation::new("l", &pool))).expect("ln"),
            ctx: spec.vortex_source.vortex_session().create_execution_ctx(),
            dict_cache: HashMap::new(), tuple_part_cache: HashMap::new(), local_parts: Vec::new(),
            fl_code_counter: LocalCodeCounter::new(), fl_counter_res: FusedReservation::new("c", &pool),
            local_fp_fold: LocalFrontLightFpFold::new(), active_front_id_key: None, fc_scratch: None,
            scan_counts: WorkerScanCounts::default(), segments_scanned: 0, input_rows: 0, null_rows: 0,
            multi_u32_scratch: vec![[0_u32; 1_024]], multi_mask_scratch: vec![[false; 1_024]],
        };
        let mut st_ref = BlockStore::new(FRONT_LIGHT_PARTS, lay.desc.words, FusedReservation::new("r", &pool)).expect("rs");
        let mut t1_ref = T1::try_open(&mut ref_buf, &lay.desc, T1Plan { policy: T1BypassPolicy { hosted: true, ..T1BypassPolicy::default() }, ..t1_plan }).expect("ref");
        assert!(!w.t1.is_bypass() && !w.t1.is_bypass_4w_eligible());
        let dict: Vec<String> = (0..8_192).map(|i| format!("https://ex.test/p/{i}")).collect();
        let vals = VarBinViewArray::from_iter_str(dict.iter().map(String::as_str)).into_array();
        let ca = PrimitiveArray::from_iter((0..8_192_u32).chain(0..1_024_u32)).into_array();
        assert!(w.try_consume_single_dict_leaf(&vals, ca, &[Validity::AllValid]).expect("consume"));
        let mut obs = (0_usize, 0_usize, 0_usize);
        w.drain_local_code_counter_inner(&mut obs).expect("drain");
        assert!(obs.2 == 1 && obs.0 > 0 && obs.1 > obs.0 && obs.0 + obs.1 == 8_192 && w.t1.is_bypass_4w_eligible());
        let binding = &w.dict_cache.values().next().expect("d").binding;
        for c in 0..8_192_u32 {
            let fp = binding.fingerprint(c).expect("fp");
            t1_ref.push(&[fp[0], fp[1], if c < 1_024 { 2 } else { 1 }, CodeRepresentative::new(0, c).word()], &mut st_ref).expect("rp");
        }
        let mut st = w.store;
        w.t1.finish(&mut st).expect("fin");
        t1_ref.finish(&mut st_ref).expect("rfin");
        assert_eq!(st.total_records(), 8_192);
        for p in 0..u32::try_from(FRONT_LIGHT_PARTS).expect("u32") {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            st.visit_partition(p, &mut |sl| { a.extend_from_slice(sl.as_chunks::<4>().0); Ok(std::ops::ControlFlow::Continue(())) }).expect("vp");
            st_ref.visit_partition(p, &mut |sl| { b.extend_from_slice(sl.as_chunks::<4>().0); Ok(std::ops::ControlFlow::Continue(())) }).expect("vp");
            a.sort_unstable(); b.sort_unstable(); assert_eq!(a, b);
        }
        w.local_fp_fold.release();
        let _ = w.fl_counter_res.sync_exact(0);
        drop((st, st_ref, w.lane, w.fl_counter_res, w.dict_cache, shared));
        assert_eq!(pool.reserved(), 0);
    }
}
