/// Returns `true` when `spec` qualifies for the [`CountWalk`] + `T1` +
/// [`OwnerFold`] dictionary-code counting engine: non-`Partial` string/binary
/// grouped aggregate with length aggregates and/or `key_expr` (or direct
/// `MinSameCol`/`MaxSameCol` not already handled by `FrontLight`).
#[must_use]
fn is_countwalk_engine_eligible(
    spec: &FusedDictGroupSpec,
    top_k: Option<DictTopKSpec>,
    having_count_floor: Option<DictHavingCountFloor>,
) -> bool {
    let valid_key = matches!(
        spec.key_output_type,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    );
    if spec.output_mode == AggregateOutputMode::Partial || spec.aggs.is_empty() || !valid_key {
        return false;
    }
    let is_cnt = |idx| {
        matches!(
            spec.aggs.get(idx),
            Some(DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol)
        )
    };
    if top_k.is_some_and(|tk| tk.limit == 0 || !is_cnt(tk.count_agg_idx))
        || having_count_floor.is_some_and(|hf| !is_cnt(hf.count_agg_idx))
    {
        return false;
    }
    let has_max = spec
        .aggs
        .iter()
        .any(|a| matches!(a, DictGroupAggKind::MaxSameCol { .. }));
    let has_min = spec
        .aggs
        .iter()
        .any(|a| matches!(a, DictGroupAggKind::MinSameCol { .. }));
    let has_lext = spec.aggs.iter().any(|a| {
        matches!(
            a,
            DictGroupAggKind::MinLengthSameCol { .. } | DictGroupAggKind::MaxLengthSameCol { .. }
        )
    });
    if spec.key_expr.is_some() && (has_max || (has_min && has_lext)) {
        return false;
    }
    let Some(metric) = countwalk_length_metric(&spec.aggs) else {
        return false;
    };
    metric != crate::storage::dictionary::derive::DerivedLengthMetric::None
        || having_count_floor.is_some()
}

/// Extracts the unified [`DerivedLengthMetric`] across `aggs`, or returns `None`
/// if two length aggregates mix `ByteLength` and `CharLength`.
fn countwalk_length_metric(
    aggs: &[DictGroupAggKind],
) -> Option<crate::storage::dictionary::derive::DerivedLengthMetric> {
    use crate::storage::dictionary::derive::DerivedLengthMetric;
    use crate::fused::dictionary::countwalk::LengthMetric;

    let mut chosen = DerivedLengthMetric::None;
    for agg in aggs {
        let dm = match agg {
            DictGroupAggKind::AvgLengthSameCol { metric }
            | DictGroupAggKind::SumLengthSameCol { metric, .. }
            | DictGroupAggKind::MinLengthSameCol { metric, .. }
            | DictGroupAggKind::MaxLengthSameCol { metric, .. } => match metric {
                LengthMetric::ByteLength => DerivedLengthMetric::ByteLength,
                LengthMetric::CharLength => DerivedLengthMetric::CharLength,
            },
            _ => continue,
        };
        if chosen == DerivedLengthMetric::None {
            chosen = dm;
        } else if chosen != dm {
            return None;
        }
    }
    Some(chosen)
}

/// Partition fanout exponent (`1 << 6 = 64` radix partitions) for [`CountWalk`].
const COUNTWALK_PBITS: u8 = 6;

/// Number of radix partitions (`64`) for [`CountWalk`] merge folding.
const COUNTWALK_PARTS: usize = 1 << COUNTWALK_PBITS;

/// Internal signal requesting fallback to the generic dictionary scan workers
/// (e.g. an unsorted dictionary encountered on `key_expr` + `MinSameCol`).
#[derive(Debug)]
struct CountWalkFallback;

impl std::fmt::Display for CountWalkFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("countwalk unsorted derived min fallback")
    }
}

impl std::error::Error for CountWalkFallback {}

/// Physical record and [`CountWalkPlan`] layout for `FusedDictGroupExec`.
#[derive(Clone)]
struct EngineCountWalkLayout {
    desc: crate::engine::RecordDesc,
    cw_plan: crate::engine::countwalk::CountWalkPlan,
    use_parted_having: bool,
    parted_floor: crate::engine::countwalk::PartHavingFloor,
    count_slot: usize,
    sum_len_slot: Option<usize>,
    min_len_slot: Option<usize>,
    max_len_slot: Option<usize>,
    min_code_slot: usize,
    max_code_slot: Option<usize>,
    length_metric: crate::storage::dictionary::derive::DerivedLengthMetric,
    requires_length: bool,
    has_min_same_col: bool,
    native_prefix_pattern: Option<crate::storage::dictionary::derive::PrefixDelimPattern>,
    having_min_count: Option<u64>,
    null_source_bytes: Option<Vec<u8>>,
    null_source_fp: Option<[u64; 2]>,
    null_source_fault: Option<String>,
}

impl EngineCountWalkLayout {
    /// Builds and validates the [`CountWalkPlan`] and physical record layout.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Plan`] if descriptor construction or plan
    /// validation fails.
    fn try_new(
        spec: &FusedDictGroupSpec,
        having: Option<DictHavingCountFloor>,
        cancel: CancellationToken,
    ) -> DataFusionResult<Self> {
        use crate::storage::dictionary::derive::DerivedLengthMetric;
        use crate::engine::countwalk::{CountWalkPlan, REFERENCE_DECLINE_WEIGHTS};
        use crate::vortex_engine::dict_eval::{NativeKernel, detect_native_kernel};

        let length_metric = countwalk_length_metric(&spec.aggs).ok_or_else(|| {
            DataFusionError::Plan("mixed length metrics are unsupported in CountWalk".to_owned())
        })?;
        let requires_length = length_metric != DerivedLengthMetric::None;
        let has_min_same_col = spec
            .aggs
            .iter()
            .any(|a| matches!(a, DictGroupAggKind::MinSameCol { .. }));
        let s = build_countwalk_slot_layout(spec, having)?;
        let pattern = spec.key_expr.as_ref().and_then(|expr| {
            let input_schema = Arc::new(arrow::datatypes::Schema::new(vec![Arc::clone(
                &spec.source_field,
            )]));
            match detect_native_kernel(expr, &input_schema) {
                Some(NativeKernel::PrefixDelimExtract(p)) => Some(p),
                _ => None,
            }
        });
        let cw_plan = CountWalkPlan {
            desc: s.desc.clone(),
            slot_ops: Arc::from(s.slot_ops),
            append_part_key: s.use_parted_having,
            requires_length,
            expected_length_metric: length_metric,
            width: 1,
            decline_weights: REFERENCE_DECLINE_WEIGHTS,
            strategy: crate::engine::countwalk::CountWalkStrategy::PartWide,
            cancel,
        };
        cw_plan.validate()?;
        let nk = eval_null_source_key(spec, pattern)?;
        Ok(Self {
            desc: s.desc,
            cw_plan,
            use_parted_having: s.use_parted_having,
            parted_floor: s.parted_floor,
            count_slot: 0,
            sum_len_slot: s.sum_len_slot,
            min_len_slot: s.min_len_slot,
            max_len_slot: s.max_len_slot,
            min_code_slot: s.min_code_slot,
            max_code_slot: s.max_code_slot,
            length_metric,
            requires_length,
            has_min_same_col,
            native_prefix_pattern: pattern,
            having_min_count: having.map(|hf| hf.min_count),
            null_source_bytes: nk.bytes,
            null_source_fp: nk.fp,
            null_source_fault: nk.fault,
        })
    }
}

/// Cached retained dictionary handle shared across batches on one [`CountWalk`] worker.
#[derive(Clone)]
struct RetainedCountWalkDict {
    _source: vortex::array::ArrayRef,
    dict_slice: DictValuesSlice,
    dict_len: usize,
    is_sorted: bool,
    has_newline: bool,
    base_part_id: u32,
    flushes_done: usize,
    /// Completed counter drains, counted apart from `flushes_done`'s emitted `MIN` parts.
    drains_done: usize,
}

impl RetainedCountWalkDict {
    /// Returns `true` when live codes are expected to recur in later drains: after a
    /// completed drain (`drains_done`, counted even when every code was filtered or NULL
    /// and no bucket or `MIN` part was emitted), or for a dictionary past the mandatory
    /// dense domain whose counter stayed sparse (`!counter_dense`) and so drains every
    /// [`COUNTWALK_SPARSE_FLUSH_CODES`] live codes. A dense-counted first drain visits each
    /// code once, so it prepares none.
    fn expects_code_reuse(&self, counter_dense: bool) -> bool {
        self.drains_done > 0 || (self.dict_len > crate::engine::countwalk::PERCODE_CODE_DOMAIN && !counter_dense)
    }
}

#[path = "countwalk_counter.rs"]
mod countwalk_counter;
use countwalk_counter::ensure_live_scratch_reserved;

/// Sparse live-code flush threshold so dictionaries counted sparsely (past the dense
/// counter admission) stay strictly bounded in worker-local evaluation memory.
const COUNTWALK_SPARSE_FLUSH_CODES: usize = 16_384;

/// Live codes looked up ahead of their fold, so the prepared mapping decides which
/// source dictionary entries (misses only) are prefetched. Entries stay valid until
/// folded because a drain's codes are distinct and mid-drain inserts touch other codes.
const COUNTWALK_LOOKAHEAD: usize = 16;

/// Fast Fibonacci-mix hasher for `u32` dictionary codes in [`LocalCodeCounter`].
#[derive(Default)]
struct CodeMixHasher(u64);

impl std::hash::Hasher for CodeMixHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(b);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Worker-local code frequency counter accumulating selected dictionary codes
/// across consecutive batches sharing the same dictionary before derived-key
/// evaluation or length measurement.
struct LocalCodeCounter {
    id_key: DictIdentity,
    dict_len: usize,
    is_dense: bool,
    /// Distinct codes the dense counter holds since its last drain; the dense
    /// counter keeps no touched list and drains by walking its code domain.
    dense_live: usize,
    sparse_counts: HashMap<u32, u64, std::hash::BuildHasherDefault<CodeMixHasher>>,
    dense_counts: Vec<u64>,
}

impl LocalCodeCounter {
    /// Creates an empty [`LocalCodeCounter`].
    fn new() -> Self {
        Self {
            id_key: DictIdentity::UNBOUND,
            dict_len: 0,
            is_dense: false,
            dense_live: 0,
            sparse_counts: HashMap::with_hasher(std::hash::BuildHasherDefault::default()),
            dense_counts: Vec::new(),
        }
    }

    /// Returns `true` when at least one code has been counted since the last flush.
    fn is_empty(&self) -> bool {
        self.dense_live == 0 && self.sparse_counts.is_empty()
    }

    /// Returns the number of distinct live codes accumulated since the last flush.
    fn live_len(&self) -> usize {
        if self.is_dense {
            self.dense_live
        } else {
            self.sparse_counts.len()
        }
    }

    /// Counts valid codes in one decoded tile (`codes`, `validity`) with
    /// dense/sparse dispatch and tile validity hoisted outside the per-row loop,
    /// returning `(null_rows, valid_rows)`.
    ///
    /// # Errors
    /// Returns [`DataFusionError::Execution`] if any valid code `>= dict_len`, or
    /// [`DataFusionError::Internal`] if the dense buffer is not sized for `dict_len`.
    #[inline]
    fn record_tile(
        &mut self,
        dict_len: usize,
        codes: &[u32],
        validity: vortex::encodings::fastlanes::TileValidity<'_>,
    ) -> DataFusionResult<(usize, usize)> {
        if matches!(
            validity,
            vortex::encodings::fastlanes::TileValidity::AllNull
        ) {
            return Ok((codes.len(), 0));
        }
        if self.is_dense {
            self.record_tile_dense(dict_len, codes, validity)
        } else {
            self.record_tile_sparse(dict_len, codes, validity)
        }
    }

