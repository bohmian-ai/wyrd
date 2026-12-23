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
    t1_plan: crate::engine::t1::T1Plan,
    pbits: u8,
    t1_words: usize,
    front_words: usize,
    slab_depot: Arc<crate::engine::block_store::SlabDepot>,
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
    binding: Arc<crate::vortex_scan::prepared_lanes::dict::PreparedDictBinding>,
    dict_validity: crate::engine::front_light::DictEntryValidity,
    dict_slice: DictValuesSlice,
    /// `(claim_seq, rows)`: rows of this dictionary delivered within the
    /// scheduled claim `claim_seq`, the claim size [`FrontLight`] admission
    /// amortizes counts over. A later claim restarts the tally.
    claim: (u64, u64),
}

/// Parked single-key counts a finished worker publishes for its peers.
type ParkedCodes = crate::engine::front_light::fold::ParkedCodes;

/// Finished-worker consolidation shared by one execution's [`FrontLight`]
/// scan workers: how many have yet to publish, and per immutable dictionary
/// the one single-key part parked for a peer to fold by code.
///
/// A worker leaves `remaining` only once its counts are parked under its
/// dictionary or it is the last worker taking every parked part, so the last
/// worker sees every part a peer published and each emits once. `parked`
/// holds capacity for every worker up front and each worker inserts at most
/// once, so [`Self::step`] never allocates or drops under [`FrontFold`].
struct FoldSlots {
    /// Workers that have not yet published.
    remaining: usize,
    /// Folded part parked per dictionary, awaiting a peer or the last worker.
    parked: HashMap<DictIdentity, ParkedCodes>,
}

/// Lock around [`FoldSlots`], held only for one O(1) [`FoldSlots::step`].
type FrontFold = std::sync::Mutex<FoldSlots>;

/// What a finishing worker does after one [`FoldSlots::step`].
enum FoldStep {
    /// Last worker: every part still parked, to fold if over its own
    /// dictionary or emit on its own representative otherwise.
    Last(HashMap<DictIdentity, ParkedCodes>),
    /// A peer's part over this worker's dictionary, to fold by code.
    Absorb(ParkedCodes),
    /// Nothing parked for this dictionary yet: park this worker's part.
    Park,
    /// Published, or nothing to publish: this worker is done.
    Done,
}

impl FoldSlots {
    /// Opens consolidation for `workers` scan workers.
    fn new(workers: usize) -> Self {
        Self { remaining: workers, parked: HashMap::with_capacity(workers) }
    }

    /// Takes one O(1) step for a worker counting dictionary `id` (`None`
    /// when it has no part to publish) holding parked part `own`: the last
    /// worker takes every parked part; otherwise a part parked over `id` is
    /// taken to fold, else `own` is parked and the worker leaves.
    fn step(&mut self, id: Option<DictIdentity>, own: &mut Option<ParkedCodes>) -> FoldStep {
        if self.remaining <= 1 {
            self.remaining = 0;
            return FoldStep::Last(std::mem::take(&mut self.parked));
        }
        let Some(id) = id else {
            self.remaining -= 1;
            return FoldStep::Done;
        };
        if let Some(peer) = self.parked.remove(&id) {
            return FoldStep::Absorb(peer);
        }
        let Some(parked) = own.take() else {
            return FoldStep::Park;
        };
        // `remove` just missed `id`, so `insert` displaces nothing.
        self.parked.insert(id, parked);
        self.remaining -= 1;
        FoldStep::Done
    }
}

/// Diagnostic counters for `push_arrow_fallback`, scoped per single-key scan worker.
#[derive(Default, Clone, Copy)]
struct FallbackDiag { calls: u64, elapsed_ns: u64 }
tokio::task_local! { static FALLBACK_DIAG: std::cell::Cell<FallbackDiag>; }

impl FallbackDiag {
    /// Emits the single numeric completion summary for `execute_front_light_count_group`.
    fn emit_summary(self, scan_ns: u64, merge_ns: u64, finalize_ns: u64) {
        tracing::info!(
            target: "bifrost_execution::work_diag", event = "front_light_summary",
            scan_ns, merge_ns, finalize_ns,
            fallback_calls = self.calls, fallback_ns = self.elapsed_ns,
        );
    }
}

/// Worker-local output returned from [`run_front_light_scan_worker`].
struct FrontLightWorkerOutput {
    store: WorkerPartitions,
    parts: WorkerParts<WorkerPartEntry>,
    null_rows: u64,
    fallback_diag: Option<FallbackDiag>,
}

/// Mutable state owned exclusively by one scan worker task.
struct FrontLightWorkerState<'a> {
    shared: &'a FrontLightScanShared,
    t1: crate::engine::t1::T1<'a>,
    front: crate::engine::front_light::FrontLight<'a>,
    store: crate::engine::block_store::BlockStore,
    lane: crate::vortex_scan::prepared_lanes::PreparedLaneStorage,
    ctx: vortex::array::ExecutionCtx,
    dict_cache: HashMap<DictIdentity, CachedWorkerDict>,
    tuple_part_cache: HashMap<Vec<DictIdentity>, u32>,
    local_parts: Vec<(u32, WorkerPartEntry)>,
    /// Charge for `local_parts` and the fallback payloads it retains.
    part_charge: RetainedPartCharge,
    scan_counts: WorkerScanCounts,
    segments_scanned: usize,
    input_rows: usize,
    null_rows: u64,
    /// Sequence number of the scheduled claim delivering the current batch.
    claim_seq: u64,
    /// Rows the scheduled claim `claim_seq` spans (`0` when unknown), the
    /// floor of every dictionary's claim rows so its first span already
    /// routes on the whole claim.
    claim_rows: u64,
    /// One reusable tile of decoded `u32` codes per grouping key.
    multi_u32_scratch: Vec<[u32; crate::vortex_scan::prepared_lanes::TILE_ROWS]>,
    /// One reusable tile of row validity per grouping key, read when a
    /// tile's validity is a mask.
    multi_mask_scratch: Vec<[bool; crate::vortex_scan::prepared_lanes::TILE_ROWS]>,
    /// Direct-route `T1` writes observed by tests: `(general, bypass,
    /// transitions)` summed over every direct claim.
    #[cfg(test)]
    direct_writes: (usize, usize, usize),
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