    /// Dense per-tile counting over hoisted `dense_counts[..dict_len]`.
    #[inline]
    fn record_tile_dense(
        &mut self,
        dict_len: usize,
        codes: &[u32],
        validity: vortex::encodings::fastlanes::TileValidity<'_>,
    ) -> DataFusionResult<(usize, usize)> {
        use vortex::encodings::fastlanes::TileValidity;

        let Some(counts) = self.dense_counts.get_mut(..dict_len) else {
            return Err(DataFusionError::Internal(
                "LocalCodeCounter dense buffer smaller than dict_len".to_owned(),
            ));
        };
        let live = &mut self.dense_live;
        match validity {
            TileValidity::AllNull => Ok((codes.len(), 0)),
            TileValidity::AllValid => {
                for &code in codes {
                    let Some(slot) = counts.get_mut(code as usize) else {
                        return Err(DataFusionError::Execution(format!(
                            "dict code {code} exceeds dict_len {dict_len}"
                        )));
                    };
                    *live += usize::from(*slot == 0);
                    *slot += 1;
                }
                Ok((0, codes.len()))
            }
            TileValidity::Mask(mask) => {
                let check_len = codes.len().min(mask.len());
                let (mut null_rows, mut valid_rows) = (codes.len() - check_len, 0_usize);
                for (&code, &is_valid) in codes[..check_len].iter().zip(&mask[..check_len]) {
                    if !is_valid {
                        null_rows += 1;
                        continue;
                    }
                    let Some(slot) = counts.get_mut(code as usize) else {
                        return Err(DataFusionError::Execution(format!(
                            "dict code {code} exceeds dict_len {dict_len}"
                        )));
                    };
                    *live += usize::from(*slot == 0);
                    *slot += 1;
                    valid_rows += 1;
                }
                Ok((null_rows, valid_rows))
            }
        }
    }

    /// Sparse per-tile counting over `sparse_counts`.
    #[inline]
    fn record_tile_sparse(
        &mut self,
        dict_len: usize,
        codes: &[u32],
        validity: vortex::encodings::fastlanes::TileValidity<'_>,
    ) -> DataFusionResult<(usize, usize)> {
        use vortex::encodings::fastlanes::TileValidity;

        let sparse = &mut self.sparse_counts;
        match validity {
            TileValidity::AllNull => Ok((codes.len(), 0)),
            TileValidity::AllValid => {
                for &code in codes {
                    if (code as usize) >= dict_len {
                        return Err(DataFusionError::Execution(format!(
                            "dict code {code} exceeds dict_len {dict_len}"
                        )));
                    }
                    *sparse.entry(code).or_insert(0) += 1;
                }
                Ok((0, codes.len()))
            }
            TileValidity::Mask(mask) => {
                let check_len = codes.len().min(mask.len());
                let (mut null_rows, mut valid_rows) = (codes.len() - check_len, 0_usize);
                for (&code, &is_valid) in codes[..check_len].iter().zip(&mask[..check_len]) {
                    if !is_valid {
                        null_rows += 1;
                        continue;
                    }
                    if (code as usize) >= dict_len {
                        return Err(DataFusionError::Execution(format!(
                            "dict code {code} exceeds dict_len {dict_len}"
                        )));
                    }
                    *sparse.entry(code).or_insert(0) += 1;
                    valid_rows += 1;
                }
                Ok((null_rows, valid_rows))
            }
        }
    }
}

/// Shared immutable inputs across [`run_countwalk_scan_worker`] tasks.
struct CountWalkScanShared {
    scheduler: Arc<MorselScheduler>,
    scan_pool: Arc<SharedFileScanPool>,
    parallel_row_range: bool,
    spec: Arc<FusedDictGroupSpec>,
    layout: Arc<EngineCountWalkLayout>,
    object_store: Arc<dyn ObjectStore>,
    cancel: Option<CancellationToken>,
    work_diag: Option<DictWorkDiagnosticCounts>,
    substrate: DictGroupSubstrateMetrics,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    next_part_id: Arc<std::sync::atomic::AtomicU32>,
    worker_count: usize,
    t1_words: usize,
    cw_words: usize,
    #[cfg(test)]
    worker_barrier: Option<Arc<tokio::sync::Barrier>>,
    #[cfg(test)]
    active_workers: Option<Arc<AtomicUsize>>,
}

/// Worker-local output returned from [`run_countwalk_scan_worker`].
struct CountWalkWorkerOutput {
    store: crate::engine::block_store::BlockStore,
    parts: WorkerParts<RetainedPartSource>,
    null_group: NullGroupState,
    decline_counts: crate::engine::countwalk::CountWalkDeclineCounts,
}

/// Mutable state owned exclusively by one [`CountWalk`] scan worker.
struct CountWalkWorkerState<'a> {
    shared: &'a CountWalkScanShared,
    t1: crate::engine::t1::T1<'a>,
    cw: crate::engine::countwalk::CountWalk<'a>,
    store: crate::engine::block_store::BlockStore,
    lane: crate::vortex_scan::prepared_lanes::PreparedLaneStorage,
    ctx: vortex::array::ExecutionCtx,
    derived_res: FusedReservation,
    derived_caches: DerivedDictCodeCache,
    seen_dicts: HashMap<DictCacheKey, RetainedCountWalkDict>,
    code_counter: LocalCodeCounter,
    active_cw_dict_key: DictCacheKey,
    decline_counts: crate::engine::countwalk::CountWalkDeclineCounts,
    local_parts: Vec<(u32, RetainedPartSource)>,
    /// Charge for `local_parts` and the Arrow fallback conversions it retains.
    part_charge: RetainedPartCharge,
    null_group: NullGroupState,
    scan_counts: WorkerScanCounts,
    segments_scanned: usize,
    input_rows: usize,
    fc_scratch: Option<crate::vortex_scan::FrontCodedResolveScratch>,
    live_scratch: Vec<(u32, u64)>,
    chunk_scratch: CountWalkChunkScratch,
    active_borrowed: Option<(DictCacheKey, bool)>,
    miss_buf: Vec<u8>,
}

impl CountWalkWorkerState<'_> {
    /// Registers `source` and allocates its globally unique `part_id`, charging its
    /// directory slot plus the `payload_bytes` it owns exclusively.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `u32` part IDs are exhausted
    /// or the pool refuses the retained part.
    fn register_part(&mut self, source: RetainedPartSource, payload_bytes: usize) -> DataFusionResult<u32> {
        let part_id = self.shared.next_part_id.fetch_add(1, Ordering::Relaxed);
        if part_id == u32::MAX {
            return Err(DataFusionError::ResourcesExhausted(
                "part_id space exhausted".to_owned(),
            ));
        }
        self.part_charge.push(&mut self.local_parts, part_id, source, payload_bytes)?;
        Ok(part_id)
    }

    /// Resolves and pins `values` once per unique dictionary identity key across
    /// batches, admitting the dictionary directory's growth before inserting.
    ///
    /// For native prefix-derived keys with original `MIN`/`MAX`, strictly
    /// byte-sorted front-coded fingerprint entries stay encoded with
    /// `is_sorted = true`; unsorted entries expand through the charged
    /// front-coded expansion owner with fingerprint-only admission disabled,
    /// leaving `seen_dicts` and `local_parts` untouched on refusal or fallback.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, dictionary slice resolution or expansion
    /// errors, [`CountWalkFallback`] when an unsorted fingerprint entry lacks
    /// an expandable raw source, directory or part admission refusals
    /// ([`DataFusionError::ResourcesExhausted`]), and `part_id` exhaustion.
    fn retain_dict_entry(
        &mut self,
        values: &vortex::array::ArrayRef,
    ) -> DataFusionResult<Option<(DictCacheKey, RetainedCountWalkDict)>> {
        use crate::fused::dictionary::resolve_dict_values_slice;

        check_cw_cancel(self.shared.cancel.as_ref())?;
        let (unwrapped, id_key) = dict_values_identity_key(values);
        if let Some(existing) = self.seen_dicts.get(&id_key) {
            return Ok(Some((id_key, existing.clone())));
        }
        let derived_orig_extrema = self.shared.layout.native_prefix_pattern.is_some()
            && needs_orig_extrema((self.shared.layout.as_ref(), false, true));
        let Some(mut dict_slice) =
            resolve_dict_values_slice(values, &mut self.ctx, self.shared.cancel.as_ref(), true)?
        else {
            return Ok(None);
        };
        let mut is_sorted = dict_slice.is_sorted();
        if derived_orig_extrema
            && let DictValuesSlice::FrontCodedFingerprints(ref fp_entry) = dict_slice
        {
            if fp_entry.is_strictly_byte_sorted() {
                is_sorted = true;
            } else {
                let expanded = if let Some(d) = crate::vortex_scan::DeferredFrontCoded::detect(values, &self.ctx) {
                    d.expand(&mut self.ctx)?
                } else if crate::vortex_scan::extract_front_coded_fingerprints(&unwrapped).is_some() {
                    crate::vortex_scan::expand_front_coded_values_for_arrow(unwrapped.clone(), &mut self.ctx)?
                } else {
                    return Err(DataFusionError::External(Box::new(CountWalkFallback)));
                };
                if expanded.addr() == fp_entry.raw_encoded().addr() {
                    return Err(DataFusionError::External(Box::new(CountWalkFallback)));
                }
                let Some(resolved) =
                    resolve_dict_values_slice(&expanded, &mut self.ctx, self.shared.cancel.as_ref(), false)?
                else {
                    return Err(DataFusionError::External(Box::new(CountWalkFallback)));
                };
                is_sorted = resolved.is_sorted();
                dict_slice = resolved;
            }
        }
        let dict_len = dict_slice.len();
        let has_newline = match &dict_slice {
            DictValuesSlice::Flat(retained) => retained.flat().bytes.contains(&b'\n'),
            DictValuesSlice::VarBinView { .. } | DictValuesSlice::FrontCodedFingerprints(_) => true,
        };
        self.part_charge.admit_map_slot(&mut self.seen_dicts, 0)?;
        let base_part_id = self.register_part(RetainedPartSource::Dict(dict_slice.clone()), 0)?;
        let entry = RetainedCountWalkDict {
            _source: unwrapped,
            dict_slice,
            dict_len,
            is_sorted,
            has_newline,
            base_part_id,
            flushes_done: 0,
            drains_done: 0,
        };
        self.seen_dicts.insert(id_key, entry.clone());
        Ok(Some((id_key, entry)))
    }

    /// Clears transient derived state and releases its memory pool reservation.
    fn clear_segment_derived_state(&mut self) {
        self.seen_dicts.clear();
        self.derived_caches.clear();
        self.code_counter = LocalCodeCounter::new();
        self.active_cw_dict_key = DictIdentity::UNBOUND;
        self.live_scratch = Vec::new();
        self.active_borrowed = None;
        self.miss_buf = Vec::new();
        self.chunk_scratch.release_all();
        let _ = self.derived_res.sync_exact(0);
    }

    /// Updates scan counters and dispatches `batch` into [`CountWalk`] or fallback,
    /// retaining dictionary identity and local code counts across consecutive batches.
    ///
    /// # Errors
    ///
    /// Propagates execution, cancellation, or reservation errors from batch consumption.
    fn record_and_consume_batch(&mut self, batch: VortexScanBatch) -> DataFusionResult<()> {
        let rows = match &batch {
            VortexScanBatch::Vortex(arr) => arr.len(),
            VortexScanBatch::Arrow(rb) => rb.num_rows(),
        };
        self.segments_scanned = self.segments_scanned.saturating_add(1);
        self.input_rows = self.input_rows.saturating_add(rows);
        match batch {
            VortexScanBatch::Arrow(rb) => {
                if rb.num_rows() > 0 {
                    let col = Arc::clone(rb.column(self.shared.spec.source_scan_col));
                    self.push_arrow_fallback(&col, None)
                } else {
                    Ok(())
                }
            }
            VortexScanBatch::Vortex(chunk) => {
                if chunk.is_empty() {
                    Ok(())
                } else {
                    self.consume_vortex_chunk(&chunk)
                }
            }
        }
    }

    /// Walks peeled `Chunked`/`Slice`/`StructArray` leaves with ancestor validity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates Vortex
    /// decode and leaf consumption errors.
    fn consume_vortex_chunk(&mut self, chunk: &vortex::array::ArrayRef) -> DataFusionResult<()> {
        use crate::vortex_engine::vector::{peel_chunked_and_slice, slice_validity};
        use vortex::array::arrays::StructArray;
        use vortex::array::arrays::struct_::StructArrayExt as _;
        use vortex::array::validity::Validity;

        let mut outer_spans = Vec::new();
        peel_chunked_and_slice(chunk, 0, chunk.len(), 0, &mut outer_spans);
        let mut col_spans = Vec::new();
        for (leaf, base_off, base_len, _) in outer_spans {
            if base_len == 0 {
                continue;
            }
            check_cw_cancel(self.shared.cancel.as_ref())?;
            let struct_arr = leaf
                .execute::<StructArray>(&mut self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let struct_val = struct_arr
                .as_ref()
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let base_anc = if base_off == 0 && base_len == struct_arr.len() {
                struct_val
            } else {
                slice_validity(&struct_val, base_off, base_len)?
            };
            col_spans.clear();
            peel_chunked_and_slice(
                struct_arr.unmasked_field(self.shared.spec.source_scan_col),
                base_off,
                base_len,
                0,
                &mut col_spans,
            );
            for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
                check_cw_cancel(self.shared.cancel.as_ref())?;
                if span_len == 0 {
                    continue;
                }
                let span_anc = if local_start == 0 && span_len == base_len {
                    base_anc.clone()
                } else {
                    slice_validity(&base_anc, local_start, span_len)?
                };
                if matches!(span_anc, Validity::AllInvalid) {
                    self.consume_source_nulls(span_len as u64)?;
                    continue;
                }
                self.consume_col_leaf(col_leaf.clone(), span_off..span_off + span_len, &span_anc)?;
            }
        }
        Ok(())
    }

    /// Routes `count` SQL `NULL` source rows into `null_source_fp` (e.g.
    /// `COALESCE`) or `self.null_group`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if evaluating the expression on SQL
    /// `NULL` faulted, or propagates `T1` spill errors.
    fn consume_source_nulls(&mut self, count: u64) -> DataFusionResult<()> {
        use crate::engine::key::CodeRepresentative;
        use crate::engine::{open_record_keys, set_record_valid};

        if let Some(ref err) = self.shared.layout.null_source_fault {
            return Err(DataFusionError::Execution(err.clone()));
        }
        let Some(fp) = self.shared.layout.null_source_fp else {
            self.null_group.add_source_nulls(count);
            return Ok(());
        };
        if count == 0 {
            return Ok(());
        }
        let l = &self.shared.layout;
        let (mut rec, keys) = ([0_u64; 16], [fp[0], fp[1], u64::from(u32::MAX)]);
        let slice = &mut rec[..l.desc.words];
        open_record_keys(&l.desc, slice, &keys[..l.desc.key_words]);
        slice[l.desc.slots[l.count_slot].offset] = count;
        set_record_valid(&l.desc, slice, l.count_slot);
        slice[l.desc.slots[l.min_code_slot].offset] = CodeRepresentative::new(u32::MAX, 0).word();
        set_record_valid(&l.desc, slice, l.min_code_slot);
        self.t1.push(slice, &mut CacheYieldingSink { store: &mut self.store, cache: &mut self.derived_caches })
    }

    /// Consumes one leaf array, preserving dictionary identity through nested
    /// `Shared`, `Slice`, `Masked`, `Filter`, and `Chunked` layers before
    /// falling back to Arrow only for non-dictionary or ineligible leaves.
    ///
    /// # Errors
    ///
    /// Propagates Vortex decode, dictionary evaluation, or `T1` spill errors.
    fn consume_col_leaf(
        &mut self,
        col_leaf: vortex::array::ArrayRef,
        range: std::ops::Range<usize>,
        ancestor: &vortex::array::validity::Validity,
    ) -> DataFusionResult<()> {
        use crate::engine::countwalk::CountWalkDeclineReason;
        use vortex::array::{IntoArray as _, arrays::DictArray};

        let mut leaves = Vec::new();
        unwrap_dict_leaves(col_leaf, range, vec![ancestor.clone()], &mut leaves)?;
        for leaf in leaves {
            match leaf {
                UnwrappedDictLeaf::AllNull(n) => self.consume_source_nulls(n as u64)?,
                UnwrappedDictLeaf::Dict {
                    values,
                    codes_span,
                    ancestors,
                } => {
                    if !self.try_consume_dict_span(&values, codes_span.clone(), &ancestors)? {
                        let real_values = decode_fp_entry_for_arrow(values, &mut self.ctx)?;
                        let fallback_arr = DictArray::try_new(codes_span, real_values)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                            .into_array();
                        self.consume_arrow_column_from_vortex(fallback_arr, &ancestors)?;
                    }
                }
                UnwrappedDictLeaf::NonDict { leaf, ancestors } => {
                    self.decline_counts
                        .record(CountWalkDeclineReason::UnsupportedEncoding);
                    let real_leaf = decode_fp_entry_for_arrow(leaf, &mut self.ctx)?;
                    self.consume_arrow_column_from_vortex(real_leaf, &ancestors)?;
                }
            }
        }
        Ok(())
    }

    /// Routes one `Dict(values, codes_span)` span onto Q27 or local-code [`CountWalk`].
    ///
    /// # Errors
    ///
    /// Propagates dictionary preparation, evaluation, reservation, or `T1` spill errors.
    fn try_consume_dict_span(
        &mut self,
        values: &vortex::array::ArrayRef,
        codes_span: vortex::array::ArrayRef,
        ancestors: &[vortex::array::validity::Validity],
    ) -> DataFusionResult<bool> {
        use crate::storage::dictionary::derive::DerivedLengthMetric;

        if self.shared.spec.key_expr.is_none()
            && self.shared.layout.length_metric == DerivedLengthMetric::ByteLength
            && self.shared.layout.native_prefix_pattern.is_none()
            && let Some(ok) = self.try_consume_q27_prepared_lane(values, &codes_span, ancestors)?
        {
            return Ok(ok);
        }
        self.try_consume_local_code_countwalk(values, codes_span, ancestors)
    }

    /// Attempts Q27 prepared identity dictionary fast-path over `(values, codes_span)`.
    ///
    /// # Errors
    ///
    /// Propagates lane decode, memory reservation, cancellation, or `T1` spill errors.
    fn try_consume_q27_prepared_lane(
        &mut self,
        values: &vortex::array::ArrayRef,
        codes_span: &vortex::array::ArrayRef,
        ancestors: &[vortex::array::validity::Validity],
    ) -> DataFusionResult<Option<bool>> {
        use crate::engine::countwalk::{CountWalkDeclineReason, PERCODE_CODE_DOMAIN};
        use crate::storage::dictionary::key::FingerprintKeys;
        use crate::vortex_scan::prepared_lanes::TILE_ROWS;
        use crate::vortex_scan::prepared_lanes::dict::{
            PreparedDictLane, PreparedDictOptions,
        };
        use vortex::array::{IntoArray as _, arrays::DictArray};

        let Ok(dict_arr) = DictArray::try_new(codes_span.clone(), values.clone()) else {
            return Ok(None);
        };
        let opts = PreparedDictOptions::new(FingerprintKeys::process(), true, true, false)
            .with_pool(&self.shared.pool);
        let opts = match self.shared.cancel.as_ref() {
            Some(c) => opts.with_cancel(c),
            None => opts,
        };
        let Some(lane) =
            PreparedDictLane::try_open(&dict_arr.into_array(), ancestors, opts, &mut self.ctx)?
        else {
            self.decline_counts
                .record(CountWalkDeclineReason::MissingPreparation);
            return Ok(None);
        };
        let dict_len = lane.binding().dict_len();
        if dict_len > PERCODE_CODE_DOMAIN {
            self.decline_counts
                .record(CountWalkDeclineReason::Cardinality);
            return Ok(None);
        }
        let (Some(fps), Some(lens)) = (
            lane.binding().fingerprints_slice(),
            lane.binding().byte_lengths_slice(),
        ) else {
            self.decline_counts
                .record(CountWalkDeclineReason::MissingPreparation);
            return Ok(None);
        };
        let Some((_, entry)) = self.retain_dict_entry(values)? else {
            self.decline_counts
                .record(CountWalkDeclineReason::UnsupportedEncoding);
            return Ok(None);
        };
        if !self.code_counter.is_empty() {
            self.flush_pending_counter()?;
        }
        self.flush_active_borrowed()?;
        let (part_id, slice, span_len, mut off) =
            (entry.base_part_id, entry.dict_slice, lane.len(), 0_usize);
        let mut total_source_nulls = 0_u64;
        while off < span_len {
            check_cw_cancel(self.shared.cancel.as_ref())?;
            let end = (off + TILE_ROWS).min(span_len);
            let q27 = lane
                .decode_q27_tile(off..end, false, &mut self.lane)
                .map_err(df_vortex_err)?;
            let null_rows = q27.tile_rows.saturating_sub(q27.selected_rows.len());
            total_source_nulls = total_source_nulls.saturating_add(null_rows as u64);
            if !q27.selected_codes.is_empty() {
                dispatch_q27_tile(
                    (&mut self.cw, &mut self.t1, &mut CacheYieldingSink { store: &mut self.store, cache: &mut self.derived_caches }, self.shared),
                    (part_id, dict_len, fps, lens, &slice),
                    (q27.selected_codes, q27.selected_lengths),
                )?;
            }
            off = end;
        }
        if total_source_nulls > 0 {
            self.consume_source_nulls(total_source_nulls)?;
        }
        Ok(Some(true))
    }

    /// Accumulates selected local dictionary codes in bounded worker memory,
    /// deferring expression evaluation, length measurement, and fingerprint
    /// computation until distinct live codes are flushed.
    ///
    /// # Errors
    ///
    /// Propagates lane preparation, bounds, expression, reservation, or `T1` spill errors.
    fn try_consume_local_code_countwalk(
        &mut self,
        values: &vortex::array::ArrayRef,
        codes_span: vortex::array::ArrayRef,
        ancestors: &[vortex::array::validity::Validity],
    ) -> DataFusionResult<bool> {
        use crate::engine::countwalk::CountWalkDeclineReason;
        use crate::vortex_scan::prepared_lanes::TILE_ROWS;

        let Some((id_key, entry)) = self.retain_dict_entry(values)? else {
            self.decline_counts
                .record(CountWalkDeclineReason::UnsupportedEncoding);
            return Ok(false);
        };
        let Some((prep, _mat_res)) =
            prepare_countwalk_code_lane(codes_span, ancestors, &self.shared.pool, &mut self.ctx)?
        else {
            self.decline_counts
                .record(CountWalkDeclineReason::MissingPreparation);
            return Ok(false);
        };
        if self.active_cw_dict_key != id_key {
            if !self.code_counter.is_empty() {
                self.flush_pending_counter()?;
            }
            self.flush_active_borrowed()?;
            self.active_cw_dict_key = id_key;
            let live_bytes = self.counter_live_bytes();
            let key = (id_key, entry.dict_len);
            self.code_counter.reset_for_dict_with_live(key, live_bytes, &self.shared.pool, &mut self.derived_res)?;
        }
        let (span_len, mut local_u32, mut off) = (prep.len(), [0_u32; TILE_ROWS], 0_usize);
        const { assert!(TILE_ROWS <= COUNTWALK_SPARSE_FLUSH_CODES, "one tile fits an empty sparse chunk") };
        while off < span_len {
            check_cw_cancel(self.shared.cancel.as_ref())?;
            let end = (off + TILE_ROWS).min(span_len);
            if !self.code_counter.is_dense
                && self.code_counter.live_len().saturating_add(end - off) > COUNTWALK_SPARSE_FLUSH_CODES
            {
                self.flush_pending_counter()?;
            }
            let (source_nulls, valid_rows) = {
                let tile = prep
                    .decode_tile(off..end, &mut self.lane)
                    .map_err(df_vortex_err)?;
                let Some((codes, validity)) = extract_u32_slice_opt(tile, &mut local_u32)? else {
                    self.decline_counts
                        .record(CountWalkDeclineReason::UnsupportedEncoding);
                    return Ok(false);
                };
                self.code_counter
                    .record_tile(entry.dict_len, codes, validity)?
            };
            if source_nulls > 0 {
                self.consume_source_nulls(source_nulls as u64)?;
            }
            if valid_rows > 0
                && let Some(diag) = self.shared.work_diag.as_ref()
            {
                diag.code_domain_rows.add(valid_rows);
            }
            off = end;
        }
        Ok(true)
    }

    /// Returns the live-code scratch and miss-buffer bytes charged beside the
    /// counter on `derived_res`.
    fn counter_live_bytes(&self) -> usize {
        self.live_scratch
            .capacity()
            .saturating_mul(size_of::<(u32, u64)>())
            .saturating_add(self.miss_buf.capacity())
    }

    /// Evaluates derived keys and lengths once per distinct live code in
    /// `self.code_counter` by streaming bounded [`COUNTWALK_SPARSE_FLUSH_CODES`]
    /// chunks directly into `T1` without materializing the full dictionary.
    /// The drain's governed table is released when it ends, on success or
    /// error, so the next election can evict it.
    ///
    /// # Errors
    ///
    /// Propagates UTF-8 validation, expression evaluation, reservation,
    /// cancellation, or `T1` spill errors.
    fn flush_pending_counter(&mut self) -> DataFusionResult<()> {
        if self.code_counter.is_empty() {
            return Ok(());
        }
        let id_key = self.active_cw_dict_key;
        let Some(mut entry) = self.seen_dicts.get(&id_key).cloned() else {
            return Err(DataFusionError::Internal(
                "missing retained dictionary for active local code counter".to_owned(),
            ));
        };
        let mut live = std::mem::take(&mut self.live_scratch);
        let res = self.stream_pending_counter_chunks(id_key, &mut entry, &mut live);
        live.clear();
        self.live_scratch = live;
        self.derived_caches.governed = None;
        res
    }

    /// Flushes any active borrowed derived run and bucket table to `T1`.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when `T1` or BlockStore admission fails.
    fn flush_active_borrowed(&mut self) -> DataFusionResult<()> {
        self.flush_active_borrowed_buckets(true)
    }

    /// Flushes `chunk_scratch.table` (and optionally `carried`) to `T1`.
    ///
    /// # Errors
    /// Returns [`DataFusionError`] when the retained dictionary is missing or `T1`/BlockStore admission fails.
    fn flush_active_borrowed_buckets(&mut self, flush_carried: bool) -> DataFusionResult<()> {
        let Some((id_key, has_derived)) = self.active_borrowed else {
            return Ok(());
        };
        if flush_carried {
            self.active_borrowed = None;
        }
        let Some(entry) = self.seen_dicts.get(&id_key).cloned() else {
            return Err(DataFusionError::Internal(
                "missing retained dictionary for active borrowed state".to_owned(),
            ));
        };
        let lay = &self.shared.layout;
        if flush_carried {
            let mut ctx = BorrowedDerivedCtx {
                dict_slice: &entry.dict_slice,
                fc_scratch: &mut self.fc_scratch,
                pattern: lay.native_prefix_pattern,
                check_tail_newline: entry.has_newline,
            };
            self.chunk_scratch
                .flush_carried_derived_with_ctx((lay, entry.is_sorted, has_derived), Some(&mut ctx))?;
        }
        if self.chunk_scratch.table_is_empty() {
            return Ok(());
        }
        let distinct_per_flush = !entry.is_sorted
            && lay.has_min_same_col
            && self.shared.spec.key_expr.is_some();
        let part_id = if distinct_per_flush && entry.flushes_done > 0 {
            self.register_part(RetainedPartSource::Dict(entry.dict_slice.clone()), 0)?
        } else {
            entry.base_part_id
        };
        if let Some(slot) = self.seen_dicts.get_mut(&id_key) {
            slot.flushes_done = slot.flushes_done.saturating_add(1);
        }
        flush_derived_buckets_keep_carried(
            lay,
            part_id,
            &mut self.chunk_scratch,
            (&mut self.t1, &mut CacheYieldingSink { store: &mut self.store, cache: &mut self.derived_caches }),
            self.shared.cancel.as_ref(),
        )
    }

    /// Streams bounded [`COUNTWALK_SPARSE_FLUSH_CODES`] chunks from
    /// `self.code_counter` through `live` and consumes each chunk immediately.
    ///
    /// # Errors
    /// Propagates live-scratch reservation, cancellation, part registration, source decode,
    /// null routing, and `T1` spill errors.
    fn stream_pending_counter_chunks(
        &mut self,
        id_key: DictCacheKey,
        entry: &mut RetainedCountWalkDict,
        live: &mut Vec<(u32, u64)>,
    ) -> DataFusionResult<()> {
        use crate::storage::dictionary::derive::DerivedLengthMetric;

        ensure_live_scratch_reserved(live, &self.code_counter, self.miss_buf.capacity(), &mut self.derived_res)?;
        let (spec, lay) = (&self.shared.spec, &self.shared.layout);
        let single_col_pred = || spec.vortex_source.predicate().filter(|p| is_single_col_expr(p, spec.source_field.name()));
        let pred = spec.has_filter.then(single_col_pred).flatten();
        let has_derived = spec.key_expr.is_some() || lay.native_prefix_pattern.is_some();
        let is_fc_nonderived = !has_derived
            && pred.is_none()
            && lay.length_metric == DerivedLengthMetric::ByteLength
            && matches!(&entry.dict_slice, DictValuesSlice::FrontCodedFingerprints(_));
        let need_expr = lay.native_prefix_pattern.is_none() && spec.key_expr.is_some();
        let pred_inline = pred
            .is_none_or(|p| eval_inline_str_pred_value(p, spec.source_field.name(), None).is_some());
        let use_borrowed = !is_fc_nonderived && !need_expr && pred_inline;
        if !use_borrowed {
            self.flush_active_borrowed()?;
        }
        self.derived_caches.governed = if use_borrowed { self.governed_derived_table(entry, pred) } else { None };
        let distinct_per_flush = !entry.is_sorted && lay.has_min_same_col && spec.key_expr.is_some();
        self.derived_caches.drain_live = if entry.drains_done > 0 { self.code_counter.live_len() } else { 0 };
        let mut cursor = self.code_counter.begin_drain();
        while self.code_counter.next_live_chunk(&mut cursor, live)? {
            check_cw_cancel(self.shared.cancel.as_ref())?;
            if use_borrowed {
                self.flush_borrowed_live_code_chunk(id_key, entry, live, pred, has_derived)?;
                continue;
            }
            let cur_flushes = self.seen_dicts.get(&id_key).map_or(entry.flushes_done, |s| s.flushes_done);
            let flush_part_id = if distinct_per_flush && cur_flushes > 0 {
                self.register_part(RetainedPartSource::Dict(entry.dict_slice.clone()), 0)?
            } else {
                entry.base_part_id
            };
            entry.flushes_done = cur_flushes.saturating_add(1);
            if let Some(slot) = self.seen_dicts.get_mut(&id_key) {
                slot.flushes_done = entry.flushes_done;
            }
            if is_fc_nonderived
                && let DictValuesSlice::FrontCodedFingerprints(fp_entry) = &entry.dict_slice
            {
                let fp_entry = Arc::clone(fp_entry);
                self.flush_front_coded_non_derived_chunk(&fp_entry, flush_part_id, live)?;
            } else {
                self.flush_arena_live_code_chunk(entry, flush_part_id, live, pred, has_derived)?;
            }
        }
        if let Some(slot) = self.seen_dicts.get_mut(&id_key) {
            slot.drains_done = slot.drains_done.saturating_add(1);
        }
        Ok(())
    }

    /// Returns the governed cross-query [`DerivedDictTable`] of `entry`'s resident
    /// front-coded dictionary under this query's derived key, inline `pred`, and
    /// length metric, or `None` for other dictionaries, predicates without a
    /// compiled form, or while another worker builds it (this drain falls back).
    ///
    /// [`DerivedDictTable`]: crate::storage::dictionary::cache::DerivedDictTable
    fn governed_derived_table(&self, entry: &RetainedCountWalkDict, pred: Option<&Arc<dyn PhysicalExpr>>) -> Option<Arc<crate::storage::dictionary::cache::DerivedDictTable>> {
        use crate::storage::dictionary::derive::DerivedLengthMetric;

        let DictValuesSlice::FrontCodedFingerprints(fp_entry) = &entry.dict_slice else {
            return None;
        };
        let (spec, lay) = (&self.shared.spec, &self.shared.layout);
        let predicate = match pred {
            Some(p) => Some(classify_inline_str_pred(p, spec.source_field.name())?),
            None => None,
        };
        let derived = crate::storage::dictionary::cache::DerivedDictSpec {
            prefix_strip_www: lay.native_prefix_pattern.map(|p| p.strip_www),
            check_tail_newline: entry.has_newline,
            predicate,
            length: if lay.requires_length { lay.length_metric } else { DerivedLengthMetric::None },
        };
        crate::vortex_scan::derived_dict::DerivedTablePreparer::new(derived).governed_table(fp_entry, self.shared.cancel.as_ref())
    }

    /// Emits non-derived byte-length rows directly from cached front-coded
    /// fingerprints without decoding restart blocks into `arena`.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, null routing, or `T1` spill errors.
    fn flush_front_coded_non_derived_chunk(
        &mut self,
        fp_entry: &crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry,
        part_id: u32,
        live_chunk: &[(u32, u64)],
    ) -> DataFusionResult<()> {
        let lay = &self.shared.layout;
        let (mut rec, rw) = ([0_u64; 16], lay.desc.words);
        for (idx, &(code, count)) in live_chunk.iter().enumerate() {
            if idx.trailing_zeros() >= 10 {
                check_cw_cancel(self.shared.cancel.as_ref())?;
            }
            if !fp_entry.table.is_valid(code) {
                self.consume_source_nulls(count)?;
                continue;
            }
            let fp = fp_entry.table.fingerprints[code as usize];
            let code_len = if lay.requires_length {
                u64::from(fp_entry.byte_lengths.get(code as usize).copied().unwrap_or(0))
            } else {
                0
            };
            write_derived_bucket_record(
                lay,
                part_id,
                fp,
                (count, code_len.saturating_mul(count), code_len, code_len),
                (code, code),
                &mut rec[..rw],
                (&mut self.t1, &mut CacheYieldingSink { store: &mut self.store, cache: &mut self.derived_caches }),
            )?;
        }
        Ok(())
    }

    /// Evaluates expression-derived or non-inline-predicate chunks via
    /// `scratch.arena` and Arrow subchunk evaluation.
    ///
    /// # Errors
    ///
    /// Propagates predicate/expression evaluation, UTF-8, cancellation, memory
    /// reservation, or `T1` spill errors.
    fn flush_arena_live_code_chunk(
        &mut self,
        entry: &RetainedCountWalkDict,
        part_id: u32,
        live_chunk: &[(u32, u64)],
        pred: Option<&Arc<dyn PhysicalExpr>>,
        has_derived: bool,
    ) -> DataFusionResult<()> {
        use crate::engine::key::CodeRepresentative;
        use crate::storage::dictionary::derive::extract_prefix_delim_bytes;

        let (spec, lay) = (&self.shared.spec, &self.shared.layout);
        self.chunk_scratch.prepare_for_chunk(live_chunk.len())?;

        for subchunk in live_chunk.chunks(1_024) {
            check_cw_cancel(self.shared.cancel.as_ref())?;
            resolve_code_chunk_arena(
                &entry.dict_slice,
                subchunk,
                &mut self.chunk_scratch,
                &mut self.fc_scratch,
            )?;
            let derived_arr = eval_subchunk_pred_and_expr(
                subchunk,
                &self.chunk_scratch.arena,
                &self.chunk_scratch.spans,
                spec,
                lay.native_prefix_pattern.is_some(),
                pred,
                &mut self.chunk_scratch.keep,
            )?;
            for (i, &(code, count)) in subchunk.iter().enumerate() {
                if pred.is_some() && !self.chunk_scratch.keep[i] {
                    continue;
                }
                let Some((lo, hi)) = self.chunk_scratch.spans[i] else {
                    self.consume_source_nulls(count)?;
                    continue;
                };
                let code_len = measure_fallback_row_len(&self.chunk_scratch.arena[lo..hi], lay)?;
                let derived_span = if let Some(p) = lay.native_prefix_pattern {
                    let orig = &self.chunk_scratch.arena[lo..hi];
                    let slice = extract_prefix_delim_bytes(orig, p, true).0;
                    if slice.is_empty() {
                        Some((lo, lo))
                    } else if let Some(rel) =
                        (slice.as_ptr() as usize).checked_sub(orig.as_ptr() as usize)
                        && rel.saturating_add(slice.len()) <= orig.len()
                    {
                        Some((lo + rel, lo + rel + slice.len()))
                    } else {
                        self.chunk_scratch.tmp_buf.clear();
                        self.chunk_scratch.tmp_buf.extend_from_slice(slice);
                        None
                    }
                } else if let Some(ref da) = derived_arr {
                    if let Some(b) = arrow_bytes_at(da, i)? {
                        self.chunk_scratch.tmp_buf.clear();
                        self.chunk_scratch.tmp_buf.extend_from_slice(b);
                        None
                    } else {
                        let rep = CodeRepresentative::new(part_id, code);
                        self.null_group.add_derived_null_weighted(
                            rep,
                            count,
                            code_len,
                            Some(&self.chunk_scratch.arena[lo..hi]),
                        )?;
                        continue;
                    }
                } else {
                    Some((lo, hi))
                };
                fold_arena_derived_bucket(
                    &mut self.chunk_scratch,
                    (lay, entry.is_sorted, has_derived),
                    (code, count, code_len),
                    (lo, hi),
                    derived_span,
                )?;
            }
        }
        flush_derived_buckets(
            lay,
            part_id,
            &mut self.chunk_scratch,
            (&mut self.t1, &mut CacheYieldingSink { store: &mut self.store, cache: &mut self.derived_caches }),
            self.shared.cancel.as_ref(),
        )
    }

    /// Evaluates inline predicates, lengths, and native derived keys directly
    /// on borrowed dictionary entry slices, carrying active runs across chunks.
    /// Given the drain's governed dictionary-wide table ([`DerivedDictCodeCache::governed`]),
    /// every drain (the first included) folds from it. Otherwise, when [`RetainedCountWalkDict::expects_code_reuse`], each live code is prepared
    /// once into the dictionary-scope mapping and later hits fold from it without
    /// touching original bytes. The walk path is chosen once per chunk: an admitted
    /// dense mapping indexes entries directly, a sparse mapping with entries probes it
    /// through a lookahead ring, and an empty or absent mapping (no code can hit) skips
    /// lookups; only codes that will resolve original bytes are prefetched.
    ///
    /// # Errors
    ///
    /// Propagates UTF-8, cancellation, memory reservation, or `T1` spill errors.
    fn flush_borrowed_live_code_chunk(
        &mut self,
        id_key: DictCacheKey,
        entry: &RetainedCountWalkDict,
        live_chunk: &[(u32, u64)],
        pred: Option<&Arc<dyn PhysicalExpr>>,
        has_derived: bool,
    ) -> DataFusionResult<()> {
        let (spec, lay) = (&self.shared.spec, &self.shared.layout);
        let col_name = spec.source_field.name();
        if self.active_borrowed == Some((id_key, has_derived)) {
            self.chunk_scratch.ensure_borrowed_table_capacity(live_chunk.len())?;
        } else {
            self.flush_active_borrowed()?;
            self.chunk_scratch.prepare_for_borrowed_chunk(live_chunk.len())?;
            self.active_borrowed = Some((id_key, has_derived));
        }
        let governed = self.derived_caches.governed.clone();
        let mut cache = if governed.is_none() && entry.expects_code_reuse(self.code_counter.is_dense) { self.derived_caches.activate_dict(id_key, entry.dict_len) } else { None };
        let (shape, fast_pred) = ((lay.as_ref(), entry.is_sorted, has_derived), pred.and_then(|p| classify_inline_str_pred(p, col_name)));
        let mut walk = BorrowedCodeWalk {
            scratch: &mut self.chunk_scratch, dict_slice: &entry.dict_slice, has_newline: entry.has_newline, col_name, pred, fast_pred, shape,
            fc_scratch: &mut self.fc_scratch, miss_buf: &mut self.miss_buf, derived_res: &mut self.derived_res, prev_prefix_fp: None, source_nulls: 0,
        };
        let cancel = self.shared.cancel.as_ref();
        match (governed.as_deref(), cache.as_mut()) {
            (Some(table), _) => walk.walk_governed(table.entries(), live_chunk, cancel)?,
            (None, Some(h)) if !h.table.dense.is_empty() => walk.walk_dense(h, live_chunk, cancel)?,
            (None, Some(h)) if !h.table.sparse.is_empty() => walk.walk_sparse(h, live_chunk, cancel)?,
            (None, h) => walk.walk_unprepared(h, live_chunk, cancel)?,
        }
        let source_nulls = walk.source_nulls;
        if source_nulls > 0 {
            self.consume_source_nulls(source_nulls)?;
        }
        if self.chunk_scratch.table_should_flush() {
            self.flush_active_borrowed_buckets(false)?;
        }
        Ok(())
    }

    /// Converts a non-dictionary Vortex leaf to Arrow in `<= 1,024`-row slices and pushes rows.
    ///
    /// # Errors
    ///
    /// Propagates Vortex-to-Arrow conversion, cancellation, or `T1` spill errors.
    fn consume_arrow_column_from_vortex(
        &mut self,
        arr: vortex::array::ArrayRef,
        ancestors: &[vortex::array::validity::Validity],
    ) -> DataFusionResult<()> {
        use vortex::array::validity::Validity;
        use vortex::arrow::ExecuteArrowExt as _;

        check_cw_cancel(self.shared.cancel.as_ref())?;
        let (total_len, mut off) = (arr.len(), 0_usize);
        while off < total_len {
            check_cw_cancel(self.shared.cancel.as_ref())?;
            let chunk_len = (total_len - off).min(1_024);
            let chunk_ancs = if off == 0 && chunk_len == total_len {
                ancestors.to_vec()
            } else {
                slice_ancestors(ancestors, off, chunk_len)?
            };
            if chunk_ancs.iter().any(|v| matches!(v, Validity::AllInvalid)) {
                self.consume_source_nulls(chunk_len as u64)?;
                off += chunk_len;
                continue;
            }
            let chunk_arr = slice_array_if_needed(arr.clone(), off..off + chunk_len)?;
            let arrow_arr = chunk_arr
                .execute_arrow(Some(self.shared.spec.source_field.as_ref()), &mut self.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            let anc_mask = conjoin_ancestors_mask(&chunk_ancs, arrow_arr.len(), &mut self.ctx)?;
            self.push_arrow_fallback(&arrow_arr, anc_mask.as_ref())?;
            off += chunk_len;
        }
        Ok(())
    }

    /// Pushes fallback Arrow string/binary rows directly into [`T1`],
    /// preserving exact byte comparisons and exact derived-key equality when
    /// `MIN(text)` is computed over unordered rows with a derived `key_expr`,
    /// evaluating expressions in bounded `<= 1,024`-row slices.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation, invalid UTF-8,
    /// row index overflow, or expression faults, or propagates memory
    /// reservation and `T1` spill errors.
    fn push_arrow_fallback(
        &mut self,
        col: &arrow::array::ArrayRef,
        anc_mask: Option<&vortex::mask::Mask>,
    ) -> DataFusionResult<()> {
        use crate::storage::dictionary::key::fp128_bytes;
        use crate::engine::key::CodeRepresentative;

        let len = col.len();
        if len == 0 {
            return Ok(());
        }
        if let Some(diag) = self.shared.work_diag.as_ref() {
            diag.full_string_fallback_rows.add(len);
        }
        let part_id = self.register_part(RetainedPartSource::Arrow(Arc::clone(col)), arrow_part_bytes(std::slice::from_ref(col)))?;
        let (spec, lay) = (&self.shared.spec, &self.shared.layout);
        let exact_min = lay.has_min_same_col && spec.key_expr.is_some() && len > 1;
        let tag = "FusedDictGroupExec[cw_arrow_exact_min]";
        let mut group_res = exact_min.then(|| FusedReservation::new(tag, &self.shared.pool));
        let mut groups: ArrowExactMinMap<'_> = HashMap::new();
        let (mut rec, mut source_nulls, mut start, rw) =
            ([0_u64; 16], 0_u64, 0_usize, lay.desc.words);
        while start < len {
            check_cw_cancel(self.shared.cancel.as_ref())?;
            let chunk_len = (len - start).min(1_024);
            let derived_chunk = match (lay.native_prefix_pattern, spec.key_expr.as_ref()) {
                (None, Some(e)) => {
                    let sub = col.slice(start, chunk_len);
                    Some(eval_expr_on_arrow_array(&sub, &spec.source_field, e)?)
                }
                _ => None,
            };
            for local_row in 0..chunk_len {
                let abs = start + local_row;
                let dc = derived_chunk.as_ref();
                let Some((orig_bytes, row_len, row_u32, derived_opt)) =
                    resolve_arrow_fallback_row(col, dc, anc_mask, abs, local_row, lay)?
                else {
                    source_nulls += 1;
                    continue;
                };
                let rep = CodeRepresentative::new(part_id, row_u32);
                let Some(derived_bytes) = derived_opt else {
                    self.null_group
                        .add_derived_null(rep, row_len, Some(orig_bytes))?;
                    continue;
                };
                let fp = fp128_bytes(derived_bytes);
                if exact_min {
                    insert_arrow_exact_min(
                        &mut groups,
                        group_res.as_mut(),
                        fp,
                        derived_bytes,
                        (row_len, row_u32, orig_bytes),
                    )?;
                } else {
                    write_countwalk_row_record(lay, part_id, fp, row_len, rep, &mut rec[..rw]);
                    self.t1.push(&rec[..rw], &mut CacheYieldingSink { store: &mut self.store, cache: &mut self.derived_caches })?;
                }
            }
            start += chunk_len;
        }
        if source_nulls > 0 {
            self.consume_source_nulls(source_nulls)?;
        }
        if exact_min {
            flush_arrow_exact_min_groups(
                lay,
                part_id,
                groups,
                (&mut self.t1, &mut CacheYieldingSink { store: &mut self.store, cache: &mut self.derived_caches }),
                self.shared.cancel.as_ref(),
            )?;
        }
        Ok(())
    }
}