/// Decodes one [`PreparedPrimitiveTile`] into `dst` and `mask_dst` with zero
/// heap allocation, normalizing masked `u64` slots via [`narrow_u64_codes`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when a live `u64` code overflows.
fn decode_tile_into_u32_buf(
    tile: crate::vortex_scan::prepared_lanes::PreparedPrimitiveTile<'_>,
    dst: &mut [u32; crate::vortex_scan::prepared_lanes::TILE_ROWS],
    mask_dst: &mut [bool; crate::vortex_scan::prepared_lanes::TILE_ROWS],
) -> DataFusionResult<Option<(usize, OwnedTileValidity)>> {
    use crate::vortex_scan::prepared_lanes::PreparedPrimitiveTile;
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
            narrow_u64_codes(t.values, &t.validity, dst)?;
            Some((t.values.len(), copy_val(t.validity, mask_dst)))
        }
        _ => None,
    })
}

/// Shares a [`DictValuesSlice`]'s retained entry-validity bitmap (a reference
/// count, never a per-entry `bool` copy; only an all-NULL mask materializes
/// one bit per entry), or [`DictEntryValidity::AllValid`] when every entry is
/// valid.
///
/// [`DictEntryValidity::AllValid`]: crate::engine::front_light::DictEntryValidity::AllValid
fn dict_validity_from_slice(
    dict_slice: &DictValuesSlice,
) -> crate::engine::front_light::DictEntryValidity {
    use crate::engine::front_light::DictEntryValidity;

    let bits = match dict_slice {
        DictValuesSlice::Flat(r) => r.validity().cloned(),
        DictValuesSlice::FrontCodedFingerprints(e) => e.table.validity.clone(),
        DictValuesSlice::VarBinView { validity, .. } => {
            (!matches!(validity, vortex::mask::Mask::AllTrue(_))).then(|| validity.to_bit_buffer())
        }
    };
    bits.map_or(DictEntryValidity::AllValid, DictEntryValidity::Bits)
}