impl BorrowedCodeWalk<'_> {
    /// Walks `live` through `h`'s admitted dense mapping with no map probe: each code is indexed
    /// into `dense` once as the [`COUNTWALK_LOOKAHEAD`] lookahead (to prefetch only unprepared
    /// codes) and once on consumption; unprepared codes are resolved, then prepared in place.
    ///
    /// # Errors
    /// Propagates cancellation and [`Self::fold_unprepared`] errors.
    fn walk_dense(&mut self, h: &mut ActiveDictCacheHandle<'_>, live: &[(u32, u64)], cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
        let unprepared = |dense: &[DerivedCodeCacheEntry], code: u32| dense.get(code as usize).is_none_or(|e| e.predicate_pass == 0);
        live.iter().take(COUNTWALK_LOOKAHEAD).filter(|&&(c, _)| unprepared(&h.table.dense, c)).for_each(|&(c, _)| self.dict_slice.prefetch_code(c));
        for (idx, &(code, count)) in live.iter().enumerate() {
            if let Some(&(next, _)) = live.get(idx + COUNTWALK_LOOKAHEAD)
                && unprepared(&h.table.dense, next)
            {
                self.dict_slice.prefetch_code(next);
            }
            if idx.trailing_zeros() >= 10 {
                check_cw_cancel(cancel)?;
            }
            match h.table.dense.get(code as usize) {
                Some(&slot) if slot.predicate_pass != 0 => self.fold_prepared(slot, code, count)?,
                _ => self.fold_unprepared(Some(&mut *h), code, count)?,
            }
        }
        Ok(())
    }

    /// Walks `live` through `h`'s sparse mapping, probing each code [`COUNTWALK_LOOKAHEAD`]
    /// codes ahead so only misses prefetch source entries; hits feed promotion.
    ///
    /// # Errors
    /// Propagates cancellation and fold errors.
    fn walk_sparse(&mut self, h: &mut ActiveDictCacheHandle<'_>, live: &[(u32, u64)], cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
        let dict = self.dict_slice;
        let peek = |table: &PreparedDictCodes, code: u32| {
            let hit = table.sparse.get(&code).copied().filter(|e| e.predicate_pass != 0);
            if hit.is_none() {
                dict.prefetch_code(code);
            }
            hit
        };
        let (mut ahead, mut hits) = ([None; COUNTWALK_LOOKAHEAD], 0_u64);
        for (slot, &(code, _)) in ahead.iter_mut().zip(live) {
            *slot = peek(h.table, code);
        }
        for (idx, &(code, count)) in live.iter().enumerate() {
            let ring = idx % COUNTWALK_LOOKAHEAD;
            let prepared = ahead[ring];
            if let Some(&(next, _)) = live.get(idx + COUNTWALK_LOOKAHEAD) {
                ahead[ring] = peek(h.table, next);
            }
            if idx.trailing_zeros() >= 10 {
                check_cw_cancel(cancel)?;
            }
            if let Some(slot) = prepared {
                hits += 1;
                self.fold_prepared(slot, code, count)?;
            } else {
                self.fold_unprepared(Some(&mut *h), code, count)?;
            }
        }
        h.table.hits = h.table.hits.saturating_add(hits);
        Ok(())
    }

    /// Walks `live` when no code can hit (no mapping, or one empty at chunk start; a
    /// drain's codes are distinct), resolving every code and preparing it into `h`, if any.
    ///
    /// # Errors
    /// Propagates cancellation and [`Self::fold_unprepared`] errors.
    fn walk_unprepared(&mut self, mut h: Option<&mut ActiveDictCacheHandle<'_>>, live: &[(u32, u64)], cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
        live.iter().take(COUNTWALK_LOOKAHEAD).for_each(|&(c, _)| self.dict_slice.prefetch_code(c));
        for (idx, &(code, count)) in live.iter().enumerate() {
            if let Some(&(next, _)) = live.get(idx + COUNTWALK_LOOKAHEAD) {
                self.dict_slice.prefetch_code(next);
            }
            if idx.trailing_zeros() >= 10 {
                check_cw_cancel(cancel)?;
            }
            self.fold_unprepared(h.as_deref_mut(), code, count)?;
        }
        Ok(())
    }
}

/// Exact-`MIN` bucket entry storing `(derived_bytes, count, sum_len, min_row, orig_bytes)`.
type ArrowExactMinBucket<'a> = (Vec<u8>, u64, u64, u32, &'a [u8]);
/// Collision-safe Arrow exact-`MIN` map keyed by `[u64; 2]` fingerprint.
type ArrowExactMinMap<'a> = HashMap<[u64; 2], Vec<ArrowExactMinBucket<'a>>>;
/// Inserts one fallback Arrow row into collision-safe `exact_min` buckets keyed by
/// both `[u64; 2]` fingerprint and exact `derived_bytes` equality.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `group_res` refuses bucket growth.
fn insert_arrow_exact_min<'a>(
    groups: &mut ArrowExactMinMap<'a>,
    group_res: Option<&mut FusedReservation>,
    fp: [u64; 2],
    derived_bytes: &[u8],
    (row_len, row_u32, orig_bytes): (u64, u32, &'a [u8]),
) -> DataFusionResult<()> {
    let bucket_list = groups.entry(fp).or_default();
    if let Some(entry) = bucket_list
        .iter_mut()
        .find(|e| e.0.as_slice() == derived_bytes)
    {
        entry.1 += 1;
        entry.2 += row_len;
        if orig_bytes < entry.4 {
            (entry.3, entry.4) = (row_u32, orig_bytes);
        }
        return Ok(());
    }
    if let Some(r) = group_res {
        r.try_grow(size_of::<ArrowExactMinBucket<'_>>() + derived_bytes.len() + 32)?;
    }
    bucket_list.push((derived_bytes.to_vec(), 1, row_len, row_u32, orig_bytes));
    Ok(())
}

/// Flushes Arrow fallback exact-`MIN` buckets into `T1`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates `T1` spill errors.
fn flush_arrow_exact_min_groups(
    lay: &EngineCountWalkLayout,
    part_id: u32,
    groups: ArrowExactMinMap<'_>,
    (t1, store): (
        &mut crate::engine::t1::T1<'_>,
        &mut impl crate::engine::t1::BlockSink,
    ),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let (mut rec, rw) = ([0_u64; 16], lay.desc.words);
    let mut pushed = 0_usize;
    for (fp, list) in groups {
        for (_, cnt, len_sum, best_code, _) in list {
            if pushed.trailing_zeros() >= 10 {
                check_cw_cancel(cancel)?;
            }
            let rep = crate::engine::key::CodeRepresentative::new(part_id, best_code);
            write_countwalk_row_record(lay, part_id, fp, len_sum, rep, &mut rec[..rw]);
            rec[lay.desc.slots[lay.count_slot].offset] = cnt;
            t1.push(&rec[..rw], store)?;
            pushed += 1;
        }
    }
    Ok(())
}

/// Resolves `subchunk`'s dictionary entries sequentially into `scratch.arena`
/// and `scratch.spans` so each front-coded block is decoded at most once per chunk.
///
/// # Errors
///
/// Propagates dictionary resolution or memory-pool refusal errors.
fn resolve_code_chunk_arena(
    dict_slice: &DictValuesSlice,
    subchunk: &[(u32, u64)],
    scratch: &mut CountWalkChunkScratch,
    fc_scratch: &mut Option<crate::vortex_scan::FrontCodedResolveScratch>,
) -> DataFusionResult<()> {
    scratch.arena.clear();
    scratch.spans.clear();
    if scratch.spans.capacity() < subchunk.len() {
        let extra = (subchunk.len() - scratch.spans.capacity())
            .saturating_mul(size_of::<Option<(usize, usize)>>());
        scratch.ensure_reserved_bytes(scratch.backing_bytes().saturating_add(extra))?;
        scratch.spans.reserve(subchunk.len() - scratch.spans.len());
    }
    let mut tmp_buf = std::mem::take(&mut scratch.tmp_buf);
    for &(code, _) in subchunk {
        match resolve_dict_code_opt_bytes(dict_slice, code, &mut tmp_buf, fc_scratch) {
            Ok(Some(bytes)) => {
                if let Err(err) = scratch.reserve_arena_extra(bytes.len()) {
                    scratch.tmp_buf = tmp_buf;
                    return Err(err);
                }
                let lo = scratch.arena.len();
                scratch.arena.extend_from_slice(bytes);
                scratch.spans.push(Some((lo, scratch.arena.len())));
            }
            Ok(None) => scratch.spans.push(None),
            Err(err) => {
                scratch.tmp_buf = tmp_buf;
                return Err(err);
            }
        }
    }
    scratch.tmp_buf = tmp_buf;
    Ok(())
}

/// Evaluates an optional single-column predicate and optional derived `key_expr`
/// over one `<= 1,024`-code subchunk in `arena`.
///
/// # Errors
///
/// Propagates Arrow batch construction or surviving-row expression faults.
fn eval_subchunk_pred_and_expr(
    subchunk: &[(u32, u64)],
    arena: &[u8],
    spans: &[Option<(usize, usize)>],
    spec: &FusedDictGroupSpec,
    has_native_prefix: bool,
    pred: Option<&Arc<dyn PhysicalExpr>>,
    keep: &mut Vec<bool>,
) -> DataFusionResult<Option<arrow::array::ArrayRef>> {
    use arrow::array::Array as _;

    keep.clear();
    let need_expr = !has_native_prefix && spec.key_expr.is_some();
    let mut pred_resolved = pred.is_none();
    if let Some(p) = pred {
        keep.resize(subchunk.len(), true);
        let mut inline_ok = true;
        for (i, span) in spans.iter().take(subchunk.len()).enumerate() {
            let entry = span.map(|(lo, hi)| &arena[lo..hi]);
            if let Some(flag) = eval_inline_str_pred_value(p, spec.source_field.name(), entry) {
                keep[i] = flag;
            } else {
                inline_ok = false;
                break;
            }
        }
        pred_resolved = inline_ok;
    }
    if pred_resolved && !need_expr {
        return Ok(None);
    }
    let col = build_engine_key_col_from_fn(subchunk.len(), spec.source_field.data_type(), 0, |i| {
        spans[i].map(|(lo, hi)| &arena[lo..hi])
    })?;
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![Arc::clone(
        &spec.source_field,
    )]));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::clone(&col)])?;
    if !pred_resolved
        && let Some(p) = pred
        && let Ok(arr) = p
            .evaluate(&batch)
            .and_then(|cv| cv.into_array(subchunk.len()))
        && let Some(bools) = arr.as_any().downcast_ref::<arrow::array::BooleanArray>()
    {
        for (i, flag) in keep.iter_mut().enumerate() {
            *flag = bools.is_valid(i) && bools.value(i);
        }
    }
    let Some(expr) = spec.key_expr.as_ref().filter(|_| need_expr) else {
        return Ok(None);
    };
    if let Ok(out) = expr
        .evaluate(&batch)
        .and_then(|cv| cv.into_array(subchunk.len()))
    {
        return Ok(Some(out));
    }
    eval_surviving_rows_individually(&col, &schema, expr, subchunk.len(), keep).map(Some)
}