impl FrontLightWorkerState<'_> {
    /// Allocates one globally unique `part_id` and records `source`, charging its
    /// directory slot plus the `payload_bytes` it owns exclusively.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `part_id` wraps `u32::MAX`
    /// or the pool refuses the retained part.
    fn register_part(&mut self, source: WorkerPartEntry, payload_bytes: usize) -> DataFusionResult<u32> {
        let part_id = self.shared.next_part_id.fetch_add(1, Ordering::Relaxed);
        if part_id == u32::MAX {
            return Err(DataFusionError::ResourcesExhausted(
                "part_id space exhausted".to_owned(),
            ));
        }
        self.part_charge.push(&mut self.local_parts, part_id, source, payload_bytes)?;
        Ok(part_id)
    }

    /// Folds this finished worker's bound single-key part with peers over the
    /// same immutable dictionary before [`FrontLight::finish`] flushes what
    /// stays bound, so each touched code reaches `T1` once across them.
    ///
    /// See [`Self::publish_front`].
    ///
    /// # Errors
    ///
    /// Propagates [`Self::publish_front`] errors.
    fn fold_front(&mut self, fold: &FrontFold) -> DataFusionResult<()> {
        self.publish_front(fold, None)
    }

    /// Publishes this worker's single-key part, bound or already parked as
    /// `own`, through `fold`.
    ///
    /// Parts fold by code only under the same [`DictIdentity`] (the
    /// dictionary's canonical identity, never just equal codes), keeping the
    /// absorbing part's representative. A peer's part parked over this
    /// dictionary folds in (rebinding `own` first); then this worker parks
    /// the result and leaves, or as the last worker folds or emits every part
    /// still parked. A part the pool refuses to park stays bound and flushes
    /// on finish, as does a fold whose rows would overflow a `u32` counter.
    /// `fold`'s lock is held only for [`FoldSlots::step`]; folding, parking,
    /// emitting, and dropping run outside it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on a poisoned `fold` lock and
    /// propagates [`FrontLight::park`], [`FrontLight::unpark`],
    /// [`FrontLight::absorb`], and [`FrontLight::emit_parked`] errors.
    fn publish_front(
        &mut self,
        fold: &FrontFold,
        mut own: Option<ParkedCodes>,
    ) -> DataFusionResult<()> {
        let pid = own.as_ref().map(ParkedCodes::part_id).or_else(|| self.front.bound_part_id());
        let mut id = pid.and_then(|pid| {
            let mut dicts = self.dict_cache.values();
            dicts.find(|c| c.single_part_id == Some(pid)).map(|c| c.dict_slice.identity_key())
        });
        loop {
            let step = fold
                .lock()
                .map_err(|_| DataFusionError::Internal("front fold lock poisoned".to_owned()))?
                .step(id, &mut own);
            match step {
                FoldStep::Done => return Ok(()),
                FoldStep::Park => match self.front.park(&self.shared.pool)? {
                    Some(parked) => own = Some(parked),
                    None => id = None,
                },
                FoldStep::Absorb(peer) => {
                    own.take().map_or(Ok(()), |o| self.front.unpark(o))?;
                    self.front.absorb(peer, &mut self.t1, &mut self.store)?;
                }
                FoldStep::Last(parked) => {
                    own.take().map_or(Ok(()), |o| self.front.unpark(o))?;
                    for (key, peer) in parked {
                        if Some(key) == id {
                            self.front.absorb(peer, &mut self.t1, &mut self.store)?;
                        } else {
                            self.front.emit_parked(peer, &mut self.t1, &mut self.store)?;
                        }
                    }
                    return Ok(());
                }
            }
        }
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
        use crate::vortex_engine::vector::{peel_chunked_and_slice, slice_validity};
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
        use crate::engine::front_light::MAX_LIGHT_KEYS;
        use crate::vortex_engine::vector::slice_validity;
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
    preps: Vec<crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny>,
    _mat_res: Vec<FusedReservation>,
    id_keys: Vec<DictIdentity>,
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
                UnwrappedDictLeaf::AllNull(n) => self.push_all_null_rows(n)?,
                UnwrappedDictLeaf::Dict {
                    values,
                    codes_span,
                    ancestors,
                } => {
                    if !self.try_consume_single_dict_leaf(&values, codes_span.clone(), &ancestors)? {
                        let real_values = decode_fp_entry_for_arrow(values, &mut self.ctx)?;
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
                    let real_leaf = decode_fp_entry_for_arrow(leaf, &mut self.ctx)?;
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

    /// Consumes one single-key dictionary leaf on the route
    /// [`Self::admit_single_claim`] picks from the dictionary's claim rows (the
    /// rows the current scheduled claim spans, or the rows of this dictionary
    /// it has delivered, this leaf included, when that is more) and its
    /// cardinality: [`FrontLight`] or direct `T1` records.
    /// Every claim is admitted afresh, even one over
    /// the dictionary the previous claim left bound in [`FrontLight`]. Rows
    /// [`FrontLight`] declines mid-claim stream direct from the declined tile.
    /// A compact tile's NULL rows are credited only once [`FrontLight`]
    /// accepts the tile (or the tile is all NULL and skipped), so a declined
    /// tile's replay counts them exactly once.
    ///
    /// # Errors
    ///
    /// Propagates dictionary binding, code-lane preparation, tuple-part
    /// registration, tile decode, and [`FrontLight::consume`] errors (window
    /// validation, out-of-range codes, flushing a bound part into `T1`), plus
    /// direct-route errors from [`Self::consume_single_direct_from`]. A failed
    /// claim fails the scan and is never retried.
    fn try_consume_single_dict_leaf(
        &mut self,
        values: &vortex::array::ArrayRef,
        codes_span: vortex::array::ArrayRef,
        ancestors: &[vortex::array::validity::Validity],
    ) -> DataFusionResult<bool> {
        use crate::engine::FrontDecision;
        use crate::engine::front_light::{CodeFingerprints, CodeKeyWindow, SingleClaimRoute};
        use crate::vortex_scan::prepared_lanes::TILE_ROWS;

        let span_len = codes_span.len();
        let Some(id_key) = self.ensure_cached_dict_binding(values, true)? else {
            return Ok(false);
        };
        let Some((prep, _mat_res)) = self.prepare_dict_code_lane(codes_span, ancestors)? else {
            return Ok(false);
        };
        let seq = self.claim_seq;
        let delivered = self.dict_cache.get_mut(&id_key).map_or(span_len as u64, |c| {
            let prior = if c.claim.0 == seq { c.claim.1 } else { 0 };
            c.claim = (seq, prior.saturating_add(span_len as u64));
            c.claim.1
        });
        let claim_rows = delivered.max(self.claim_rows);
        let route = self.admit_single_claim(claim_rows, values.len())?;
        if route == SingleClaimRoute::Direct {
            return self.consume_single_direct_from(id_key, &prep, 0);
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
            let key_words = self.shared.layout.desc.key_words;
            let tile = prep.decode_tile(off..end, &mut self.lane).map_err(df_vortex_err)?;
            let mut tile_nulls = 0_u64;
            let (codes, tile_val, win_dv) = if let Some((codes, tile_val)) = borrow_single_tile_codes(key_words, tile, &dv) {
                (codes, tile_val, dv.clone())
            } else {
                let Some((len, validity)) = decode_tile_into_u32_buf(tile, &mut self.multi_u32_scratch[0], &mut self.multi_mask_scratch[0])? else {
                    return Ok(false);
                };
                let Some((win_len, tile_val, win_dv)) = prepare_single_tile_window(
                    key_words,
                    validity,
                    len,
                    (&mut self.multi_u32_scratch[0], &self.multi_mask_scratch[0]),
                    (&dv, &binding),
                    &mut tile_nulls,
                )? else {
                    self.null_rows = self.null_rows.saturating_add(tile_nulls);
                    off = end;
                    continue;
                };
                (SingleTileCodes::U32(&self.multi_u32_scratch[0][..win_len]), tile_val, win_dv)
            };
            let key = CodeKeyWindow {
                codes: &[], validity: tile_val,
                dict_len, dict_id, dict_validity: win_dv, fingerprints: CodeFingerprints::Binding(Arc::clone(&binding)),
            };
            let out = (&mut self.t1, &mut self.store);
            let decision = crate::fused::worker_span::run_in_worker_hot_loop_scope(|| codes.feed(&mut self.front, key, (part_id, claim_rows), out))?;
            if matches!(decision, FrontDecision::Declined) {
                return self.consume_single_direct_from(id_key, &prep, off);
            }
            self.null_rows = self.null_rows.saturating_add(tile_nulls);
            if let Some(diag) = self.shared.work_diag.as_ref() {
                diag.code_domain_rows.add(tile_len);
            }
            off = end;
        }
        Ok(true)
    }

    /// Routes one single-key claim of `claim_rows` rows over a `dict_len`-code
    /// dictionary on
    /// [`FrontPlan::single_claim_route`](crate::engine::front_light::FrontPlan::single_claim_route).
    /// An eligible claim first grows [`FrontLight`] storage to the words it
    /// needs (up to [`LIGHT_MAX_CODES`](crate::engine::front_light::LIGHT_MAX_CODES)
    /// codes), charging the query pool before allocating; a refused charge
    /// leaves storage unchanged, so the claim routes direct.
    ///
    /// # Errors
    ///
    /// Propagates flushing the bound part into `T1` and non-refusal
    /// checkout errors from [`FrontLight::try_grow`].
    fn admit_single_claim(
        &mut self,
        claim_rows: u64,
        dict_len: usize,
    ) -> DataFusionResult<crate::engine::front_light::SingleClaimRoute> {
        let shared = self.shared;
        let plan = &shared.layout.front_plan;
        if let Some(words) = plan.single_claim_words(claim_rows, dict_len) {
            self.front.try_grow(
                words,
                (&mut self.t1, &mut self.store),
                &shared.slab_depot,
                ("FusedDictGroupExec[front_grow]", &shared.pool),
            )?;
        }
        Ok(plan.single_claim_route(self.front.storage_words(), claim_rows, dict_len))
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
    /// pushing declined tiles directly into `T1` without storage rescan. Returns
    /// `Ok(false)`, so the caller falls back to Arrow for the span, when a key
    /// is not a dictionary span, its lane cannot be prepared, or its code type
    /// does not decode to `u32` codes.
    ///
    /// # Errors
    ///
    /// Propagates code-lane preparation, dictionary binding, tuple-part
    /// registration, tile decode, [`FrontLight::consume`] (window validation,
    /// flushing a bound part into `T1`), and declined-row `T1` push errors.
    ///
    /// # Panics
    ///
    /// Panics if `key_slices` holds more than
    /// [`MAX_LIGHT_KEYS`](crate::engine::front_light::MAX_LIGHT_KEYS)
    /// keys; the layout's [`FrontPlan`](crate::engine::front_light::FrontPlan)
    /// rejects such a key set before any worker opens.
    fn try_consume_dict_span(
        &mut self,
        key_slices: &[(vortex::array::ArrayRef, std::ops::Range<usize>)],
        span_len: usize,
        ancestor: &vortex::array::validity::Validity,
    ) -> DataFusionResult<bool> {
        use crate::engine::FrontDecision;
        use crate::engine::front_light::{CodeFingerprints, CodeKeyWindow, CodeWindow, MAX_LIGHT_KEYS};
        use crate::vortex_scan::prepared_lanes::TILE_ROWS;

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
            let mut tile_validities = [(0, OwnedTileValidity::AllNull); MAX_LIGHT_KEYS];
            for (k, prep) in preps.iter().enumerate() {
                let tile = prep.decode_tile(off..end, &mut self.lane).map_err(df_vortex_err)?;
                let Some(decoded) = decode_tile_into_u32_buf(tile, &mut self.multi_u32_scratch[k], &mut self.multi_mask_scratch[k])? else { return Ok(false); };
                tile_validities[k] = decoded;
            }
            let key_wins: Vec<_> = tile_validities[..nkeys].iter().enumerate().map(|(k, &(len, validity))| {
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
            let decision = crate::fused::worker_span::run_in_worker_hot_loop_scope(|| self.front.consume(win, &mut self.t1, &mut self.store))?;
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
    /// `compute_fingerprints` only when `need_fingerprints` is `true`. Returns
    /// the dictionary's identity key, or `None` when `values` cannot resolve to
    /// a supported dictionary slice. A rebinding keeps the entry's tuple part
    /// and its in-progress claim tally, so a claim spanning the rebind still
    /// routes on all its rows.
    ///
    /// # Errors
    ///
    /// Propagates cancellation and decode errors from resolving `values`, and
    /// binding errors (pool refusal, fingerprint computation) from
    /// [`PreparedDictBinding`](crate::vortex_scan::prepared_lanes::dict::PreparedDictBinding).
    fn ensure_cached_dict_binding(
        &mut self,
        values: &vortex::array::ArrayRef,
        need_fingerprints: bool,
    ) -> DataFusionResult<Option<DictIdentity>> {
        use crate::storage::dictionary::key::FingerprintKeys;
        use crate::fused::dictionary::resolve_dict_values_slice;
        use crate::vortex_scan::prepared_lanes::dict::{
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
        let dict_id = (u64::from(id_key.tag) << 56) ^ (id_key.ptr as u64);
        let claim = self.dict_cache.get(&id_key).map_or((self.claim_seq, 0), |e| e.claim);
        if !self.dict_cache.contains_key(&id_key) {
            self.part_charge.admit_map_slot(&mut self.dict_cache, 0)?;
        }
        let entry = CachedWorkerDict {
            _source: unwrapped,
            single_part_id: prev_part_id,
            dict_len,
            dict_id,
            binding: Arc::new(binding),
            dict_validity,
            dict_slice,
            claim,
        };
        self.dict_cache.insert(id_key, entry);
        Ok(Some(id_key))
    }

    /// Registers or reuses one `part_id` representing `id_keys` (`K = 1` or multi-key tuple).
    fn register_or_get_tuple_part(&mut self, id_keys: &[DictIdentity]) -> DataFusionResult<u32> {
        if id_keys.len() == 1 {
            let k0 = id_keys[0];
            if let Some(pid) = self.dict_cache[&k0].single_part_id {
                return Ok(pid);
            }
            let slice = self.dict_cache[&k0].dict_slice.clone();
            let pid = self.register_part(WorkerPartEntry::Single(RetainedPartSource::Dict(slice)), 0)?;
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
        let slice_bytes = slices.capacity().saturating_mul(size_of::<DictValuesSlice>());
        self.part_charge.admit_map_slot(&mut self.tuple_part_cache, size_of_val(id_keys))?;
        let pid = self.register_part(WorkerPartEntry::Multi(MultiKeyPartSource::Dict(slices)), slice_bytes)?;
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
            crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
            Option<FusedReservation>,
        )>,
    > {
        use crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny;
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

    /// Credits `len` all-`NULL` grouping rows exactly once, the single owner
    /// for every all-invalid ancestor, masked leaf, and NULL-entry path: the
    /// compact 4-word single-key layout carries no NULL flag in its key words,
    /// so its rows accumulate in [`Self::null_rows`] (emitted once as the NULL
    /// group at finalization) and never enter `T1`; every other layout emits
    /// one all-`NULL` engine row into `T1` (`K = 1..=16`).
    ///
    /// # Errors
    ///
    /// Propagates `T1` append or spill errors on the non-compact layouts.
    fn push_all_null_rows(&mut self, len: usize) -> DataFusionResult<()> {
        use crate::engine::front_light::MAX_LIGHT_KEYS;

        if len == 0 {
            return Ok(());
        }
        if self.shared.layout.desc.key_words == 2 {
            self.null_rows = self.null_rows.saturating_add(len as u64);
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
        use crate::engine::front_light::MAX_LIGHT_KEYS;
        use crate::storage::dictionary::key::fp128_bytes;

        let len = cols.first().map_or(0, |c| c.len());
        if len == 0 {
            return Ok(());
        }
        let fb_t0 = if crate::diagnostics::work_diagnostics_enabled() {
            FALLBACK_DIAG.try_with(|_| std::time::Instant::now()).ok()
        } else {
            None
        };
        let res = (|| -> DataFusionResult<()> {
            if let Some(diag) = self.shared.work_diag.as_ref() {
            diag.full_string_fallback_rows.add(len);
        }
        let source = if cols.len() == 1 {
            WorkerPartEntry::Single(RetainedPartSource::Arrow(Arc::clone(&cols[0])))
        } else {
            WorkerPartEntry::Multi(MultiKeyPartSource::Arrow(cols.to_vec()))
        };
        let part_id = self.register_part(source, arrow_part_bytes(cols))?;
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
                        crate::engine::key::CodeRepresentative::new(part_id, row_u32)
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
        })();
        if let Some(t0) = fb_t0 {
            let ns = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let _ = FALLBACK_DIAG.try_with(|c| c.set(FallbackDiag {
                calls: c.get().calls.saturating_add(1),
                elapsed_ns: c.get().elapsed_ns.saturating_add(ns),
            }));
        }
        res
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
    t1: &mut crate::engine::t1::T1<'_>,
    sink: &mut impl crate::engine::t1::BlockSink,
) -> DataFusionResult<()> {
    use crate::engine::key::CodeRepresentative;
    use crate::engine::{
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
    key_wins: &[crate::engine::front_light::CodeKeyWindow<'_>],
    rows: usize,
    t1: &mut crate::engine::t1::T1<'_>,
    sink: &mut impl crate::engine::t1::BlockSink,
) -> DataFusionResult<()> {
    use crate::engine::front_light::{CodeFingerprints, MAX_LIGHT_KEYS};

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
            let dv = kw.dict_validity.is_valid(code);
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
    /// Reservation charged to `buf`'s exact capacity.
    reservation: FusedReservation,
    /// One dirty slab holding `T1` storage (`[..t1_words]`) followed by
    /// [`FrontLight`] storage (`[t1_words..t1_words + front_words]`).
    buf: Vec<u64>,
    lane: crate::vortex_scan::prepared_lanes::PreparedLaneStorage,
    store: crate::engine::block_store::BlockStore,
}

/// Per-key decoded code tiles and their row-validity tiles.
type KeyTileScratch = (
    Vec<[u32; crate::vortex_scan::prepared_lanes::TILE_ROWS]>,
    Vec<[bool; crate::vortex_scan::prepared_lanes::TILE_ROWS]>,
);

/// Allocates one code tile and one row-validity tile per grouping key
/// (`5 KiB` per key) after admitting their bytes on `charge`, so a wide key
/// set is refused by the pool instead of allocating unaccounted.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses.
fn alloc_key_tile_scratch(nkeys: usize, charge: &mut RetainedPartCharge) -> DataFusionResult<KeyTileScratch> {
    use crate::vortex_scan::prepared_lanes::TILE_ROWS;

    charge.admit_worker_bytes(nkeys.saturating_mul(TILE_ROWS * (size_of::<u32>() + size_of::<bool>())))?;
    Ok((vec![[0_u32; TILE_ROWS]; nkeys], vec![[false; TILE_ROWS]; nkeys]))
}

/// Reserves worker-local `T1`, [`FrontLight`], lane, and [`BlockStore`] buffers.
/// The prepared lane storage charges the query pool for each buffer on its
/// first decode and releases every charge when the worker drops it.
///
/// The slab spans `shared.t1_words + shared.front_words`, where `front_words`
/// is already sized to the active plan by [`active_front_words`], so
/// bypass-only plans never reserve or zero-fill untouchable counter storage.
/// `T1` and [`FrontLight`] share one slab checked out through the admitted
/// query depot: neither reads storage it has not written (`T1` initializes its
/// metadata and, outside bypass, its table; [`FrontLight`] zeroes counters on
/// first use), so a warm slab is reused without zero-filling, and a worker
/// whose codes all bypass [`FrontLight`] pays one depot round trip and one
/// reservation instead of two.
///
/// # Errors
///
/// Propagates reservation refusals from the query memory pool.
fn alloc_worker_engine_scratch(
    worker_idx: usize,
    shared: &FrontLightScanShared,
) -> DataFusionResult<WorkerEngineScratch> {
    use crate::engine::block_store::BlockStore;
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;

    let (buf, reservation) = crate::engine::front_light::checkout_bounded_scratch(
        &shared.slab_depot,
        shared.t1_words + shared.front_words,
        &format!("FusedDictGroupExec[engine:{worker_idx}]"),
        &shared.pool,
    )?;

    let lane = PreparedLaneStorage::new(Some(FusedReservation::new(
        format!("FusedDictGroupExec[prepared_lane:{worker_idx}]"),
        &shared.pool,
    )));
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
        reservation,
        buf,
        lane,
        store,
    })
}

/// Executes one parallel [`FrontLight`] scan worker over claimed [`Morsel`]s,
/// folding its last single-key part with peers through `fold` (see
/// [`FrontLightWorkerState::fold_front`]) before flushing.
///
/// The seed and every later claim are consumed by this worker and never
/// rescheduled. On early error or when the owning execution drops this
/// future, the worker's partial `FrontLight/T1` state, retained part charges, and
/// reservations are discarded with it (returning their memory to the pool
/// and slabs to the depot); the query must then be retried as a fresh
/// execution rather than resumed.
///
/// # Errors
///
/// Propagates reservation refusals, cancellation, decode errors, or `T1` errors.
async fn run_front_light_scan_worker(
    worker_idx: usize,
    seed: GroupedWorkerSeed,
    shared: Arc<FrontLightScanShared>,
    fold: Arc<FrontFold>,
) -> DataFusionResult<FrontLightWorkerOutput> {
    use crate::engine::front_light::FrontLight;
    use crate::engine::t1::T1;

    #[cfg(test)]
    let _worker_guard = shared.scheduler.enter_worker();
    let mut scratch = alloc_worker_engine_scratch(worker_idx, &shared)?;

    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        wait_worker_barrier(barrier, shared.cancel.as_ref()).await?;
    }

    let (t1_storage, front_storage) = scratch.buf[..shared.t1_words + shared.front_words].split_at_mut(shared.t1_words);
    let t1 = T1::try_open(t1_storage, &shared.layout.desc, shared.t1_plan)?;
    let front = FrontLight::try_open(front_storage, shared.layout.front_plan.clone())?;
    let ctx = shared.vortex_source.vortex_session().create_execution_ctx();
    let mut part_charge = RetainedPartCharge::new(&shared.pool);
    let (multi_u32_scratch, multi_mask_scratch) = alloc_key_tile_scratch(shared.key_scan_cols.len(), &mut part_charge)?;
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
        part_charge,
        scan_counts: WorkerScanCounts::default(),
        segments_scanned: 0,
        input_rows: 0,
        null_rows: 0,
        claim_seq: 0,
        claim_rows: 0,
        multi_u32_scratch,
        multi_mask_scratch,
        #[cfg(test)]
        direct_writes: (0, 0, 0),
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
            |batch, (seq, rows)| {
                (worker.claim_seq, worker.claim_rows) = (seq, rows);
                worker.consume_scan_batch(batch)
            },
        )
        .await?;
    worker.scan_counts = scan_counts;
    record_worker_substrate_metrics(&shared, &worker);
    worker.fold_front(&fold)?;

    let FrontLightWorkerState {
        mut t1,
        front,
        mut store,
        local_parts,
        part_charge,
        null_rows,
        ..
    } = worker;
    if let Some((buf, res)) = front.finish(&mut t1, &mut store)? {
        shared.slab_depot.checkin(buf, res);
    }
    let state = t1.suspend();
    let region = crate::resources::memory::RegionDepot::governing(&shared.pool);
    let storage = T1StorageGuard { buf: scratch.buf, res: scratch.reservation, region };
    let cancel = shared.cancel.clone().unwrap_or_default();
    Ok(FrontLightWorkerOutput {
        store: WorkerPartitions::retain(store, storage, state, &shared.layout.desc, &cancel)?,
        parts: (local_parts, part_charge),
        null_rows,
        fallback_diag: if crate::diagnostics::work_diagnostics_enabled() {
            FALLBACK_DIAG.try_with(std::cell::Cell::get).ok()
        } else {
            None
        },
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

use crate::engine::resident::{EnginePartitionInput, T1StorageGuard, WorkerPartitions};
use crate::fused::distinct_exec::merge::CombinedBlockStores;

/// Surviving folded group candidate carried from [`OwnerFold`] into Top-K
/// boundary tie selection and final Arrow output rendering.
#[derive(Clone)]
struct EngineCandidateRow {
    is_null: bool,
    count_star: u64,
    count_nonnull: u64,
    sort_cnt: u64,
    rep: crate::engine::key::CodeRepresentative,
    resolved_bytes: Option<Vec<u8>>,
}

/// Shared immutable inputs for parallel [`OwnerFold`] partition merge workers.
struct EngineMergeShared {
    /// Every scan worker's retained partitions, read in place.
    stores: Vec<WorkerPartitions>,
    parts_by_id: Vec<Option<RetainedPartSource>>,
    layout: Arc<EngineCountLayout>,
    spec: Arc<FusedDictGroupSpec>,
    pbits: u8,
    top_k: Option<DictTopKSpec>,
    global_floor: Option<RadixTopKGlobalFloor>,
    next_part: AtomicUsize,
    cancel: CancellationToken,
    cancel_flag: crate::engine::topk::CancelFlag,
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
) -> crate::engine::region::ResultForm {
    use crate::engine::region::ResultForm;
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
    input: &EnginePartitionInput<'_>,
    shared: &EngineMergeShared,
    fc_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
    reusable_region: &mut Option<crate::engine::region::OwnerRegion>,
    out: &mut MergeWorkerOut<EngineCandidateRow>,
) -> DataFusionResult<()> {
    use crate::engine::FoldDesc;
    use crate::engine::owner::{fold_one_round_with_recovery_reusing, owned_result_records};
    use crate::engine::region::{GroupKeyKind, OwnerPlan};
    use crate::engine::topk::{KeyTieCmp, KeyWordOrder};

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
        input,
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
    use crate::engine::owner::PartitionInput as _;

    let input =
        EnginePartitionInput::new(&shared.stores, &shared.layout.desc, &shared.cancel_flag);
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
        let est = input.estimated_records(part_u32);
        if est == 0 {
            continue;
        }
        fold_engine_partition(
            (worker_idx, part_idx, est),
            &input,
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
    use crate::engine::key::CodeRepresentative;
    use crate::engine::topk::CANCEL_POLL_INTERVAL;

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

/// `(dictionary identity, arrow part_id)` key grouping parts by retained
/// source: a dictionary part keys on its complete [`DictIdentity`] (part `0`),
/// an Arrow part on its own `part_id`.
type BatchSourceKey = (Option<DictIdentity>, usize);
/// `(source_key, code, part_id, row_idx)` tuple sorted for batched resolution.
type BatchResolveWork = (BatchSourceKey, u32, usize, usize);
/// Previously resolved `(source_key, code, first_row_idx)` for intra-batch dedup.
type PrevResolvedKey = (BatchSourceKey, u32, Option<usize>);

/// Batch-resolves unresolved non-null [`EngineCandidateRow`] payloads by
/// grouping representatives by retained dictionary source identity and sorting
/// by ascending code, reusing `fc_scratch` and deduplicating repeated
/// `(source_key, code)` resolutions.
///
/// The sorted work list is admitted on `out_res` before it is built and
/// released once resolution finishes; every owned payload copy (including a
/// deduplicated repeat) is admitted before it is made and stays charged on
/// `out_res` while its row holds it.
///
/// # Errors
///
/// Propagates missing part sources, memory-pool refusals, or decode errors; a
/// refusal leaves already-resolved rows resolved and charged.
fn resolve_candidate_rows_batched(
    rows: &mut [EngineCandidateRow],
    parts_by_id: &[Option<RetainedPartSource>],
    scratch: &mut Vec<u8>,
    fc_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
    #[cfg(test)] render_metrics: Option<&TopKRenderMetrics>,
    out_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    let pending = rows.iter().filter(|r| !r.is_null && r.resolved_bytes.is_none()).count();
    if pending == 0 {
        return Ok(());
    }
    let work_bytes = pending.saturating_mul(size_of::<BatchResolveWork>());
    out_res.try_grow(work_bytes)?;
    let mut work: Vec<BatchResolveWork> = Vec::with_capacity(pending);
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
                    out_res.try_grow(lo.resolved_bytes.as_ref().map_or(0, Vec::len))?;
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
                out_res.try_grow(bytes.len())?;
                rows[row_idx].resolved_bytes = Some(bytes.to_vec());
                prev = Some((src_key, code, Some(row_idx)));
            }
            Some(ResolvedPartBytes::Scratch) => {
                out_res.try_grow(scratch.len())?;
                rows[row_idx].resolved_bytes = Some(scratch.clone());
                prev = Some((src_key, code, Some(row_idx)));
            }
            None => {
                rows[row_idx].is_null = true;
                prev = Some((src_key, code, None));
            }
        }
    }
    out_res.sync(out_res.reserved().saturating_sub(work_bytes))
}

/// Materializes `rows` into one Arrow [`RecordBatch`] charged onto `out_res`.
///
/// The column build is admitted for the resolved payloads twice (the resolved
/// copies stay live while the key column copies them) plus the fixed-width
/// columns; the resolved copies are released once the batch exists, leaving
/// `out_res` at the batch's size.
///
/// # Errors
///
/// Propagates reservation refusals, dictionary decode errors, or Arrow build errors.
fn build_engine_output_batch(
    rows: &mut [EngineCandidateRow],
    shared: &EngineMergeShared,
    fc_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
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
            .saturating_mul(2)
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
    for r in rows.iter_mut() {
        r.resolved_bytes = None;
    }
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
            boundary.sort_unstable_by(|a, b| cmp_sql_key_tie(a, b, tie_order));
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
        candidates.rows.sort_unstable_by(|a, b| {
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
///
/// # Errors
///
/// Propagates the first worker error, a join error, or cancellation; the
/// remaining workers are aborted and drained before returning.
async fn join_front_light_scan_workers(
    mut scan_join: JoinSet<DataFusionResult<FrontLightWorkerOutput>>,
    exec_cancel: &CancellationToken,
    worker_count: usize,
    mut fallback_diag: Option<&mut FallbackDiag>,
) -> DataFusionResult<(
    Vec<WorkerPartitions>,
    Vec<WorkerParts<WorkerPartEntry>>,
    u64,
)> {
    let mut stores = Vec::with_capacity(worker_count);
    let mut all_parts = Vec::with_capacity(worker_count);
    let mut null_rows = 0_u64;
    collect_engine_join(
        &mut scan_join,
        exec_cancel,
        exec_cancel,
        "front_light worker join error",
        |out| {
            stores.push(out.store);
            all_parts.push(out.parts);
            null_rows = null_rows.saturating_add(out.null_rows);
            if let (Some(dst), Some(src)) = (fallback_diag.as_deref_mut(), out.fallback_diag) {
                dst.calls = dst.calls.saturating_add(src.calls);
                dst.elapsed_ns = dst.elapsed_ns.saturating_add(src.elapsed_ns);
            }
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
    let span = crate::diagnostics::work_diagnostics_enabled().then(tracing::Span::current);
    for m_idx in 0..merge_workers {
        let (s, sp) = (Arc::clone(&merge_shared), span.clone());
        merge_join.spawn(async move {
            if let Some(sp) = sp {
                let _g = sp.enter();
                run_engine_merge_worker(m_idx, s)
            } else {
                run_engine_merge_worker(m_idx, s)
            }
        });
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
        // The concatenated copy coexists with its inputs: admit it (bounded by the
        // inputs' footprint) before allocating, then settle on its actual size.
        let input_bytes = merged.batches.iter().map(RecordBatch::get_array_memory_size).fold(0, usize::saturating_add);
        let mut out_res = FusedReservation::new("FusedDictGroupExec[out]", pool);
        out_res.sync(input_bytes)?;
        let out_batch = arrow::compute::concat_batches(&ctx.spec.output_schema, &merged.batches)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        drop(merged);
        out_res.sync_exact(out_batch.get_array_memory_size())?;
        Ok(RetainedBatches::from_parts(vec![out_batch], vec![out_res]))
    } else {
        Ok(RetainedBatches::from_parts(merged.batches, merged.batch_res))
    }
}

/// Prepares worker seeds, spawns [`FrontLight`] workers, and collects raw parts.
///
/// # Errors
///
/// Propagates seed preparation, memory reservation, worker, join, or
/// cancellation errors.
async fn launch_front_light_workers(
    req: FrontLightScanReq,
    layout: Arc<EngineCountLayout>,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    scan_cancel: &CancellationToken,
    (pool, fallback_diag): (&Arc<dyn datafusion::execution::memory_pool::MemoryPool>, Option<&mut FallbackDiag>),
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
        slab_depot: crate::engine::block_store::SlabDepot::new(pool),
        #[cfg(test)]
        worker_barrier: req.worker_barrier,
        #[cfg(test)]
        active_workers: req.active_workers,
    });
    let worker_count = bundle.seeds.len();
    let next_part_id = Arc::clone(&shared_scan.next_part_id);
    let mut scan_join = JoinSet::new();
    let fold = Arc::new(std::sync::Mutex::new(FoldSlots::new(worker_count)));
    let span = fallback_diag.is_some().then(tracing::Span::current);
    for (worker_idx, seed) in bundle.seeds {
        let fut = run_front_light_scan_worker(worker_idx, seed, Arc::clone(&shared_scan), Arc::clone(&fold));
        if let Some(sp) = span.clone() {
            use tracing::Instrument as _;
            scan_join.spawn(FALLBACK_DIAG.scope(std::cell::Cell::new(FallbackDiag::default()), fut).instrument(sp));
        } else {
            scan_join.spawn(fut);
        }
    }
    let (stores, parts, null_rows) = join_front_light_scan_workers(scan_join, scan_cancel, worker_count, fallback_diag).await?;
    drop((shared_scan, bundle.reservation));
    let total_parts = usize::try_from(next_part_id.load(Ordering::Relaxed)).unwrap_or(0);
    Ok(Some(RawFrontLightWorkersOut { stores, pbits, total_parts, parts, null_rows }))
}

/// Runs the parallel [`FrontLight`] scan phase for single-key queries.
///
/// # Errors
///
/// Propagates layout construction, worker, join, cancellation, or part-table
/// reservation errors.
async fn run_front_light_scan_phase(
    ctx: &DictGroupScanCtx,
    filtered_config: &FileScanConfig,
    object_store: &Arc<dyn ObjectStore>,
    target_partitions: usize,
    exec_cancel: &CancellationToken,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    (allow_fp_only, fallback_diag): (bool, Option<&mut FallbackDiag>),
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
        (pool, fallback_diag),
        #[cfg(test)]
        ctx.test_hooks.as_ref().map(|h| h.spawned_workers.as_ref()),
    )
    .await?
    else {
        return Ok(None);
    };
    let (parts_by_id, part_charges) = pack_parts_table(total_parts, parts, pool, WorkerPartEntry::into_single)?;
    Ok(Some(FrontLightScanPhaseOutput { layout, pbits, stores, parts_by_id, part_charges, null_rows }))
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
        (pool, None),
        #[cfg(test)]
        None,
    )
    .await?
    else {
        return Ok(None);
    };
    let (parts_by_id, charges) = pack_parts_table(total_parts, parts, pool, |e: WorkerPartEntry| Some(e.into_multi()))?;
    Ok(Some(MultiKeyFrontLightScanOutput {
        desc: layout.desc.clone(),
        agg_slot_indices,
        rep_slots: layout.rep_slots.clone(),
        stores,
        parts_table: FrontLightPartTable { parts_by_id, _charges: charges },
        groups_est: layout.groups_est,
    }))
}

/// Appends the null-key group row to `merged` when present and past `HAVING`.
///
/// # Errors
///
/// Propagates candidate-push, reservation, or output-batch errors.
fn absorb_front_light_null_group(
    null_rows: u64,
    is_top_k: bool,
    merged: &mut MergeWorkerOut<EngineCandidateRow>,
    merge_shared: &EngineMergeShared,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<()> {
    if null_rows == 0
        || (merge_shared.layout.having_count_agg_offset.is_some()
            && null_rows < merge_shared.layout.having_min_count)
    {
        return Ok(());
    }
    let mut null_cand = EngineCandidateRow {
        is_null: true, count_star: null_rows, count_nonnull: 0, sort_cnt: null_rows,
        rep: crate::engine::key::CodeRepresentative::from_word(crate::engine::MINCODE_NONE),
        resolved_bytes: None,
    };
    if is_top_k {
        return merged.candidates.push(null_cand, "front_light null group");
    }
    let mut null_res = FusedReservation::new("FusedDictGroupExec[null_batch]", pool);
    let mut fc_scratch = None;
    let b = build_engine_output_batch(std::slice::from_mut(&mut null_cand), merge_shared, &mut fc_scratch, &mut null_res, false)?;
    merged.batches.push(b);
    merged.batch_res.push(null_res);
    Ok(())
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
    // FrontLight specs are plain non-derived counts, so `true` only admits a
    // key-column emptiness predicate, kept encoded as fingerprints + emptiness.
    let (fc_guard, allow_fp_only) = bind_compact_front_coded_guard(&ctx.spec, true);
    let diag_on = crate::diagnostics::work_diagnostics_enabled();
    let (mut fb_diag, scan_t0) = (diag_on.then(FallbackDiag::default), diag_on.then(std::time::Instant::now));
    let elapsed_ns = |t: Option<std::time::Instant>| t.map_or(0, |s| u64::try_from(s.elapsed().as_nanos()).unwrap_or(u64::MAX));
    let Some(scan_out) = run_front_light_scan_phase(ctx, filtered_config, object_store, target_partitions, exec_cancel, pool, (allow_fp_only, fb_diag.as_mut())).await? else {
        if let Some(fb) = fb_diag { fb.emit_summary(elapsed_ns(scan_t0), 0, 0); }
        return Ok(RetainedBatches::empty(Arc::clone(&ctx.spec.output_schema)));
    };
    let scan_ns = elapsed_ns(scan_t0);
    let FrontLightScanPhaseOutput {
        layout,
        pbits,
        stores,
        parts_by_id,
        part_charges,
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
    let cancel_flag = crate::engine::topk::CancelFlag::new(merge_cancel.clone());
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
    let merge_t0 = diag_on.then(std::time::Instant::now);
    let mut merged = run_engine_merge_phase(Arc::clone(&merge_shared), merge_workers, exec_cancel).await?;
    let merge_ns = elapsed_ns(merge_t0);
    absorb_front_light_null_group(null_rows, ctx.top_k.is_some(), &mut merged, &merge_shared, pool)?;
    let fin_t0 = diag_on.then(std::time::Instant::now);
    let result = finalize_engine_batches(ctx, merged, &merge_shared, pool)?;
    if let Some(fb) = fb_diag { fb.emit_summary(scan_ns, merge_ns, elapsed_ns(fin_t0)); }
    drop(fc_guard);
    drop(merge_shared);
    drop((floor_res, part_charges));
    Ok(result)
}