/// Evaluates `expr` row-by-row on surviving rows after a batch evaluation error
/// so filtered-out rows never trigger spurious expression faults.
///
/// # Errors
///
/// Returns the expression error on the first surviving row that fails, or Arrow
/// array construction errors.
fn eval_surviving_rows_individually(
    col: &arrow::array::ArrayRef,
    schema: &SchemaRef,
    expr: &Arc<dyn PhysicalExpr>,
    n: usize,
    keep: &[bool],
) -> DataFusionResult<arrow::array::ArrayRef> {
    let mut vals: Vec<Option<Vec<u8>>> = vec![None; n];
    for i in 0..n {
        if !keep.is_empty() && !keep[i] {
            continue;
        }
        let rb = RecordBatch::try_new(Arc::clone(schema), vec![col.slice(i, 1)])?;
        let out = expr.evaluate(&rb)?.into_array(1)?;
        vals[i] = arrow_bytes_at(&out, 0)?.map(<[u8]>::to_vec);
    }
    build_engine_key_col_from_fn(n, schema.field(0).data_type(), 0, |i| vals[i].as_deref())
}

/// Folds one unsorted derived group occurrence into `groups`, admitting
/// prospective map bucket and owned-byte growth under `group_res` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `group_res` denies growth.
#[cfg(test)]
pub(crate) fn fold_unsorted_group_entry(
    groups: &mut HashMap<[u64; 2], (u64, u64, u32, Vec<u8>)>,
    group_res: &mut FusedReservation,
    fp: [u64; 2],
    len: u64,
    code: u32,
    orig_bytes: &[u8],
) -> DataFusionResult<()> {
    type EntryVal = (u64, u64, u32, Vec<u8>);
    use crate::resources::hashmap_bytes::{hashmap_backing_bytes, hashmap_next_backing_bytes};
    if let Some(entry) = groups.get_mut(&fp) {
        if orig_bytes < entry.3.as_slice() {
            admit_copy_bytes(&mut entry.3, orig_bytes, Some(group_res))?;
            entry.2 = code;
        }
        entry.0 += 1;
        entry.1 += len;
        return Ok(());
    }
    let old_cap = groups.capacity();
    let old_phys = hashmap_backing_bytes::<[u64; 2], EntryVal>(old_cap);
    let next_phys = if groups.len() >= old_cap {
        hashmap_next_backing_bytes::<[u64; 2], EntryVal>(old_cap)
    } else {
        0
    };
    group_res.try_grow(next_phys.saturating_add(orig_bytes.len()))?;
    let mut owned = Vec::new();
    if !orig_bytes.is_empty() {
        owned.reserve_exact(orig_bytes.len());
        owned.extend_from_slice(orig_bytes);
    }
    if owned.capacity() > orig_bytes.len() {
        group_res.try_grow(owned.capacity() - orig_bytes.len())?;
    }
    if next_phys > 0 {
        groups.reserve(1);
        let new_phys = hashmap_backing_bytes::<[u64; 2], EntryVal>(groups.capacity());
        let both = old_phys.saturating_add(next_phys);
        if new_phys > both {
            group_res.try_grow(new_phys - both)?;
        } else if both > new_phys {
            let _ = group_res.sync_exact(group_res.reserved().saturating_sub(both - new_phys));
        }
    }
    groups.insert(fp, (1, len, code, owned));
    Ok(())
}

/// Measures length of one non-null fallback row according to `layout`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on invalid UTF-8 for `CharLength`.
#[inline]
fn measure_fallback_row_len(
    orig_bytes: &[u8],
    layout: &EngineCountWalkLayout,
) -> DataFusionResult<u64> {
    use crate::storage::dictionary::derive::DerivedLengthMetric;
    use crate::storage::dictionary::derive::utf8_char_len;

    if !layout.requires_length {
        return Ok(0);
    }
    match layout.length_metric {
        DerivedLengthMetric::None => Ok(0),
        DerivedLengthMetric::ByteLength => Ok(orig_bytes.len() as u64),
        DerivedLengthMetric::CharLength => {
            let _ = std::str::from_utf8(orig_bytes).map_err(|_| {
                DataFusionError::Execution("invalid UTF-8 for char_length".to_owned())
            })?;
            Ok(utf8_char_len(orig_bytes) as u64)
        }
    }
}

/// Returns `Err(Execution)` when `cancel` has been triggered.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancelled.
fn check_cw_cancel(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Resolved `(orig_bytes, length, row_u32, derived_bytes)` tuple for an Arrow fallback row.
type ArrowFallbackRow<'col, 'chunk> = (&'col [u8], u64, u32, Option<&'chunk [u8]>);

/// Resolves original bytes, measured length, `u32` row index, and derived key
/// bytes for one Arrow fallback row.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on invalid UTF-8 or row overflow.
fn resolve_arrow_fallback_row<'col, 'chunk>(
    col: &'col arrow::array::ArrayRef,
    derived_chunk: Option<&'chunk arrow::array::ArrayRef>,
    anc_mask: Option<&vortex::mask::Mask>,
    row: usize,
    local_row: usize,
    layout: &EngineCountWalkLayout,
) -> DataFusionResult<Option<ArrowFallbackRow<'col, 'chunk>>>
where
    'col: 'chunk,
{
    use crate::storage::dictionary::derive::extract_prefix_delim_bytes;

    let anc_valid = anc_mask.is_none_or(|m| m.value(row));
    let Some(orig_bytes) = (if anc_valid {
        arrow_bytes_at(col, row)?
    } else {
        None
    }) else {
        return Ok(None);
    };
    let row_len = measure_fallback_row_len(orig_bytes, layout)?;
    let row_u32 = u32::try_from(row)
        .map_err(|_| DataFusionError::Execution("Arrow row index exceeds u32".to_owned()))?;
    let derived_opt = if let Some(pattern) = layout.native_prefix_pattern {
        Some(extract_prefix_delim_bytes(orig_bytes, pattern, true).0)
    } else if let Some(dc) = derived_chunk {
        arrow_bytes_at(dc, local_row)?
    } else {
        Some(orig_bytes)
    };
    Ok(Some((orig_bytes, row_len, row_u32, derived_opt)))
}

/// Narrows a decoded `u64` code tile into `dst[..values.len()]`, writing `0`
/// into every slot `validity` masks so an arbitrary physical payload under a
/// NULL row never overflows, while a live code above `u32::MAX` still errors.
/// Shared by the CountWalk, Direct, and `FrontLight` code-tile decoders.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when a live code exceeds `u32::MAX`.
///
/// # Panics
///
/// Panics if `dst` is shorter than `values` or a validity mask is shorter
/// than `values`.
fn narrow_u64_codes(
    values: &[u64],
    validity: &vortex::encodings::fastlanes::TileValidity<'_>,
    dst: &mut [u32],
) -> DataFusionResult<()> {
    use vortex::encodings::fastlanes::TileValidity;

    for (idx, (d, &v)) in dst[..values.len()].iter_mut().zip(values).enumerate() {
        let live = match validity {
            TileValidity::AllValid => true,
            TileValidity::AllNull => false,
            TileValidity::Mask(m) => m[idx],
        };
        *d = if live {
            u32::try_from(v).map_err(|_| DataFusionError::Execution(format!("u64 dict code {v} overflows u32")))?
        } else {
            0
        };
    }
    Ok(())
}

/// Borrows `u32` codes directly for native `u32` tiles or widens `u8`/`u16`/`u64`
/// tiles into `local_u32` (masked `u64` slots normalized by
/// [`narrow_u64_codes`]), returning `Ok(None)` for unsupported code widths.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when a live `u64` code overflows.
fn extract_u32_slice_opt<'a>(
    tile: crate::vortex_scan::prepared_lanes::PreparedPrimitiveTile<'a>,
    local_u32: &'a mut [u32; crate::vortex_scan::prepared_lanes::TILE_ROWS],
) -> DataFusionResult<Option<(&'a [u32], vortex::encodings::fastlanes::TileValidity<'a>)>> {
    use crate::vortex_scan::prepared_lanes::PreparedPrimitiveTile;

    Ok(match tile {
        PreparedPrimitiveTile::U32(t) => Some((t.values, t.validity)),
        PreparedPrimitiveTile::U8(t) => {
            let len = t.values.len();
            local_u32[..len].iter_mut().zip(t.values).for_each(|(d, &v)| *d = u32::from(v));
            Some((&local_u32[..len], t.validity))
        }
        PreparedPrimitiveTile::U16(t) => {
            let len = t.values.len();
            local_u32[..len].iter_mut().zip(t.values).for_each(|(d, &v)| *d = u32::from(v));
            Some((&local_u32[..len], t.validity))
        }
        PreparedPrimitiveTile::U64(t) => {
            let len = t.values.len();
            narrow_u64_codes(t.values, &t.validity, &mut local_u32[..])?;
            Some((&local_u32[..len], t.validity))
        }
        _ => None,
    })
}

/// Evaluates an arbitrary single-column `expr` on `col` into an Arrow array.
///
/// # Errors
///
/// Propagates DataFusion expression evaluation or Arrow batch conversion errors.
fn eval_expr_on_arrow_array(
    col: &arrow::array::ArrayRef,
    source_field: &FieldRef,
    expr: &Arc<dyn PhysicalExpr>,
) -> DataFusionResult<arrow::array::ArrayRef> {
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![Arc::clone(
        source_field,
    )]));
    let batch = RecordBatch::try_new(schema, vec![Arc::clone(col)])?;
    expr.evaluate(&batch)?.into_array(col.len())
}

/// Slices `arr` only when `range` does not span the whole array.
///
/// # Errors
///
/// Propagates Vortex array slice errors.
fn slice_array_if_needed(
    arr: vortex::array::ArrayRef,
    range: std::ops::Range<usize>,
) -> DataFusionResult<vortex::array::ArrayRef> {
    if range.start == 0 && range.end == arr.len() {
        Ok(arr)
    } else {
        arr.slice(range)
            .map_err(|e| DataFusionError::External(Box::new(e)))
    }
}

/// Prepares `codes_span` into a [`PreparedPrimitiveAny`], materializing unsigned
/// code arrays under a temporary reservation when needed.
///
/// # Errors
///
/// Propagates memory reservation or Vortex array execution errors.
fn prepare_countwalk_code_lane(
    codes_span: vortex::array::ArrayRef,
    ancestors: &[vortex::array::validity::Validity],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<
    Option<(
        crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny,
        Option<FusedReservation>,
    )>,
> {
    use crate::vortex_scan::prepared_lanes::PreparedPrimitiveAny;
    use vortex::array::{IntoArray as _, arrays::PrimitiveArray};
    use vortex::dtype::DType;

    if let Some(p) = PreparedPrimitiveAny::try_open(codes_span.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    {
        return Ok(Some((p, None)));
    }
    let DType::Primitive(ptype, _) = codes_span.dtype() else { return Ok(None) };
    if !ptype.is_unsigned_int() { return Ok(None); }
    let est = codes_span.len().saturating_mul(ptype.byte_width()).saturating_add(codes_span.len().div_ceil(8)).max(MIN_SCRATCH_RESERVATION_BYTES);
    let mut res = FusedReservation::new("FusedDictGroupExec[cw_mat_codes]", pool);
    res.sync_exact(est)?;
    let mat = codes_span.execute::<PrimitiveArray>(ctx).map_err(|e| DataFusionError::External(Box::new(e)))?.into_array();
    Ok(PreparedPrimitiveAny::try_open(mat, ancestors, ctx).map_err(|e| DataFusionError::External(Box::new(e)))?.map(|p| (p, Some(res))))
}

/// Writes one single-row [`CountWalk`] physical record into `rec_slice`.
fn write_countwalk_row_record(
    layout: &EngineCountWalkLayout,
    part_id: u32,
    fp: [u64; 2],
    row_len: u64,
    rep: crate::engine::key::CodeRepresentative,
    rec_slice: &mut [u64],
) {
    use crate::engine::{open_record_keys, set_record_valid};

    let keys = [fp[0], fp[1], u64::from(part_id)];
    open_record_keys(&layout.desc, rec_slice, &keys[..layout.desc.key_words]);
    let mut put = |slot: usize, val: u64| {
        rec_slice[layout.desc.slots[slot].offset] = val;
        set_record_valid(&layout.desc, rec_slice, slot);
    };
    put(layout.count_slot, 1);
    for s in [
        layout.sum_len_slot,
        layout.min_len_slot,
        layout.max_len_slot,
    ]
    .into_iter()
    .flatten()
    {
        put(s, row_len);
    }
    put(layout.min_code_slot, rep.word());
    if let Some(s) = layout.max_code_slot {
        put(s, rep.word());
    }
}

/// Emits declined Q27 rows directly into `T1`, re-evaluating `[0, 0]` fingerprints.
///
/// # Errors
///
/// Propagates out-of-bounds, decode, and `T1` spill errors.
fn push_declined_q27_rows(
    layout: &EngineCountWalkLayout,
    part_id: u32,
    fps: &[[u64; 2]],
    dict_slice: &DictValuesSlice,
    codes: &[u32],
    lens: &[u32],
    (t1, store): (
        &mut crate::engine::t1::T1<'_>,
        &mut impl crate::engine::t1::BlockSink,
    ),
) -> DataFusionResult<()> {
    use crate::storage::dictionary::key::fp128_bytes;
    use crate::engine::key::CodeRepresentative;

    let (mut rec, rw, mut fc_scratch, mut tmp) = ([0_u64; 16], layout.desc.words, None, Vec::new());
    for (&code, &len) in codes.iter().zip(lens.iter()) {
        let fp_raw = *fps
            .get(code as usize)
            .ok_or_else(|| DataFusionError::Execution(format!("code {code} out of bounds")))?;
        let fp = if fp_raw == [0, 0] {
            let Some(orig) =
                resolve_dict_code_opt_bytes(dict_slice, code, &mut tmp, &mut fc_scratch)?
            else {
                continue;
            };
            fp128_bytes(orig)
        } else {
            fp_raw
        };
        let rep = CodeRepresentative::new(part_id, code);
        write_countwalk_row_record(layout, part_id, fp, u64::from(len), rep, &mut rec[..rw]);
        t1.push(&rec[..rw], store)?;
    }
    Ok(())
}

/// Consumes or emits fallback rows for one decoded Q27 dictionary tile.
///
/// # Errors
///
/// Propagates [`CountWalk::consume`] or `T1` spill errors on declined rows.
fn dispatch_q27_tile(
    (cw, t1, store, shared): (
        &mut crate::engine::countwalk::CountWalk<'_>,
        &mut crate::engine::t1::T1<'_>,
        &mut impl crate::engine::t1::BlockSink,
        &CountWalkScanShared,
    ),
    (part_id, ncodes, fps, byte_lens, dict_slice): (
        u32,
        usize,
        &[[u64; 2]],
        &[u32],
        &DictValuesSlice,
    ),
    (codes, lengths): (&[u32], &[u32]),
) -> DataFusionResult<()> {
    use crate::engine::FrontDecision;
    use crate::storage::dictionary::derive::DerivedLengthMetric;
    use crate::engine::countwalk::{DerivedWindow, LengthLane};
    #[cfg(test)]
    use crate::engine::countwalk::PerCodeVerdict;
    let win = DerivedWindow {
        part_id,
        ncodes,
        codes,
        sel: None,
        row_valid: None,
        derived_fps: fps,
        derived_lengths: Some(byte_lens),
        length_lane: LengthLane::PerRow(lengths),
        length_metric: DerivedLengthMetric::ByteLength,
        #[cfg(test)]
        verdict: PerCodeVerdict::AllKeep,
        all_codes_valid: true,
        condition_cache_covered: true,
    };
    let decision = crate::fused::worker_span::run_in_worker_hot_loop_scope(|| {
        cw.consume(win, t1, store)
    })?;
    match decision {
        FrontDecision::Consumed => {
            if let Some(diag) = shared.work_diag.as_ref() {
                diag.code_domain_rows.add(codes.len());
            }
            Ok(())
        }
        FrontDecision::Declined => push_declined_q27_rows(
            &shared.layout,
            part_id,
            fps,
            dict_slice,
            codes,
            lengths,
            (t1, store),
        ),
    }
}

/// Executes one [`CountWalk`] scan worker over claimed [`GroupedWorkerSeed`]s.
///
/// The seed and every later claim are consumed by this worker and never
/// rescheduled. On early error or when the owning execution drops this
/// future, the worker's partial `CountWalk/T1` state, retained part charges, and
/// reservations are discarded with it (returning their memory to the pool
/// and slabs to the depot); the query must then be retried as a fresh
/// execution rather than resumed.
///
/// # Errors
///
/// Propagates memory reservation, scan, `CountWalk`, or `T1` errors.
async fn run_countwalk_scan_worker(
    worker_idx: usize,
    seed: GroupedWorkerSeed,
    shared: Arc<CountWalkScanShared>,
) -> DataFusionResult<CountWalkWorkerOutput> {
    use crate::engine::block_store::BlockStore;
    use crate::engine::countwalk::{CountWalk, CountWalkDeclineCounts};
    use crate::engine::t1::{MachineFacts, T1, T1Plan};
    use crate::vortex_scan::prepared_lanes::PreparedLaneStorage;

    #[cfg(test)]
    let _worker_guard = shared.scheduler.enter_worker();

    let mk_res = |tag: &str| {
        FusedReservation::new(
            format!("FusedDictGroupExec[{tag}:{worker_idx}]"),
            &shared.pool,
        )
    };
    let (mut t1_res, mut cw_res) = (mk_res("cw_t1"), mk_res("cw_map"));
    t1_res.sync_exact(shared.t1_words * size_of::<u64>())?;
    cw_res.sync_exact(shared.cw_words * size_of::<u64>())?;
    let (mut t1_buf, mut cw_buf) = (vec![0_u64; shared.t1_words], vec![0_u64; shared.cw_words]);
    let lane = PreparedLaneStorage::new(Some(mk_res("cw_lane")));
    let store = BlockStore::new(
        COUNTWALK_PARTS,
        shared.layout.desc.words,
        mk_res("cw_blocks"),
    )?;
    #[cfg(test)]
    if let Some(barrier) = &shared.worker_barrier {
        wait_worker_barrier(barrier, shared.cancel.as_ref()).await?;
    }
    let t1_plan = T1Plan {
        machine: MachineFacts::reference(),
        groups: 1_024,
        width: u16::try_from(shared.worker_count).unwrap_or(u16::MAX),
        pinned_partition_bits: Some(COUNTWALK_PBITS),
        ..T1Plan::default()
    };
    let mut cw_plan = shared.layout.cw_plan.clone();
    cw_plan.width = shared.worker_count;
    cw_plan.strategy = if shared.worker_count <= 1 {
        crate::engine::countwalk::CountWalkStrategy::TouchedSample
    } else {
        crate::engine::countwalk::CountWalkStrategy::PartWide
    };
    tracing::trace!(
        worker_idx,
        lane_reserved_bytes = lane.reserved_bytes(),
        "opened CountWalk lane"
    );
    let ctx = shared
        .spec
        .vortex_source
        .vortex_session()
        .create_execution_ctx();
    let null_tag = format!("FusedDictGroupExec[cw_null_ext:{worker_idx}]");
    let worker = CountWalkWorkerState {
        shared: &shared,
        t1: T1::try_open(&mut t1_buf, &shared.layout.desc, t1_plan)?,
        cw: CountWalk::try_open(&mut cw_buf, cw_plan)?.with_aux_reservation(mk_res("cw_aux")),
        store,
        lane,
        ctx,
        derived_res: mk_res("cw_derived_cache"),
        derived_caches: DerivedDictCodeCache::new(&shared.pool),
        seen_dicts: HashMap::new(),
        code_counter: LocalCodeCounter::new(),
        active_cw_dict_key: DictIdentity::UNBOUND,
        decline_counts: CountWalkDeclineCounts::default(),
        local_parts: Vec::new(),
        part_charge: RetainedPartCharge::new(&shared.pool),
        null_group: NullGroupState::with_pool(null_tag, &shared.pool),
        scan_counts: WorkerScanCounts::default(),
        segments_scanned: 0,
        input_rows: 0,
        fc_scratch: None,
        live_scratch: Vec::new(),
        chunk_scratch: CountWalkChunkScratch::new(&shared.pool),
        active_borrowed: None,
        miss_buf: Vec::new(),
    };

    Box::pin(drain_and_finish_cw_worker(
        worker,
        worker_idx,
        seed,
        &shared,
    ))
    .await
}

/// Runs the worker morsel loop, finishes [`CountWalk`] + [`T1`], and returns worker output.
///
/// Consumes `worker`: an error from the morsel loop or the final
/// [`CountWalk`]/[`T1`] drain drops it unfinished, so no partial output
/// escapes and the caller retries with a fresh execution.
///
/// # Errors
///
/// Propagates morsel scan, cancellation, or `CountWalk`/`T1` spill errors.
async fn drain_and_finish_cw_worker(
    mut worker: CountWalkWorkerState<'_>,
    worker_idx: usize,
    seed: GroupedWorkerSeed,
    shared: &CountWalkScanShared,
) -> DataFusionResult<CountWalkWorkerOutput> {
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
            &shared.spec.vortex_source,
            &shared.object_store,
            &shared.spec.file_scan_config,
            shared.cancel.as_ref(),
            &mut scan_counts,
            |batch, _| worker.record_and_consume_batch(batch),
        )
        .await?;
    worker.flush_pending_counter()?;
    worker.flush_active_borrowed()?;
    worker.scan_counts = scan_counts;
    worker.clear_segment_derived_state();
    #[cfg(test)]
    if worker.segments_scanned > 0
        && let Some(active) = &shared.active_workers
    {
        active.fetch_add(1, Ordering::Relaxed);
    }
    let sub = &shared.substrate;
    sub.files_opened.add(worker.scan_counts.files_opened);
    sub.scans_built.add(worker.scan_counts.scans_built);
    sub.segments_scanned.add(worker.segments_scanned);
    sub.bytes_read.add(worker.scan_counts.bytes_read);
    sub.input_rows.add(worker.input_rows);
    let CountWalkWorkerState {
        mut t1,
        cw,
        mut store,
        derived_res,
        derived_caches,
        local_parts,
        part_charge,
        null_group,
        decline_counts,
        ..
    } = worker;
    cw.finish(&mut t1, &mut store)?;
    t1.finish(&mut store)?;
    drop(derived_caches);
    drop(derived_res);
    Ok(CountWalkWorkerOutput {
        store,
        parts: (local_parts, part_charge),
        null_group,
        decline_counts,
    })
}

/// Constructed [`RecordDesc`], [`CountWalkSlotOp`] list, and slot indices.
struct CountWalkSlotLayout {
    desc: crate::engine::RecordDesc,
    slot_ops: Vec<crate::engine::countwalk::CountWalkSlotOp>,
    use_parted_having: bool,
    parted_floor: crate::engine::countwalk::PartHavingFloor,
    sum_len_slot: Option<usize>,
    min_len_slot: Option<usize>,
    max_len_slot: Option<usize>,
    min_code_slot: usize,
    max_code_slot: Option<usize>,
}

/// Constructs a general (non-parted) [`CountWalkSlotLayout`].
///
/// # Errors
///
/// Propagates [`RecordDesc::try_new`] descriptor errors.
fn build_general_slot_layout(
    count_op: crate::engine::countwalk::CountWalkSlotOp,
    parted_floor: crate::engine::countwalk::PartHavingFloor,
    flags: (bool, bool, bool, bool),
) -> DataFusionResult<CountWalkSlotLayout> {
    use crate::engine::countwalk::CountWalkSlotOp;
    use crate::engine::{RecordDesc, SlotKind};

    let (has_sum_len, has_min_len, has_max_len, has_max_col) = flags;
    let (mut kinds, mut slot_ops) = (vec![SlotKind::Count], vec![count_op]);
    let mut push_opt = |enabled: bool, kind: SlotKind, op: CountWalkSlotOp| -> Option<usize> {
        enabled.then(|| {
            let idx = kinds.len();
            kinds.push(kind);
            slot_ops.push(op);
            idx
        })
    };
    let sum_len_slot = push_opt(has_sum_len, SlotKind::SumU64, CountWalkSlotOp::SumLength);
    let min_len_slot = push_opt(has_min_len, SlotKind::MinU64, CountWalkSlotOp::MinLength);
    let max_len_slot = push_opt(has_max_len, SlotKind::MaxU64, CountWalkSlotOp::MaxLength);
    let min_code_slot = push_opt(true, SlotKind::MinCode, CountWalkSlotOp::MinCode).unwrap_or(0);
    let max_code_slot = push_opt(has_max_col, SlotKind::MaxCode, CountWalkSlotOp::MaxCode);
    let validity = kinds.iter().copied().any(SlotKind::requires_validity);
    let desc = RecordDesc::try_new(2, 2, &kinds, Some(0), validity)?;
    Ok(CountWalkSlotLayout {
        desc,
        slot_ops,
        use_parted_having: false,
        parted_floor,
        sum_len_slot,
        min_len_slot,
        max_len_slot,
        min_code_slot,
        max_code_slot,
    })
}

/// Builds the [`CountWalkSlotLayout`] and [`RecordDesc`] for `spec` and `having`.
///
/// # Errors
///
/// Propagates [`RecordDesc::try_new`] or [`parted_having_record_desc`] errors.
fn build_countwalk_slot_layout(
    spec: &FusedDictGroupSpec,
    having: Option<DictHavingCountFloor>,
) -> DataFusionResult<CountWalkSlotLayout> {
    use crate::engine::countwalk::{
        CountWalkSlotOp, PartHavingFloor, parted_having_record_desc,
    };

    let has = |pred: fn(&DictGroupAggKind) -> bool| spec.aggs.iter().any(pred);
    let has_sum_len = has(|a| {
        matches!(
            a,
            DictGroupAggKind::AvgLengthSameCol { .. } | DictGroupAggKind::SumLengthSameCol { .. }
        )
    });
    let has_min_len = has(|a| matches!(a, DictGroupAggKind::MinLengthSameCol { .. }));
    let has_max_len = has(|a| matches!(a, DictGroupAggKind::MaxLengthSameCol { .. }));
    let has_min_col = has(|a| matches!(a, DictGroupAggKind::MinSameCol { .. }));
    let has_max_col = has(|a| matches!(a, DictGroupAggKind::MaxSameCol { .. }));
    let use_parted = (having.is_some() || (has_min_col && spec.key_expr.is_some()))
        && !has_min_len
        && !has_max_len
        && !has_max_col;
    let parted_floor = PartHavingFloor {
        k: having.map_or(Some(0), |hf| i64::try_from(hf.min_count).ok()),
        strict_gt: false,
    };
    let count_op = if spec.has_filter {
        CountWalkSlotOp::SumVerdict
    } else {
        CountWalkSlotOp::RowCount
    };
    if !use_parted {
        return build_general_slot_layout(
            count_op,
            parted_floor,
            (has_sum_len, has_min_len, has_max_len, has_max_col),
        );
    }
    let desc = parted_having_record_desc(has_sum_len)?;
    let (slot_ops, sum_len_slot, min_code_slot) = if has_sum_len {
        (
            vec![
                count_op,
                CountWalkSlotOp::SumLength,
                CountWalkSlotOp::MinCode,
            ],
            Some(1),
            2,
        )
    } else {
        (vec![count_op, CountWalkSlotOp::MinCode], None, 1)
    };
    Ok(CountWalkSlotLayout {
        desc,
        slot_ops,
        use_parted_having: true,
        parted_floor,
        sum_len_slot,
        min_len_slot: None,
        max_len_slot: None,
        min_code_slot,
        max_code_slot: None,
    })
}

/// Returns `true` when `expr` references only `col_name`.
fn is_single_col_expr(expr: &Arc<dyn PhysicalExpr>, col_name: &str) -> bool {
    if let Some(c) = (expr.as_ref() as &dyn std::any::Any)
        .downcast_ref::<datafusion::physical_expr::expressions::Column>()
    {
        return c.name() == col_name;
    }
    expr.children()
        .iter()
        .all(|c| is_single_col_expr(c, col_name))
}
