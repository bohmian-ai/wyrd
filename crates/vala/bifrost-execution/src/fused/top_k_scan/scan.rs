/// Substrate diagnostic counter handles emitted by [`VortexTopKScanExec`].
#[derive(Clone)]
struct TopKSubstrateMetrics {
    /// Storage files opened across Phase 1 and Phase 2 workers.
    files_opened: Count,
    /// Physical scans built across Phase 1 and Phase 2 workers.
    scans_built: Count,
    /// Column segments scanned across Phase 1 workers.
    segments_scanned: Count,
    /// Scheduled storage bytes scanned across Phase 1 and Phase 2 workers.
    bytes_read: Count,
    /// Nanoseconds spent scheduling scan morsels (allocated only when `work_diagnostics_enabled()`).
    scan_schedule_ns: Option<Count>,
    /// Nanoseconds spent decoding/scanning batches (allocated only when `work_diagnostics_enabled()`).
    decode_ns: Option<Count>,
}

/// Process-wide test counter of Phase 1 segments the production worker
/// ingested through [`Phase1WorkerContext::try_ingest_lane_heads`].
/// Tests read exact deltas, which relies on nextest running each test in
/// its own process (`.config/nextest.toml`).
#[cfg(test)]
static FUSED_LANE_SEGMENTS: AtomicUsize = AtomicUsize::new(0);

/// Shared query-scoped handles used by every Phase 1 Top-K scan worker.
struct Phase1WorkerContext {
    /// Immutable Top-K execution specification.
    spec: Arc<TopKScanSpec>,
    /// Execution-scoped Phase 1 Vortex scan handle with optional dynamic bound filter.
    phase1_scan: Arc<Phase1ScanHandle>,
    /// Object store backing the scanned Vortex files.
    object_store: Arc<dyn object_store::ObjectStore>,
    /// Narrow column indices peeled from each scan batch.
    needed_cols: Arc<[usize]>,
    /// Query memory pool for worker reservations.
    pool: Arc<dyn MemoryPool>,
    /// Shared query-scoped decoded probe dictionary cache.
    shared_dicts: Arc<SharedProbeDictCache>,
    /// Cross-worker tightened leading sort-key bound.
    shared_bound: Arc<SharedTopKBound>,
    /// Optional diagnostic counter for pruned granules.
    granules_pruned_metric: Option<datafusion::physical_plan::metrics::Count>,
    /// Optional diagnostic counter for consumed prepared primitive tiles.
    prepared_tiles_metric: Option<datafusion::physical_plan::metrics::Count>,
    /// Per-physical-file opened flags deduplicating `files_opened` accounting.
    opened_file_flags: Arc<Vec<AtomicBool>>,
    /// Substrate counters accumulated per worker and flushed on exit.
    substrate: TopKSubstrateMetrics,
    /// Query/phase cancellation token.
    worker_cancel: CancellationToken,
}

/// Per-worker mutable state owned across claimed Phase 1 morsels.
struct Phase1WorkerLocal {
    /// Vortex execution context reused across segments.
    ctx: ExecutionCtx,
    /// Span-scoped dictionary resolver retired after every segment.
    resolver: SpanProbeDictResolver,
    /// Worker-local memory reservation covering heap, tile scratch, and row-index buffers.
    tracked: FusedReservation,
    /// Reusable L1 tile scratch for the leading sort column.
    primary_tile_scratch: TopKPrimaryScratch,
    /// Worker-local bounded Top-K max-heap.
    heap: BinaryHeap<HeapEntry>,
    /// Owned key heap bytes currently retained inside `heap`.
    heap_bytes: usize,
    /// Reusable `u64` row-index buffer for non-contiguous row-index columns.
    row_idx_buf: Vec<u64>,
    /// Reusable validity scratch for packed row-index decoding.
    row_idx_valid_buf: Vec<u8>,
    /// Reusable per-row verdicts of the lifted Phase 1 row filter.
    selected: Vec<bool>,
    /// Key-only dictionary-head segments suspended after ranking.
    deferred: DeferredDictHeads,
    /// Worker-local opened file count flushed into `substrate.files_opened`.
    files_opened: usize,
    /// Worker-local built scan count flushed into `substrate.scans_built`.
    scans_built: usize,
    /// Worker-local scanned segment count flushed into `substrate.segments_scanned`.
    segments_scanned: usize,
    /// Worker-local bytes read flushed into `substrate.bytes_read`.
    bytes_read: usize,
    /// Worker-local decode time flushed into `substrate.decode_ns`.
    decode_ns: u64,
    /// Execution-local work breakdown when `work_diagnostics_enabled()` is `true`.
    work: Option<TopKWork>,
    /// Per-execution test observer bound when this worker started.
    #[cfg(test)]
    lifecycle_observer: Option<super::test_support::ExecutionLifecycleObserver>,
}

/// Execution-local saturating counters for one Phase 1 worker when
/// `work_diagnostics_enabled()` is `true`.
#[derive(Default)]
struct TopKWork {
    /// Nanoseconds spent registering deferred domains and peeling batches.
    peel_ns: u64,
    /// Nanoseconds spent awaiting row-filter verdict lane resolution.
    verdict_ns: u64,
    /// Nanoseconds spent growing selection buffers and calling `select_rows`.
    selection_ns: u64,
    /// Nanoseconds spent on fused-head attempts and ordinary ranking.
    ordering_ns: u64,
    /// Rows evaluated by the non-dictionary plain-column predicate path.
    plain_rows: u64,
    /// Dictionary entries decoded from `vortex_onpair::OnPair`.
    rebuilt_onpair_entries: u64,
    /// Dictionary entries decoded from non-`OnPair` encodings.
    rebuilt_other_entries: u64,
    /// Dictionary entries judged directly from `VarBin` or `VarBinView`.
    direct_entries: u64,
    /// Dictionary entries routed through `DeferredFrontCoded`.
    deferred_entries: u64,
    /// Verdict lanes actually evaluated (including local refusal evaluations).
    lane_builds: u64,
    /// Verdict lanes returned from the registry without evaluation.
    lane_reuses: u64,
    /// Segments ingested by the fused lane-head walk (`Ok(true)`).
    fused_lane_segments: u64,
    /// Rows covered by fused lane-head segments.
    fused_lane_rows: u64,
    /// Segments routed to the ordinary selection/ranking fallback.
    fallback_segments: u64,
}

/// Converts elapsed time since `start` to saturating nanoseconds.
pub(super) fn elapsed_ns(start: std::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

impl TopKWork {
    /// Adds elapsed nanoseconds since `start` into `dst`.
    fn add_ns(dst: &mut u64, start: std::time::Instant) {
        *dst = dst.saturating_add(elapsed_ns(start));
    }

    /// Attributes `len` rebuilt dictionary entries without executing `values`.
    fn record_rebuilt(&mut self, values: &VortexArrayRef, len: usize) {
        let n = u64::try_from(len).unwrap_or(u64::MAX);
        let dst = if values.as_opt::<vortex_onpair::OnPair>().is_some() {
            &mut self.rebuilt_onpair_entries
        } else {
            &mut self.rebuilt_other_entries
        };
        *dst = dst.saturating_add(n);
    }
}

/// Captured diagnostic event: `(request_id, field_name -> value)`.
#[cfg(test)]
pub(in crate::fused) type CapturedDiagEvent = (Option<u64>, std::collections::BTreeMap<&'static str, String>);

/// Scoped, span-aware tracing subscriber capturing events for `target` without
/// touching the process-global default subscriber.
/// Internal state tracked by [`DiagEventCapture`].
#[cfg(test)]
type DiagCaptureState = (
    u64,
    HashMap<u64, u64>,
    HashMap<std::thread::ThreadId, Vec<u64>>,
    Vec<CapturedDiagEvent>,
);

/// Scoped, span-aware tracing subscriber capturing events for `target` without
/// touching the process-global default subscriber.
#[cfg(test)]
pub(in crate::fused) struct DiagEventCapture {
    /// Exact event target to record.
    target: &'static str,
    /// Shared span-id map, per-thread active stacks, and captured events.
    state: Arc<Mutex<DiagCaptureState>>,
}

#[cfg(test)]
impl DiagEventCapture {
    /// Creates a new capture subscriber for events matching `target`.
    pub(in crate::fused) fn new(target: &'static str) -> Self {
        Self { target, state: Arc::new(Mutex::new((0, HashMap::new(), HashMap::new(), Vec::new()))) }
    }

    /// Returns a cloned handle to read captured events after execution.
    pub(in crate::fused) fn take_events(&self) -> Vec<CapturedDiagEvent> {
        std::mem::take(&mut self.state.lock().expect("diag state").3)
    }

    /// Clones the shared state handle so a caller can inspect events while `self` is installed.
    pub(in crate::fused) fn handle(&self) -> Self {
        Self { target: self.target, state: Arc::clone(&self.state) }
    }

    /// Parses required `u64` field `key` from `event`.
    ///
    /// # Panics
    ///
    /// Panics if `key` is missing or not a valid `u64`.
    pub(in crate::fused) fn field_u64(event: &CapturedDiagEvent, key: &str) -> u64 {
        event.1.get(key).unwrap_or_else(|| panic!("missing field {key}")).parse().unwrap_or_else(|e| panic!("invalid u64 field {key}: {e}"))
    }

    /// Returns required string field `key` from `event`.
    ///
    /// # Panics
    ///
    /// Panics if `key` is missing.
    pub(in crate::fused) fn field_str<'a>(event: &'a CapturedDiagEvent, key: &str) -> &'a str {
        event.1.get(key).unwrap_or_else(|| panic!("missing field {key}")).as_str()
    }

    /// Sums required `u64` field `key` across every event in `events`.
    ///
    /// # Panics
    ///
    /// Panics if any event lacks `key` or contains a non-`u64` value.
    pub(in crate::fused) fn sum_u64(events: &[CapturedDiagEvent], key: &str) -> u64 {
        events.iter().map(|e| Self::field_u64(e, key)).sum()
    }
}

#[cfg(test)]
impl tracing::Subscriber for DiagEventCapture {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool { meta.is_span() || meta.target() == self.target }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        struct ReqId(Option<u64>);
        impl tracing::field::Visit for ReqId {
            fn record_u64(&mut self, f: &tracing::field::Field, v: u64) { if f.name() == "req_id" { self.0 = Some(v); } }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut req = ReqId(None);
        attrs.record(&mut req);
        let mut st = self.state.lock().expect("diag state");
        st.0 += 1;
        let id = st.0;
        let tid = std::thread::current().id();
        let inherited = req.0.or_else(|| st.2.get(&tid).and_then(|s| s.last()).and_then(|p| st.1.get(p)).copied());
        if let Some(r) = inherited { st.1.insert(id, r); }
        tracing::span::Id::from_u64(id)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, id: &tracing::span::Id) {
        self.state.lock().expect("diag state").2.entry(std::thread::current().id()).or_default().push(id.into_u64());
    }
    fn exit(&self, _: &tracing::span::Id) {
        if let Some(s) = self.state.lock().expect("diag state").2.get_mut(&std::thread::current().id()) { s.pop(); }
    }
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(std::collections::BTreeMap<&'static str, String>);
        impl tracing::field::Visit for Fields {
            fn record_u64(&mut self, f: &tracing::field::Field, v: u64) { self.0.insert(f.name(), v.to_string()); }
            fn record_str(&mut self, f: &tracing::field::Field, v: &str) { self.0.insert(f.name(), v.to_owned()); }
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) { self.0.insert(f.name(), format!("{v:?}")); }
        }
        if event.metadata().target() != self.target { return; }
        let mut fields = Fields(std::collections::BTreeMap::default());
        event.record(&mut fields);
        let mut st = self.state.lock().expect("diag state");
        let tid = std::thread::current().id();
        let req = event.parent().map(tracing::span::Id::into_u64).or_else(|| st.2.get(&tid).and_then(|s| s.last()).copied()).and_then(|id| st.1.get(&id).copied());
        st.3.push((req, fields.0));
    }
}

/// Claimed Phase 1 [`TopKMorsel`] paired with its optional test claim guard.
struct ClaimedTopKMorsel {
    /// Claimed morsel to scan.
    morsel: TopKMorsel,
    /// Active per-execution claim guard dropped once processing finishes.
    #[cfg(test)]
    claim_guard: Option<super::test_support::ClaimGuard>,
}

impl Phase1WorkerContext {
    /// Executes one Phase 1 work-stealing worker, returning its bounded Top-K
    /// candidate entries, owned candidate-key heap bytes, retained
    /// [`FusedReservation`], and suspended dictionary-head segments.
    ///
    /// # Errors
    ///
    /// Every claimed morsel reads through one [`WorkerScanCursor`], so
    /// contiguous granules of a file advance a single reader in place; the
    /// cursor's reader constructions and fallback spans are the worker's
    /// `scans_built`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if opening or decoding a Vortex scan batch
    /// fails, if `self.worker_cancel` is cancelled, or if reserving worker heap
    /// memory exceeds `self.pool`.
    async fn run_worker(
        self: Arc<Self>,
        worker_slot: usize,
        morsels: Arc<Vec<std::sync::Mutex<Option<TopKMorsel>>>>,
        cursor: Arc<AtomicUsize>,
        stop_claiming: Arc<AtomicBool>,
    ) -> DataFusionResult<Phase1WorkerRun> {
        #[cfg(test)]
        let lifecycle_observer = super::test_support::active_execution_lifecycle_observer();
        #[cfg(test)]
        let _worker_guard = lifecycle_observer
            .as_ref()
            .map(super::test_support::ExecutionLifecycleObserver::enter_worker);
        let mut local = self.init_worker_local(
            #[cfg(test)]
            lifecycle_observer,
        )?;
        let mut scan = crate::vortex_scan::WorkerScanCursor::new(
            &self.phase1_scan.source,
            Arc::clone(&self.object_store),
            &self.phase1_scan.config,
        );
        while let Some(claimed) =
            self.claim_next_morsel(&morsels, &cursor, &stop_claiming, &local)?
        {
            #[cfg(test)]
            let _claim_guard = claimed.claim_guard;
            self.process_morsel(worker_slot, claimed.morsel, &mut scan, &mut local)
                .await?;
        }
        scan.release();
        local.scans_built = scan.stats().plan_metrics().1;
        self.finish_worker_local(local)
    }

    /// Initializes and pre-admits worker-local heap and tile scratch buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if initial worker
    /// reservation exceeds `self.pool`.
    fn init_worker_local(
        &self,
        #[cfg(test)] lifecycle_observer: Option<super::test_support::ExecutionLifecycleObserver>,
    ) -> DataFusionResult<Phase1WorkerLocal> {
        let heap_limit = self.spec.heap_limit();
        let primary_dt = &self.spec.narrow_types[self.spec.sort_narrow_indices[0]];
        let mut tracked = FusedReservation::new("VortexTopKScanExec[phase1_worker]", &self.pool);
        let initial_worker_backing = heap_limit
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<HeapEntry>())
            .saturating_add(TopKPrimaryScratch::required_bytes_for_data_type(primary_dt));
        tracked.sync_exact(initial_worker_backing)?;
        Ok(Phase1WorkerLocal {
            ctx: self
                .phase1_scan
                .source
                .vortex_session()
                .create_execution_ctx(),
            resolver: SpanProbeDictResolver::new(
                Arc::clone(&self.shared_dicts),
                &self.pool,
                "VortexTopKScanExec[prim_dict_probe]",
            ),
            tracked,
            primary_tile_scratch: TopKPrimaryScratch::for_data_type(primary_dt),
            heap: BinaryHeap::with_capacity(heap_limit + 1),
            heap_bytes: 0,
            row_idx_buf: Vec::new(),
            row_idx_valid_buf: Vec::new(),
            selected: Vec::new(),
            deferred: DeferredDictHeads::default(),
            files_opened: 0,
            scans_built: 0,
            segments_scanned: 0,
            bytes_read: 0,
            decode_ns: 0,
            work: self.substrate.decode_ns.is_some().then(TopKWork::default),
            #[cfg(test)]
            lifecycle_observer,
        })
    }

    /// Claims the next unpruned [`TopKMorsel`] from `morsels`, setting
    /// `stop_claiming` when an ordered-prunable morsel exceeds the active bound.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or poisoned morsel slot lock.
    fn claim_next_morsel(
        &self,
        morsels: &[std::sync::Mutex<Option<TopKMorsel>>],
        cursor: &AtomicUsize,
        stop_claiming: &AtomicBool,
        local: &Phase1WorkerLocal,
    ) -> DataFusionResult<Option<ClaimedTopKMorsel>> {
        loop {
            check_cancelled(Some(&self.worker_cancel))?;
            if stop_claiming.load(AtomicOrdering::Acquire) {
                return Ok(None);
            }
            let idx = cursor.fetch_add(1, AtomicOrdering::Relaxed);
            let Some(slot) = morsels.get(idx) else {
                return Ok(None);
            };
            let Some(morsel) = slot
                .lock()
                .map_err(|_| {
                    DataFusionError::Execution("top-k morsel slot lock poisoned".to_owned())
                })?
                .take()
            else {
                continue;
            };
            if can_prune_morsel_by_bounds(&morsel, &self.spec, &local.heap, &self.shared_bound) {
                if let Some(counter) = &self.granules_pruned_metric {
                    counter.add(morsel.granule_count);
                }
                if morsel.ordered_prunable {
                    stop_claiming.store(true, AtomicOrdering::Release);
                    return Ok(None);
                }
                continue;
            }
            return Ok(Some(ClaimedTopKMorsel {
                morsel,
                #[cfg(test)]
                claim_guard: local
                    .lifecycle_observer
                    .as_ref()
                    .map(super::test_support::ExecutionLifecycleObserver::enter_claim),
            }));
        }
    }

    /// Advances `scan` onto one claimed, already-unpruned [`TopKMorsel`] and
    /// drains its window through segment ingestion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on IO, decode, cancellation, or pool failure.
    async fn process_morsel(
        &self,
        worker_slot: usize,
        morsel: TopKMorsel,
        scan: &mut crate::vortex_scan::WorkerScanCursor<'_>,
        local: &mut Phase1WorkerLocal,
    ) -> DataFusionResult<()> {
        if !self.opened_file_flags[morsel.file_idx as usize].swap(true, AtomicOrdering::AcqRel) {
            local.files_opened = local.files_opened.saturating_add(1);
        }
        local.bytes_read = local
            .bytes_read
            .saturating_add(file_scanned_bytes(&morsel.file));
        scan.advance(
            crate::vortex_engine::morsel::Morsel::new(morsel.group_idx, morsel.file, 1),
            &self.worker_cancel,
        )
        .await?;
        let record_decode_ns = self.substrate.decode_ns.is_some();
        while let Some(batch) = scan.next_batch(&self.worker_cancel).await? {
            if self.phase1_scan.lazy_sort_col.is_some()
                && matches!(batch, vortex_datafusion::VortexScanBatch::Arrow(_))
            {
                // Arrow conversion would expose still front-coded sort keys.
                return Err(DataFusionError::Internal(
                    "lazily read Top-K sort column reached Arrow conversion".to_owned(),
                ));
            }
            let decode_start = record_decode_ns.then(std::time::Instant::now);
            let peel_start = local.work.as_ref().map(|_| std::time::Instant::now());
            if self.phase1_scan.lazy_sort_col.is_some()
                && let vortex_datafusion::VortexScanBatch::Vortex(chunk) = &batch
            {
                let col = self.needed_cols[self.spec.sort_narrow_indices[0]];
                let live = local.live_bytes();
                local.resolver.record_full_domain(
                    chunk,
                    col,
                    &local.ctx,
                    (&mut local.tracked, live),
                )?;
            }
            let segs = peel_scan_batch(batch, &self.needed_cols, &mut local.ctx)?;
            if let (Some(t), Some(w)) = (peel_start, local.work.as_mut()) {
                TopKWork::add_ns(&mut w.peel_ns, t);
            }
            if !segs.is_empty()
                && self
                    .try_ingest_full_domain_batch(morsel.file_idx, &segs, local)
                    .await?
            {
                if let Some(t) = decode_start {
                    TopKWork::add_ns(&mut local.decode_ns, t);
                }
                continue;
            }
            for seg in &segs {
                if seg.len == 0 {
                    continue;
                }
                let cand_start = local.work.as_ref().map(|_| std::time::Instant::now());
                if self.try_ingest_candidate_filter(worker_slot, morsel.file_idx, seg, local)? {
                    if let (Some(t), Some(w)) = (cand_start, local.work.as_mut()) {
                        TopKWork::add_ns(&mut w.ordering_ns, t);
                    }
                    continue;
                }
                let lane = match &self.phase1_scan.row_filter {
                    Some(filter) => {
                        let t0 = local.work.as_ref().map(|_| std::time::Instant::now());
                        let l = filter.resolve_lane(seg, &mut local.ctx, &self.worker_cancel, local.work.as_mut()).await?;
                        if let (Some(t), Some(w)) = (t0, local.work.as_mut()) { TopKWork::add_ns(&mut w.verdict_ns, t); }
                        l
                    }
                    None => None,
                };
                self.ingest_worker_segment(worker_slot, (morsel.file_idx, seg), lane.as_ref(), local)?;
            }
            if let Some(t) = decode_start { TopKWork::add_ns(&mut local.decode_ns, t); }
        }
        Ok(())
    }

    /// Evaluates candidate rows of a single primitive integer/temporal sort key
    /// against the tightest qualifying threshold before resolving a full verdict
    /// lane, reusing [`Phase1SegmentIngestor::dispatch_prepared_primary`] to
    /// check the lifted literal predicate directly on surviving entries.
    /// Returns `Ok(false)` before mutating worker state when ineligible or when
    /// optional pre-entry memory admission fails.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, out-of-range codes, invalid
    /// UTF-8, tile decode failure, or reservation failure after entry.
    ///
    /// # Panics
    ///
    /// Panics if `seg` lacks its trailing row-index column when Phase 2 runs.
    fn try_ingest_candidate_filter(
        &self,
        worker_slot: usize,
        file_idx: u32,
        seg: &DecodedSegment,
        local: &mut Phase1WorkerLocal,
    ) -> DataFusionResult<bool> {
        let Some(filter) = &self.phase1_scan.row_filter else { return Ok(false); };
        let primary_narrow = self.spec.sort_narrow_indices[0];
        if self.spec.sort_options.len() != 1
            || filter.seg_col == primary_narrow
            || !matches!(filter.schema.field(0).data_type(), DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
        {
            return Ok(false);
        }
        let Some(literal) = LiteralMatch::classify(&filter.expr) else { return Ok(false); };
        let VortexColumn::Dict { codes, codes_validity, values, compacted: None, offset: code_offset, .. } =
            &seg.columns[filter.seg_col]
        else { return Ok(false); };
        let shared_worst = self.shared_bound.current_worst();
        if (local.heap.len() < self.spec.heap_limit() || local.heap.peek().is_none()) && shared_worst.is_none() {
            return Ok(false);
        }
        let (array, validity, offset, len) = match &seg.columns[primary_narrow] {
            VortexColumn::PackedPrimitive { array, validity, offset, len } => (array.clone(), validity, *offset, *len),
            VortexColumn::Primitive { array, validity, offset, len } => (array.clone().into_array(), validity, *offset, *len),
            _ => return Ok(false),
        };
        let base_live = local.live_bytes();
        let direct = match DirectDictValues::try_open(values, &mut local.ctx, false, |b| local.tracked.sync(base_live.saturating_add(b))) {
            Ok(Some(d)) => d,
            Ok(None) | Err(DataFusionError::ResourcesExhausted(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let pre_base = local.scratch_bytes().saturating_add(direct.mask_bytes());
        let mut ingestor = Phase1SegmentIngestor {
            spec: &self.spec, heap: &mut local.heap, heap_bytes: &mut local.heap_bytes, tracked: &mut local.tracked,
            resolver: &mut local.resolver, deferred: &mut local.deferred, ctx: &mut local.ctx, cancel: Some(&self.worker_cancel),
        };
        let (row_indices, row_idx_bytes) = if self.spec.direct_emit_map.is_some() { (None, 0) } else {
            let col = seg.columns.last().expect("row_index column present");
            match ingestor.extract_row_indices(col, seg.len, &mut local.row_idx_buf, &mut local.row_idx_valid_buf, pre_base) {
                Ok(pair) => (Some(pair.0), pair.1),
                Err(DataFusionError::ResourcesExhausted(_)) => return Ok(false),
                Err(e) => return Err(e),
            }
        };
        let rows = SegmentRows { seg, row_indices, file_idx, selected: None, extra_scratch_bytes: local.primary_tile_scratch.allocated_bytes().saturating_add(row_idx_bytes).saturating_add(direct.mask_bytes()) };
        let direct_filter = Some(((codes, codes_validity, *code_offset, &direct, &literal), shared_worst.as_ref()));
        let handled = ingestor.dispatch_prepared_primary(rows, (&array, validity, offset, len), row_idx_bytes.saturating_add(direct.mask_bytes()), &mut local.primary_tile_scratch, self.prepared_tiles_metric.as_ref(), direct_filter)?;
        drop(direct);
        if handled {
            local.segments_scanned = local.segments_scanned.saturating_add(1);
            local.resolver.retire_span();
            self.publish_worker_bound(worker_slot, local)?;
            #[cfg(test)] CANDIDATE_FIRST_SEGMENTS.fetch_add(1, AtomicOrdering::Relaxed);
        }
        Ok(handled)
    }

    /// Collects the leading `n` eligible code IDs (sorted ascending) for `g`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on decode failure, cancellation, or lane error.
    async fn select_domain_head_codes(
        &self,
        g: &DomainGroup<'_>,
        n: usize,
        opts: SortOptions,
        emptiness: Option<bool>,
        local: &mut Phase1WorkerLocal,
    ) -> DataFusionResult<Option<Vec<u32>>> {
        let dict_len = g.dict.len();
        if dict_len == 0 { return Ok(Some(Vec::new())); }
        let range = |s: usize, avail: usize, tracked: &mut FusedReservation, live: usize| -> DataFusionResult<Vec<u32>> {
            let (lo, hi) = if opts.descending { (s + avail.saturating_sub(n), s + avail) } else { (s, s + avail.min(n)) };
            let count = hi.saturating_sub(lo);
            tracked.sync(live.saturating_add(count.saturating_mul(size_of::<u32>())))?;
            let mut out = Vec::with_capacity(count);
            out.extend((lo..hi).filter_map(|c| u32::try_from(c).ok()));
            Ok(out)
        };
        let live = local.live_bytes();
        let codes = match (&self.phase1_scan.row_filter, emptiness) {
            (None, _) => range(0, dict_len, &mut local.tracked, live)?,
            (Some(_), Some(sel_empty)) => {
                let (mut first_empty, decode) = (false, local.resolver.str_slots.new_empty());
                g.dict.visit_codes(&[0], &mut local.ctx, &decode, |_, e| { first_empty = e.is_some_and(<[u8]>::is_empty); Ok(()) })?;
                if sel_empty { if first_empty { local.tracked.sync(live.saturating_add(size_of::<u32>()))?; vec![0] } else { Vec::new() } }
                else { let s = usize::from(first_empty); range(s, dict_len.saturating_sub(s), &mut local.tracked, live)? }
            }
            (Some(filter), None) => {
                let t0 = local.work.as_ref().map(|_| std::time::Instant::now());
                let lane = filter.resolve_lane(g.first_seg, &mut local.ctx, &self.worker_cancel, local.work.as_mut()).await?;
                if let (Some(t), Some(w)) = (t0, local.work.as_mut()) { TopKWork::add_ns(&mut w.verdict_ns, t); }
                let Some(lane) = lane.filter(|l| l.lane.len() == dict_len) else { return Ok(None); };
                let s = lane.lane.as_slice::<u8>();
                let cap = n.min(dict_len);
                local.tracked.sync(live.saturating_add(cap.saturating_mul(size_of::<u32>())))?;
                let mut chosen = Vec::with_capacity(cap);
                if opts.descending {
                    chosen.extend(s.iter().enumerate().rev().filter(|&(_, &v)| v != 0).take(n).filter_map(|(c, _)| u32::try_from(c).ok()));
                    chosen.reverse();
                } else {
                    chosen.extend(s.iter().enumerate().filter(|&(_, &v)| v != 0).take(n).filter_map(|(c, _)| u32::try_from(c).ok()));
                }
                chosen
            }
        };
        Ok(Some(codes))
    }

    /// Direct key-only dictionary-order ingestion across complete proven
    /// dictionary domains of one scan batch, suspending winning candidates in
    /// `local.deferred` so coordinator [`PendingDictHeads::drain`] counts
    /// multiplicity once per surviving global winner and never touches losing
    /// domains. Returns `Ok(false)` before mutating state if ineligible or if
    /// optional pre-strategy reservation fails.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, decode failure, or
    /// reservation failure after strategy admission.
    async fn try_ingest_full_domain_batch(
        &self,
        file_idx: u32,
        segs: &[DecodedSegment],
        local: &mut Phase1WorkerLocal,
    ) -> DataFusionResult<bool> {
        if self.phase1_scan.lazy_sort_col.is_none() || self.spec.direct_emit_map.is_none() || self.spec.sort_options.len() != 1 {
            return Ok(false);
        }
        let Some(n) = self.spec.fetch.checked_add(self.spec.skip) else { return Ok(false); };
        if n == 0 { return Ok(true); }
        let primary_narrow = self.spec.sort_narrow_indices[0];
        if let Some(f) = &self.phase1_scan.row_filter
            && (f.seg_col != primary_narrow || !is_str_or_bin_sort_type(&self.spec.narrow_types[primary_narrow]))
        {
            return Ok(false);
        }
        let (mut groups, mut non_empty_segs, mut total_rows) = (Vec::<DomainGroup<'_>>::new(), 0_usize, 0_u64);
        for seg in segs {
            if seg.len == 0 { continue; }
            let VortexColumn::Dict { codes, codes_validity, values, compacted: None, offset, .. } = &seg.columns[primary_narrow] else { return Ok(false); };
            let Some(dict) = crate::vortex_scan::DeferredFrontCoded::detect(values, &local.ctx)
                .filter(|d| !d.is_view() && local.resolver.has_full_domain(&d.key()))
            else { return Ok(false); };
            if self.phase1_scan.row_filter.is_none() && !codes_validity.all_true() { return Ok(false); }
            let entry = (codes.clone(), codes_validity.clone(), *offset, seg.len);
            if let Some(g) = groups.iter_mut().find(|g| g.dict.key() == dict.key()) {
                let g_add = growth_bytes_for(g.segments.len(), g.segments.capacity(), size_of::<DomainCodeSeg>());
                if g_add > 0 && local.tracked.sync(local.live_bytes().saturating_add(g_add)).is_err() { return Ok(false); }
                g.segments.push(entry);
            } else {
                let g_add = growth_bytes_for(groups.len(), groups.capacity(), size_of::<DomainGroup<'_>>()).saturating_add(size_of::<DomainCodeSeg>());
                if local.tracked.sync(local.live_bytes().saturating_add(g_add)).is_err() { return Ok(false); }
                groups.push(DomainGroup { dict, values, first_seg: seg, segments: vec![entry] });
            }
            non_empty_segs += 1;
            total_rows = total_rows.saturating_add(u64::try_from(seg.len).unwrap_or(u64::MAX));
        }
        if groups.is_empty() { return Ok(false); }
        for g in &groups {
            check_cancelled(Some(&self.worker_cancel))?;
            if !local.resolver.is_deferred_dict_sorted(&g.dict, &mut local.ctx)? { return Ok(false); }
        }
        let (opts, ord_start) = (self.spec.sort_options[0], local.work.as_ref().map(|_| std::time::Instant::now()));
        let emptiness = self.phase1_scan.row_filter.as_ref().and_then(|f| LiteralMatch::classify(&f.expr).and_then(|m| m.emptiness()));
        let prep_bytes = groups.len().saturating_mul(size_of::<(DomainGroup<'_>, Vec<u32>)>());
        if local.tracked.sync(local.live_bytes().saturating_add(prep_bytes)).is_err() { return Ok(false); }
        let mut prepared = Vec::with_capacity(groups.len());
        for g in groups {
            check_cancelled(Some(&self.worker_cancel))?;
            let codes = match self.select_domain_head_codes(&g, n, opts, emptiness, local).await {
                Ok(Some(c)) => c,
                Ok(None) | Err(DataFusionError::ResourcesExhausted(_)) => return Ok(false),
                Err(e) => return Err(e),
            };
            if !codes.is_empty() { prepared.push((g, codes)); }
        }
        let mut admitted_any = false;
        for (g, head_codes) in prepared {
            let values_bytes = usize::try_from(g.values.nbytes()).unwrap_or(usize::MAX);
            let seg_bytes = DeferredDomainRecord::segment_bytes(&g.segments);
            let pre = values_bytes.saturating_add(seg_bytes).saturating_add(head_codes.len().saturating_mul(size_of::<(u32, SortVal)>()));
            if let Err(err) = local.tracked.sync(local.live_bytes().saturating_add(pre)) {
                return if admitted_any { Err(err) } else { Ok(false) };
            }
            let best_code = if opts.descending { head_codes[head_codes.len() - 1] } else { head_codes[0] };
            let (decode, live_k) = (local.resolver.str_slots.new_empty(), local.live_bytes().saturating_add(pre));
            let (mut best_vec, best_bytes) = decode_ordered_dict_keys(&g.dict, &[best_code], false, (&mut local.ctx, &decode), (&mut local.tracked, live_k))?;
            let best_key = best_vec.pop().ok_or_else(|| DataFusionError::Internal("missing decoded best key".to_owned()))?.1;
            let loses_local = local.heap.len() >= n && local.heap.peek().is_some_and(|w| best_key.cmp_with(&w.keys[0], opts) != Ordering::Less);
            let loses_shared = self.shared_bound.current_worst().is_some_and(|w| best_key.cmp_with(&w, opts) == Ordering::Greater);
            if loses_local || loses_shared {
                #[cfg(test)] FULL_DOMAIN_SKIPPED_DOMAINS.fetch_add(1, AtomicOrdering::Relaxed);
                continue;
            }
            let mut entries = Vec::with_capacity(head_codes.len());
            let rest = if opts.descending { &head_codes[..head_codes.len() - 1] } else { &head_codes[1..] };
            let decoded = if rest.is_empty() { Vec::new() } else {
                decode_ordered_dict_keys(&g.dict, rest, opts.descending, (&mut local.ctx, &decode), (&mut local.tracked, live_k.saturating_add(best_bytes)))?.0
            };
            entries.push((best_code, best_key));
            entries.extend(decoded);
            let bound = (entries.len() >= n).then(|| entries[n - 1].1.clone());
            let mut ingestor = Phase1SegmentIngestor {
                spec: &self.spec, heap: &mut local.heap, heap_bytes: &mut local.heap_bytes, tracked: &mut local.tracked,
                resolver: &mut local.resolver, deferred: &mut local.deferred, ctx: &mut local.ctx, cancel: Some(&self.worker_cancel),
            };
            let suspend = ingestor.suspend_full_domain((g.dict, file_idx, g.segments, entries, values_bytes), local.primary_tile_scratch.allocated_bytes().saturating_add(local.selected.capacity()));
            if let Err(err) = suspend {
                return if admitted_any { Err(err) } else { Ok(false) };
            }
            if let Some(b) = bound { self.shared_bound.tighten(&b); }
            admitted_any = true;
        }
        local.segments_scanned = local.segments_scanned.saturating_add(non_empty_segs);
        local.resolver.retire_span();
        if let (Some(t), Some(w)) = (ord_start, local.work.as_mut()) {
            TopKWork::add_ns(&mut w.ordering_ns, t);
            w.fused_lane_segments = w.fused_lane_segments.saturating_add(u64::try_from(non_empty_segs).unwrap_or(u64::MAX));
            w.fused_lane_rows = w.fused_lane_rows.saturating_add(total_rows);
        }
        #[cfg(test)] FUSED_LANE_SEGMENTS.fetch_add(non_empty_segs, AtomicOrdering::Relaxed);
        Ok(true)
    }

    /// Ingests one non-empty peeled segment `file_seg.1` of file `file_seg.0`
    /// into `local`, retires span-scoped dictionaries, syncs memory
    /// accounting, and publishes bound updates. `lane` is the row filter's
    /// pre-resolved dictionary verdict lane for this segment.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on decode, cancellation, or reservation error.
    ///
    /// # Panics
    ///
    /// Panics if `seg` lacks its trailing row-index column, which the Phase 1
    /// projection always appends.
    fn ingest_worker_segment(
        &self,
        worker_slot: usize,
        file_seg: (u32, &DecodedSegment),
        lane: Option<&VerdictLane>,
        local: &mut Phase1WorkerLocal,
    ) -> DataFusionResult<()> {
        let (file_idx, seg) = file_seg;
        local.segments_scanned = local.segments_scanned.saturating_add(1);
        check_cancelled(Some(&self.worker_cancel))?;
        let ord_start = local.work.as_ref().map(|_| std::time::Instant::now());
        if self.try_ingest_lane_heads(file_seg, lane, local)? {
            if let (Some(t), Some(w)) = (ord_start, local.work.as_mut()) {
                TopKWork::add_ns(&mut w.ordering_ns, t);
                w.fused_lane_segments = w.fused_lane_segments.saturating_add(1);
                w.fused_lane_rows = w.fused_lane_rows.saturating_add(u64::try_from(seg.len).unwrap_or(u64::MAX));
            }
            return self.publish_worker_bound(worker_slot, local);
        }
        if let (Some(t), Some(w)) = (ord_start, local.work.as_mut()) {
            TopKWork::add_ns(&mut w.ordering_ns, t);
            w.fallback_segments = w.fallback_segments.saturating_add(1);
        }
        let selected = match &self.phase1_scan.row_filter {
            Some(filter) => {
                let growth = seg.len.saturating_sub(local.selected.capacity());
                local.tracked.sync(local.live_bytes().saturating_add(growth))?;
                local.selected.clear();
                local.selected.reserve_exact(seg.len);
                let sel_start = local.work.as_ref().map(|_| std::time::Instant::now());
                let count = filter.select_rows(seg, lane, &mut local.selected, &mut local.ctx, local.work.as_mut())?;
                if let (Some(t), Some(w)) = (sel_start, local.work.as_mut()) { TopKWork::add_ns(&mut w.selection_ns, t); }
                if count == 0 {
                    return Ok(());
                }
                Some(local.selected.as_slice())
            }
            None => None,
        };
        let ord_start = local.work.as_ref().map(|_| std::time::Instant::now());
        let selection_bytes = local.selected.capacity();
        let pre_row_idx_base = local.scratch_bytes();
        let mut ingestor = Phase1SegmentIngestor {
            spec: &self.spec,
            heap: &mut local.heap,
            heap_bytes: &mut local.heap_bytes,
            tracked: &mut local.tracked,
            resolver: &mut local.resolver,
            deferred: &mut local.deferred,
            ctx: &mut local.ctx,
            cancel: Some(&self.worker_cancel),
        };
        let (row_indices, row_idx_buf_bytes) = if self.spec.direct_emit_map.is_some() {
            (None, 0_usize)
        } else {
            let row_idx_col = seg.columns.last().expect("row_index column present");
            let (ids, bytes) = ingestor.extract_row_indices(
                row_idx_col,
                seg.len,
                &mut local.row_idx_buf,
                &mut local.row_idx_valid_buf,
                pre_row_idx_base,
            )?;
            (Some(ids), bytes)
        };

        let seg_res = ingestor.ingest_selected_segment(
            seg,
            (row_indices, selected),
            file_idx,
            row_idx_buf_bytes.saturating_add(selection_bytes),
            &mut local.primary_tile_scratch,
            self.prepared_tiles_metric.as_ref(),
        );
        ingestor.resolver.retire_span();
        if let (Some(t), Some(w)) = (ord_start, local.work.as_mut()) {
            TopKWork::add_ns(&mut w.ordering_ns, t);
        }
        seg_res?;
        self.publish_worker_bound(worker_slot, local)
    }

    /// Ingests segment `file_seg.1` of file `file_seg.0` in one code walk
    /// that applies the lifted row filter's verdict `lane` while selecting
    /// dictionary heads, when the filter reads the lazily read, sorted
    /// front-coded sort column itself
    /// ([`Phase1SegmentIngestor::ingest_deferred_front_coded`]); no per-row
    /// selection is built. Retires span-scoped dictionaries on every return
    /// but `Ok(false)`, which leaves the segment to the selecting path.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on an out-of-range code, a decode failure,
    /// or a reservation failure.
    ///
    /// # Panics
    ///
    /// Panics if the spec has no sort key or `seg` lacks a narrow sort
    /// column. Neither happens: [`VortexTopKScanExec`] admits only plans
    /// with at least one sort key, and the Phase 1 projection peels every
    /// narrow column into each segment.
    fn try_ingest_lane_heads(
        &self,
        (file_idx, seg): (u32, &DecodedSegment),
        lane: Option<&VerdictLane>,
        local: &mut Phase1WorkerLocal,
    ) -> DataFusionResult<bool> {
        let primary_narrow = self.spec.sort_narrow_indices[0];
        let (Some(filter), Some(lane)) = (&self.phase1_scan.row_filter, lane) else {
            return Ok(false);
        };
        let VortexColumn::Dict { codes, codes_validity, values, compacted: None, offset, .. } =
            &seg.columns[primary_narrow]
        else {
            return Ok(false);
        };
        if filter.seg_col != primary_narrow || !is_str_or_bin_sort_type(&self.spec.narrow_types[primary_narrow]) {
            return Ok(false);
        }
        let rows = SegmentRows {
            seg,
            row_indices: None,
            file_idx,
            selected: None,
            extra_scratch_bytes: local.primary_tile_scratch.allocated_bytes().saturating_add(local.selected.capacity()),
        };
        let mut ingestor = Phase1SegmentIngestor {
            spec: &self.spec,
            heap: &mut local.heap,
            heap_bytes: &mut local.heap_bytes,
            tracked: &mut local.tracked,
            resolver: &mut local.resolver,
            deferred: &mut local.deferred,
            ctx: &mut local.ctx,
            cancel: Some(&self.worker_cancel),
        };
        ingestor.prune_deferred_dict_heads();
        let lane = lane.lane.as_slice::<u8>();
        let handled = ingestor.ingest_deferred_front_coded(rows, (codes, codes_validity, *offset), values, Some(lane));
        if !matches!(handled, Ok(false)) {
            ingestor.resolver.retire_span();
        }
        #[cfg(test)]
        if matches!(handled, Ok(true)) {
            FUSED_LANE_SEGMENTS.fetch_add(1, AtomicOrdering::Relaxed);
        }
        handled
    }

    /// Syncs the worker reservation to its live bytes after a segment, then
    /// tightens the shared bound with a full heap's worst key or reports the
    /// partial heap.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if the reservation sync fails.
    fn publish_worker_bound(&self, worker_slot: usize, local: &mut Phase1WorkerLocal) -> DataFusionResult<()> {
        local.tracked.sync(local.live_bytes())?;
        if local.heap.len() >= self.spec.heap_limit()
            && let Some(worst) = local.heap.peek()
        {
            self.shared_bound.tighten(&worst.keys[0]);
        } else {
            self.shared_bound
                .report_worker_partial(worker_slot, &local.heap);
        }
        Ok(())
    }

    /// Releases row scratch, flushes worker-local metrics, releases the
    /// remaining temporary buffers, and shrinks the worker reservation to
    /// exact retained candidate-entry bytes. The worker's suspended
    /// dictionary-head segments are not resumed here: they leave with their
    /// charge as a [`PendingStore`], so the coordinator counts only those the
    /// merged global heap still admits.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if the final reservation shrink fails.
    fn finish_worker_local(&self, mut local: Phase1WorkerLocal) -> DataFusionResult<Phase1WorkerRun> {
        drop(local.row_idx_buf);
        drop(local.row_idx_valid_buf);
        drop(local.selected);
        drop(local.primary_tile_scratch);
        self.substrate.files_opened.add(local.files_opened);
        self.substrate.scans_built.add(local.scans_built);
        self.substrate.segments_scanned.add(local.segments_scanned);
        self.substrate.bytes_read.add(local.bytes_read);
        if let Some(counter) = &self.substrate.decode_ns {
            counter.add(usize::try_from(local.decode_ns).unwrap_or(usize::MAX));
        }
        if let Some(w) = local.work {
            tracing::info!(
                target: "bifrost_execution::top_k_scan",
                peel_ns = w.peel_ns,
                verdict_ns = w.verdict_ns,
                selection_ns = w.selection_ns,
                ordering_ns = w.ordering_ns,
                plain_rows = w.plain_rows,
                rebuilt_onpair_entries = w.rebuilt_onpair_entries,
                rebuilt_other_entries = w.rebuilt_other_entries,
                direct_entries = w.direct_entries,
                deferred_entries = w.deferred_entries,
                lane_builds = w.lane_builds,
                lane_reuses = w.lane_reuses,
                fused_lane_segments = w.fused_lane_segments,
                fused_lane_rows = w.fused_lane_rows,
                fallback_segments = w.fallback_segments,
                "top_k_phase1_work"
            );
        }

        local.resolver.retire_span();
        local.resolver.release_code_scratch();
        let entries = local.heap.into_vec();
        let retained_bytes = local.heap_bytes.saturating_add(
            entries
                .capacity()
                .saturating_mul(std::mem::size_of::<HeapEntry>()),
        );
        local
            .tracked
            .sync_exact(retained_bytes.saturating_add(local.deferred.charged_bytes()))?;
        let pending = PendingStore::split_from(local.deferred, &mut local.tracked);
        Ok((entries, local.heap_bytes, local.tracked, pending))
    }

    /// Resumes `pending`, every merged worker's suspended dictionary-head
    /// segments, into global heap `global` best key first across all workers
    /// ([`PendingDictHeads::drain`]), so a segment the global boundary
    /// displaces is never read. Settles the global reservation to the heap's
    /// exact bytes and tightens the shared bound once the heap is full.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, decode, or reservation
    /// failure; unresumed charges release as `pending` drops.
    fn drain_pending_dict_heads(
        &self,
        pending: PendingDictHeads,
        global: (&mut BinaryHeap<HeapEntry>, &mut usize, &mut FusedReservation),
    ) -> DataFusionResult<()> {
        if pending.is_empty() {
            return Ok(());
        }
        let (heap, heap_bytes, tracked) = global;
        let mut resolver = SpanProbeDictResolver::new(
            Arc::clone(&self.shared_dicts),
            &self.pool,
            "VortexTopKScanExec[prim_dict_probe]",
        );
        let mut ctx = self.phase1_scan.source.vortex_session().create_execution_ctx();
        let mut idle = DeferredDictHeads::default();
        let drained = pending.drain(&mut Phase1SegmentIngestor {
            spec: &self.spec,
            heap,
            heap_bytes,
            tracked,
            resolver: &mut resolver,
            deferred: &mut idle,
            ctx: &mut ctx,
            cancel: Some(&self.worker_cancel),
        });
        resolver.retire_span();
        resolver.release_code_scratch();
        drained?;
        tracked.sync_exact(
            heap_bytes.saturating_add(heap.capacity().saturating_mul(size_of::<HeapEntry>())),
        )?;
        if heap.len() >= self.spec.heap_limit()
            && let Some(worst) = heap.peek()
        {
            self.shared_bound.tighten(&worst.keys[0]);
        }
        Ok(())
    }
}

/// One finished Phase 1 worker: its candidate entries, their owned key
/// bytes, the reservation holding both, and its suspended dictionary-head
/// segments awaiting the global drain.
type Phase1WorkerRun = (Vec<HeapEntry>, usize, FusedReservation, PendingStore);

impl Phase1WorkerLocal {
    /// Bytes retained across segments by the heap, primary tile scratch,
    /// row-filter selection, and dictionary-id scratch: everything
    /// [`Self::live_bytes`] charges except the row-index buffers, which
    /// [`Phase1SegmentIngestor::extract_row_indices`] sizes on top of this base.
    fn scratch_bytes(&self) -> usize {
        self.heap_bytes
            .saturating_add(
                self.heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<HeapEntry>()),
            )
            .saturating_add(self.primary_tile_scratch.allocated_bytes())
            .saturating_add(self.selected.capacity())
            .saturating_add(self.resolver.code_ids_bytes())
            .saturating_add(self.deferred.charged_bytes())
    }

    /// Every byte this worker retains across segments, each buffer counted
    /// exactly once: [`Self::scratch_bytes`] plus the reusable row-index and
    /// row-index validity buffers.
    fn live_bytes(&self) -> usize {
        self.scratch_bytes()
            .saturating_add(
                self.row_idx_buf
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(self.row_idx_valid_buf.capacity())
    }
}

/// Reusable per-worker L1 tile scratch for the single active primary sort
/// column width (e.g. `EventTime` in Q23), allocated once per Phase 1 worker.
enum TopKPrimaryScratch {
    /// No integer/temporal tile scratch needed (e.g. string or float primary key).
    None,
    /// Signed 8-bit integer tile scratch.
    I8(Box<PrimitiveTileScratch<i8>>),
    /// Signed 16-bit integer tile scratch.
    I16(Box<PrimitiveTileScratch<i16>>),
    /// Signed 32-bit integer / `Date32` tile scratch.
    I32(Box<PrimitiveTileScratch<i32>>),
    /// Signed 64-bit integer / `Date64` / `Timestamp` tile scratch.
    I64(Box<PrimitiveTileScratch<i64>>),
    /// Unsigned 8-bit integer tile scratch.
    U8(Box<PrimitiveTileScratch<u8>>),
    /// Unsigned 16-bit integer tile scratch.
    U16(Box<PrimitiveTileScratch<u16>>),
    /// Unsigned 32-bit integer tile scratch.
    U32(Box<PrimitiveTileScratch<u32>>),
    /// Unsigned 64-bit integer tile scratch.
    U64(Box<PrimitiveTileScratch<u64>>),
}

impl TopKPrimaryScratch {
    /// Computes the exact heap bytes required by [`Self::for_data_type`]
    /// without allocating, so Phase 1 workers can pre-admit scratch against
    /// [`FusedReservation`] before allocation.
    fn required_bytes_for_data_type(dt: &DataType) -> usize {
        match dt {
            DataType::Int8 => size_of::<PrimitiveTileScratch<i8>>(),
            DataType::Int16 => size_of::<PrimitiveTileScratch<i16>>(),
            DataType::Int32 | DataType::Date32 => size_of::<PrimitiveTileScratch<i32>>(),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                size_of::<PrimitiveTileScratch<i64>>()
            }
            DataType::UInt8 => size_of::<PrimitiveTileScratch<u8>>(),
            DataType::UInt16 => size_of::<PrimitiveTileScratch<u16>>(),
            DataType::UInt32 => size_of::<PrimitiveTileScratch<u32>>(),
            DataType::UInt64 => size_of::<PrimitiveTileScratch<u64>>(),
            _ => 0,
        }
    }

    /// Pre-allocates the single tile scratch needed for primary sort type `dt`.
    fn for_data_type(dt: &DataType) -> Self {
        match dt {
            DataType::Int8 => Self::I8(Box::default()),
            DataType::Int16 => Self::I16(Box::default()),
            DataType::Int32 | DataType::Date32 => Self::I32(Box::default()),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                Self::I64(Box::default())
            }
            DataType::UInt8 => Self::U8(Box::default()),
            DataType::UInt16 => Self::U16(Box::default()),
            DataType::UInt32 => Self::U32(Box::default()),
            DataType::UInt64 => Self::U64(Box::default()),
            _ => Self::None,
        }
    }

    /// Returns heap bytes currently allocated by this tile scratch.
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::I8(_) => size_of::<PrimitiveTileScratch<i8>>(),
            Self::I16(_) => size_of::<PrimitiveTileScratch<i16>>(),
            Self::I32(_) => size_of::<PrimitiveTileScratch<i32>>(),
            Self::I64(_) => size_of::<PrimitiveTileScratch<i64>>(),
            Self::U8(_) => size_of::<PrimitiveTileScratch<u8>>(),
            Self::U16(_) => size_of::<PrimitiveTileScratch<u16>>(),
            Self::U32(_) => size_of::<PrimitiveTileScratch<u32>>(),
            Self::U64(_) => size_of::<PrimitiveTileScratch<u64>>(),
        }
    }
}

/// Maps a primitive integer primary sort key into [`SortVal`] and compares it
/// against a stored [`SortVal`] without duplicating signed vs unsigned loops.
trait PrimarySortInt: Copy {
    /// Converts this primitive integer into its canonical [`SortVal`].
    fn into_sort_val(self) -> SortVal;

    /// Compares this value against a non-null [`SortVal`].
    fn cmp_sort_val(self, other: &SortVal) -> Ordering;
}

macro_rules! impl_primary_sort_signed {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimarySortInt for $t {
                #[inline]
                fn into_sort_val(self) -> SortVal {
                    SortVal::I64(i64::from(self))
                }

                #[inline]
                fn cmp_sort_val(self, other: &SortVal) -> Ordering {
                    match other {
                        SortVal::I64(y) => i64::from(self).cmp(y),
                        _ => Ordering::Equal,
                    }
                }
            }
        )+
    };
}

macro_rules! impl_primary_sort_unsigned {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimarySortInt for $t {
                #[inline]
                fn into_sort_val(self) -> SortVal {
                    SortVal::U64(u64::from(self))
                }

                #[inline]
                fn cmp_sort_val(self, other: &SortVal) -> Ordering {
                    match other {
                        SortVal::U64(y) => u64::from(self).cmp(y),
                        _ => Ordering::Equal,
                    }
                }
            }
        )+
    };
}

impl_primary_sort_signed!(i8, i16, i32, i64);
impl_primary_sort_unsigned!(u8, u16, u32, u64);

/// Compares secondary sort columns `1..num_sort_cols` (and finally the
/// deterministic `(file_idx, row_idx)` tie-breaker) at row `r` against `worst`
/// by borrowing without allocating owned [`SortVal::Bytes`] or `Vec<SortVal>`.
///
/// Returns `Ok(true)` only when the complete tuple strictly improves `worst`
/// and must be materialized into the bounded heap.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if reading a secondary sort column fails.
#[inline]
fn tie_beats_worst(
    seg: &DecodedSegment,
    r: usize,
    row_pos: (u32, u64),
    spec: &TopKScanSpec,
    worst: &HeapEntry,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<bool> {
    for s_idx in 1..spec.sort_options.len() {
        let ni = spec.sort_narrow_indices[s_idx];
        let dt = &spec.narrow_types[ni];
        let ord = cmp_col_row_against_sort_val(
            &seg.columns[ni],
            dt,
            r,
            &worst.keys[s_idx],
            spec.sort_options[s_idx],
            resolver,
            ctx,
        )?;
        match ord {
            Ordering::Less => return Ok(true),
            Ordering::Greater => return Ok(false),
            Ordering::Equal => {}
        }
    }
    Ok(row_pos < (worst.file_idx, worst.row_idx))
}

/// Immutable per-segment metadata and live scratch overhead passed into
/// [`Phase1SegmentIngestor`] ingestion paths.
#[derive(Clone, Copy)]
struct SegmentRows<'a> {
    /// Decoded segment columns for the current scan batch.
    seg: &'a DecodedSegment,
    /// Optional physical row indices (`None` when direct-emitting without Phase 2).
    row_indices: Option<&'a [u64]>,
    /// Physical file index within the query's deduplicated file table.
    file_idx: u32,
    /// Optional lifted row-filter verdicts; `None` selects every row.
    selected: Option<&'a [bool]>,
    /// Live scratch bytes (tile scratch, row-index buffers, aux buffers) charged
    /// alongside the bounded heap during candidate admission.
    extra_scratch_bytes: usize,
}

impl SegmentRows<'_> {
    /// Returns the physical row index for segment-local row `r`.
    #[inline]
    fn row_idx(&self, r: usize) -> u64 {
        self.row_indices.map_or(r as u64, |ids| ids[r])
    }

    /// Returns `true` when segment-local row `r` passes the lifted row filter.
    #[inline]
    fn is_selected(&self, r: usize) -> bool {
        self.selected.is_none_or(|selected| selected[r])
    }

    /// Returns a copy with `extra_scratch_bytes` replaced by `bytes`.
    #[inline]
    fn with_extra_scratch(self, bytes: usize) -> Self {
        Self {
            extra_scratch_bytes: bytes,
            ..self
        }
    }
}

/// Stateful segment-level Top-K heap ingestor owning mutable references to the
/// worker's bounded heap, reservation, dictionary resolver, and execution context.
struct Phase1SegmentIngestor<'a> {
    /// Immutable Top-K execution specification.
    spec: &'a TopKScanSpec,
    /// Worker-local bounded Top-K max-heap.
    heap: &'a mut BinaryHeap<HeapEntry>,
    /// Owned candidate-key heap bytes currently inside `heap`.
    heap_bytes: &'a mut usize,
    /// Worker-local memory reservation covering heap and scratch buffers.
    tracked: &'a mut FusedReservation,
    /// Span-scoped dictionary probe resolver.
    resolver: &'a mut SpanProbeDictResolver,
    /// Worker-local suspended key-only dictionary-head segments.
    deferred: &'a mut DeferredDictHeads,
    /// Vortex execution context.
    ctx: &'a mut ExecutionCtx,
    /// Optional query/phase cancellation token.
    cancel: Option<&'a CancellationToken>,
}

/// Optional direct dictionary filter + shared bound for prepared-primitive ingestion.
type DirectCandidateFilter<'a> = (
    (&'a DictCodes, &'a Mask, usize, &'a DirectDictValues, &'a LiteralMatch<'a>),
    Option<&'a SortVal>,
);

impl Phase1SegmentIngestor<'_> {
    /// Bytes retained by the bounded heap, its backing capacity, the
    /// resolver's dictionary-id scratch, and the suspended dictionary-head
    /// segments, plus `extra_scratch_bytes` of live segment scratch: the base
    /// every candidate-admission charge grows from.
    fn live_heap_bytes(&self, extra_scratch_bytes: usize) -> usize {
        self.heap_bytes
            .saturating_add(
                self.heap
                    .capacity()
                    .saturating_mul(std::mem::size_of::<HeapEntry>()),
            )
            .saturating_add(self.resolver.code_ids_bytes())
            .saturating_add(self.deferred.charged_bytes())
            .saturating_add(extra_scratch_bytes)
    }

    /// Materializes candidate sort keys for winning row `r` (pre-admitting heap
    /// bytes against `self.tracked` BEFORE allocation, preserving live
    /// `rows.extra_scratch_bytes`) and pushes the entry into `self.heap`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading a sort key or reserving memory fails.
    fn admit_candidate_row(
        &mut self,
        rows: SegmentRows<'_>,
        r: usize,
        row_idx: u64,
        mut predecoded_primary: Option<SortVal>,
    ) -> DataFusionResult<Option<HeapEntry>> {
        let heap_limit = self.spec.heap_limit();
        let num_sort_cols = self.spec.sort_options.len();
        let fixed_keys_bytes = num_sort_cols.saturating_mul(std::mem::size_of::<SortVal>());
        let base_bytes = self.live_heap_bytes(rows.extra_scratch_bytes);
        let mut pending_bytes = fixed_keys_bytes.saturating_add(
            predecoded_primary
                .as_ref()
                .map_or(0, SortVal::heap_bytes),
        );
        self.tracked
            .sync(base_bytes.saturating_add(pending_bytes))?;
        let mut keys = Vec::with_capacity(num_sort_cols);
        for s_idx in 0..num_sort_cols {
            let val = if s_idx == 0
                && let Some(primary) = predecoded_primary.take()
            {
                // Already counted in `pending_bytes` while it was live.
                keys.push(primary);
                continue;
            } else {
                let ni = self.spec.sort_narrow_indices[s_idx];
                let dt = &self.spec.narrow_types[ni];
                read_sort_val(
                    &rows.seg.columns[ni],
                    dt,
                    r,
                    self.resolver,
                    self.ctx,
                    self.tracked,
                    base_bytes.saturating_add(pending_bytes),
                )?
            };
            pending_bytes = pending_bytes.saturating_add(val.heap_bytes());
            keys.push(val);
        }
        let candidate = HeapEntry {
            keys,
            options: Arc::clone(&self.spec.sort_options),
            file_idx: rows.file_idx,
            row_idx,
        };
        Ok(push_bounded_heap(
            self.heap,
            self.heap_bytes,
            candidate,
            heap_limit,
        ))
    }

    /// Evaluates one decoded primitive primary sort key `row_val` against the
    /// bounded heap threshold, checking secondary tie-break columns by borrowing
    /// via [`tie_beats_worst`] before admitting a winning row.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if tie-break reading or memory reservation fails.
    #[inline]
    fn consider_primary_row<T: PrimarySortInt>(
        &mut self,
        rows: SegmentRows<'_>,
        r: usize,
        row_idx: u64,
        row_val: Option<T>,
    ) -> DataFusionResult<()> {
        if !rows.is_selected(r) {
            return Ok(());
        }
        let heap_limit = self.spec.heap_limit();
        let primary_opts = self.spec.sort_options[0];
        if self.heap.len() >= heap_limit
            && let Some(worst) = self.heap.peek()
        {
            let ord = cmp_opt_against_sort_val(row_val, &worst.keys[0], primary_opts, |x, o| {
                x.cmp_sort_val(o)
            });
            if ord == Ordering::Greater {
                return Ok(());
            }
            if ord == Ordering::Equal
                && !tie_beats_worst(
                    rows.seg,
                    r,
                    (rows.file_idx, row_idx),
                    self.spec,
                    worst,
                    self.resolver,
                    self.ctx,
                )?
            {
                return Ok(());
            }
        }
        let primary_sv = row_val.map_or(SortVal::Null, PrimarySortInt::into_sort_val);
        self.admit_candidate_row(rows, r, row_idx, Some(primary_sv))
            .map(drop)
    }

    /// Attempts [`PreparedPrimitive<T>`] tile ingestion for a primitive or
    /// `PackedPrimitive` integer/temporal primary sort column, returning
    /// `Ok(true)` when handled or `Ok(false)` to fall back to generic ingestion.
    /// A tile holding no row the lifted row filter selected is never decoded,
    /// so a sparse filter decodes only the tiles its matches fall in.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if tile decoding, tie-break reading,
    /// cancellation, or memory reservation fails.
    ///
    /// # Panics
    ///
    /// Panics if `rows.selected` is shorter than `col.3`. It never is: the
    /// selection holds one verdict per segment row.
    fn try_ingest_prepared_primary<T: FastLanesChunkUnpack + PrimarySortInt>(
        &mut self,
        rows: SegmentRows<'_>,
        col: (&vortex::array::ArrayRef, &Mask, usize, usize),
        row_idx_buf_bytes: usize,
        tile_scratch: &mut PrimitiveTileScratch<T>,
        prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
        direct_filter: Option<DirectCandidateFilter<'_>>,
    ) -> DataFusionResult<bool> {
        let (array, validity, offset, seg_len) = col;
        let sliced = if offset == 0 && seg_len == array.len() {
            array.clone()
        } else {
            array
                .slice(offset..offset + seg_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let aux_bytes = prepared_primitive_aux_bytes_from_mask::<T>(&sliced, validity);
        let extra_scratch_bytes = size_of::<PrimitiveTileScratch<T>>()
            .saturating_add(row_idx_buf_bytes)
            .saturating_add(aux_bytes);
        if let Err(err) = self.tracked.sync(self.live_heap_bytes(extra_scratch_bytes)) {
            return if direct_filter.is_some() && matches!(err, DataFusionError::ResourcesExhausted(_)) {
                Ok(false)
            } else {
                Err(err)
            };
        }

        let Some(prepared) = PreparedPrimitive::<T>::try_new(sliced, &[], self.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
        else {
            return Ok(false);
        };

        let tile_rows = rows.with_extra_scratch(extra_scratch_bytes);
        let heap_limit = self.spec.heap_limit();
        let primary_opts = self.spec.sort_options[0];
        let mut tile_start = 0_usize;
        let mut candidates: [(u16, Option<T>); FL_CHUNK_SIZE] = [(0, None); FL_CHUNK_SIZE];
        while tile_start < seg_len {
            check_cancelled(self.cancel)?;
            let tile_end = (tile_start + FL_CHUNK_SIZE).min(seg_len);
            // A lifted row filter selected no row of this tile: skip its decode.
            if rows.selected.is_some_and(|s| !s[tile_start..tile_end].contains(&true)) {
                tile_start = tile_end;
                continue;
            }
            let local_worst = (self.heap.len() >= heap_limit)
                .then(|| self.heap.peek().map(|w| &w.keys[0]))
                .flatten();
            let shared_worst = direct_filter.and_then(|(_, sw)| sw);
            let worst_primary = match (local_worst, shared_worst) {
                (Some(l), Some(s)) if l.cmp_with(s, primary_opts) == Ordering::Less => Some(l),
                (_, Some(s)) => Some(s),
                (Some(l), None) => Some(l),
                (None, None) => None,
            };
            let tile_metric = (direct_filter.is_none() || tile_start != 0).then_some(prepared_tiles_metric).flatten();
            let cand_len = filter_prepared_primary_tile(
                &prepared,
                validity,
                (offset, tile_start, tile_end),
                worst_primary,
                primary_opts,
                (tile_scratch, tile_metric),
                &mut candidates,
            )?;
            if let Some(((_, _, _, direct, _), _)) = direct_filter && tile_start == 0 {
                if cand_len >= direct.len() { return Ok(false); }
                if let Some(m) = prepared_tiles_metric { m.add(1); }
            }
            for &(local_r_u16, val_opt) in &candidates[..cand_len] {
                let r = tile_start + usize::from(local_r_u16);
                if let Some(((codes, codes_validity, code_offset, direct, literal), _)) = direct_filter {
                    let entry = if !codes_validity.all_true() && !codes_validity.value(code_offset + r) {
                        None
                    } else {
                        direct.entry(codes.read_at(code_offset + r, self.ctx)?)?
                    };
                    #[cfg(test)] CANDIDATE_FIRST_CHECKS.fetch_add(1, AtomicOrdering::Relaxed);
                    if !literal.matches(entry)? { continue; }
                }
                let row_idx = tile_rows.row_idx(r);
                self.consider_primary_row(tile_rows, r, row_idx, val_opt)?;
            }
            tile_start = tile_end;
        }
        Ok(true)
    }

    /// Dispatches prepared-primitive tile ingestion across all supported
    /// integer/temporal [`TopKPrimaryScratch`] widths.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if tile decoding, cancellation, or
    /// memory reservation fails.
    fn dispatch_prepared_primary(
        &mut self,
        rows: SegmentRows<'_>,
        col: (&vortex::array::ArrayRef, &Mask, usize, usize),
        row_idx_buf_bytes: usize,
        primary_tile_scratch: &mut TopKPrimaryScratch,
        prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
        direct_filter: Option<DirectCandidateFilter<'_>>,
    ) -> DataFusionResult<bool> {
        match primary_tile_scratch {
            TopKPrimaryScratch::I8(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::I16(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::I32(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::I64(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::U8(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::U16(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::U32(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::U64(ts) => self.try_ingest_prepared_primary(rows, col, row_idx_buf_bytes, ts, prepared_tiles_metric, direct_filter),
            TopKPrimaryScratch::None => Ok(false),
        }
    }

    /// Tight register-loop ingestion for a contiguous slice of primitive
    /// integer or temporal primary sort keys (Arrow fallback fast path).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if tie-break reading, cancellation, or
    /// memory reservation fails.
    fn ingest_primary_slice<T: PrimarySortInt>(
        &mut self,
        rows: SegmentRows<'_>,
        values: &[T],
        nulls: Option<&arrow::buffer::NullBuffer>,
        offset: usize,
    ) -> DataFusionResult<()> {
        let slice = &values[offset..offset + rows.seg.len];
        let heap_limit = self.spec.heap_limit();
        let primary_opts = self.spec.sort_options[0];
        let mut tile_start = 0_usize;
        let mut candidates = [0_u16; FL_CHUNK_SIZE];
        while tile_start < slice.len() {
            check_cancelled(self.cancel)?;
            let tile_end = (tile_start + FL_CHUNK_SIZE).min(slice.len());
            let worst_primary = (self.heap.len() >= heap_limit)
                .then(|| self.heap.peek().map(|w| &w.keys[0]))
                .flatten();
            let run_tile = || -> usize {
                let mut cand_len = 0_usize;
                for (local_r, &raw_v) in slice[tile_start..tile_end].iter().enumerate() {
                    let r = tile_start + local_r;
                    let row_val = nulls
                        .is_none_or(|nb| nb.is_valid(offset + r))
                        .then_some(raw_v);
                    if let Some(worst_key) = worst_primary {
                        let ord = cmp_opt_against_sort_val(
                            row_val,
                            worst_key,
                            primary_opts,
                            PrimarySortInt::cmp_sort_val,
                        );
                        if ord == Ordering::Greater {
                            continue;
                        }
                    }
                    candidates[cand_len] = u16::try_from(local_r).unwrap_or(u16::MAX);
                    cand_len += 1;
                }
                cand_len
            };
            #[cfg(any(test, feature = "test-support"))]
            let cand_len = super::worker_span::run_in_worker_hot_loop_scope(run_tile);
            #[cfg(not(any(test, feature = "test-support")))]
            let cand_len = {
                let mut run_tile = run_tile;
                run_tile()
            };

            for &local_r_u16 in &candidates[..cand_len] {
                let r = tile_start + usize::from(local_r_u16);
                let row_val = nulls
                    .is_none_or(|nb| nb.is_valid(offset + r))
                    .then_some(slice[r]);
                let row_idx = rows.row_idx(r);
                self.consider_primary_row(rows, r, row_idx, row_val)?;
            }
            tile_start = tile_end;
        }
        Ok(())
    }

    /// Attempts to downcast an Arrow primitive array of type `A` and ingest its
    /// primary values slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if slice ingestion fails.
    fn try_ingest_typed_arrow_prim<A>(
        &mut self,
        rows: SegmentRows<'_>,
        array: &dyn arrow::array::Array,
        offset: usize,
    ) -> DataFusionResult<bool>
    where
        A: arrow::array::ArrowPrimitiveType,
        A::Native: PrimarySortInt,
    {
        let Some(a) = array
            .as_any()
            .downcast_ref::<arrow::array::PrimitiveArray<A>>()
        else {
            return Ok(false);
        };
        self.ingest_primary_slice(rows, a.values().as_ref(), a.nulls(), offset)?;
        Ok(true)
    }

    /// Dispatches an Arrow primitive primary column once per segment into a
    /// tight register loop, returning `Ok(true)` if handled.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if tie-break reading, cancellation, or
    /// memory reservation fails.
    fn try_ingest_arrow_primary_primitive(
        &mut self,
        rows: SegmentRows<'_>,
        array: &dyn arrow::array::Array,
        dt: &DataType,
        offset: usize,
    ) -> DataFusionResult<bool> {
        use arrow::datatypes::{
            Date32Type, Date64Type, Int8Type, Int16Type, Int32Type, Int64Type,
            TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
            TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
        };
        match dt {
            DataType::Int8 => self.try_ingest_typed_arrow_prim::<Int8Type>(rows, array, offset),
            DataType::Int16 => self.try_ingest_typed_arrow_prim::<Int16Type>(rows, array, offset),
            DataType::Int32 => self.try_ingest_typed_arrow_prim::<Int32Type>(rows, array, offset),
            DataType::Int64 => self.try_ingest_typed_arrow_prim::<Int64Type>(rows, array, offset),
            DataType::Date32 => self.try_ingest_typed_arrow_prim::<Date32Type>(rows, array, offset),
            DataType::Date64 => self.try_ingest_typed_arrow_prim::<Date64Type>(rows, array, offset),
            DataType::Timestamp(TimeUnit::Second, _) => {
                self.try_ingest_typed_arrow_prim::<TimestampSecondType>(rows, array, offset)
            }
            DataType::Timestamp(TimeUnit::Millisecond, _) => {
                self.try_ingest_typed_arrow_prim::<TimestampMillisecondType>(rows, array, offset)
            }
            DataType::Timestamp(TimeUnit::Microsecond, _) => {
                self.try_ingest_typed_arrow_prim::<TimestampMicrosecondType>(rows, array, offset)
            }
            DataType::Timestamp(TimeUnit::Nanosecond, _) => {
                self.try_ingest_typed_arrow_prim::<TimestampNanosecondType>(rows, array, offset)
            }
            DataType::UInt8 => self.try_ingest_typed_arrow_prim::<UInt8Type>(rows, array, offset),
            DataType::UInt16 => self.try_ingest_typed_arrow_prim::<UInt16Type>(rows, array, offset),
            DataType::UInt32 => self.try_ingest_typed_arrow_prim::<UInt32Type>(rows, array, offset),
            DataType::UInt64 => self.try_ingest_typed_arrow_prim::<UInt64Type>(rows, array, offset),
            _ => Ok(false),
        }
    }

    /// [`Self::ingest_selected_segment`] over every row of `seg`.
    ///
    /// # Errors
    ///
    /// Same as [`Self::ingest_selected_segment`].
    #[cfg(test)]
    fn ingest_segment(
        &mut self,
        seg: &DecodedSegment,
        row_indices: Option<&[u64]>,
        file_idx: u32,
        row_idx_buf_bytes: usize,
        primary_tile_scratch: &mut TopKPrimaryScratch,
        prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
    ) -> DataFusionResult<()> {
        self.ingest_selected_segment(
            seg,
            (row_indices, None),
            file_idx,
            row_idx_buf_bytes,
            primary_tile_scratch,
            prepared_tiles_metric,
        )
    }

    /// General multi-column / primitive / string segment ingestion over the
    /// rows `selection.1` admits (`None` admits every row), with physical row
    /// indices `selection.0` and `row_idx_buf_bytes` of live auxiliary scratch.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading or decoding a sort-key value
    /// fails, on cancellation, or if memory reservation hits the pool limit.
    fn ingest_selected_segment(
        &mut self,
        seg: &DecodedSegment,
        selection: (Option<&[u64]>, Option<&[bool]>),
        file_idx: u32,
        row_idx_buf_bytes: usize,
        primary_tile_scratch: &mut TopKPrimaryScratch,
        prepared_tiles_metric: Option<&datafusion::physical_plan::metrics::Count>,
    ) -> DataFusionResult<()> {
        let (row_indices, selected) = selection;
        let heap_limit = self.spec.heap_limit();
        let primary_narrow = self.spec.sort_narrow_indices[0];
        let primary_dt = &self.spec.narrow_types[primary_narrow];
        let primary_opts = self.spec.sort_options[0];
        let extra_scratch_bytes = primary_tile_scratch
            .allocated_bytes()
            .saturating_add(row_idx_buf_bytes);
        let rows = SegmentRows {
            seg,
            row_indices,
            file_idx,
            selected,
            extra_scratch_bytes,
        };

        let prepared_primary = match &seg.columns[primary_narrow] {
            VortexColumn::PackedPrimitive {
                array,
                validity,
                offset,
                len,
            } => Some((array.clone(), validity, *offset, *len)),
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                len,
            } => Some((array.clone().into_array(), validity, *offset, *len)),
            _ => None,
        };
        if let Some((array, validity, offset, len)) = prepared_primary
            && self.dispatch_prepared_primary(
                rows,
                (&array, validity, offset, len),
                row_idx_buf_bytes,
                primary_tile_scratch,
                prepared_tiles_metric,
                None,
            )?
        {
            return Ok(());
        }

        if let VortexColumn::ArrowFallback { array, offset, .. } = &seg.columns[primary_narrow]
            && self.try_ingest_arrow_primary_primitive(rows, array.as_ref(), primary_dt, *offset)?
        {
            return Ok(());
        }

        if self.try_ingest_dict_string_heads(rows)? {
            return Ok(());
        }

        for r in 0..seg.len {
            let row_idx = rows.row_idx(r);
            if (r & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(self.cancel)?;
            }
            if !rows.is_selected(r) {
                continue;
            }
            if self.heap.len() >= heap_limit
                && let Some(worst) = self.heap.peek()
            {
                let ord = cmp_col_row_against_sort_val(
                    &seg.columns[primary_narrow],
                    primary_dt,
                    r,
                    &worst.keys[0],
                    primary_opts,
                    self.resolver,
                    self.ctx,
                )?;
                if ord == Ordering::Greater {
                    continue;
                }
                if ord == Ordering::Equal
                    && !tie_beats_worst(
                        seg,
                        r,
                        (file_idx, row_idx),
                        self.spec,
                        worst,
                        self.resolver,
                        self.ctx,
                    )?
                {
                    continue;
                }
            }
            self.admit_candidate_row(rows, r, row_idx, None)?;
        }
        Ok(())
    }
}

/// Decodes one [`PreparedPrimitive<T>`] tile inside the worker hot-loop scope
/// and filters rows against `worst_primary`, returning the candidate count
/// written into `candidates`.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex tile decoding fails.
fn filter_prepared_primary_tile<T: FastLanesChunkUnpack + PrimarySortInt>(
    prepared: &PreparedPrimitive<T>,
    validity: &Mask,
    bounds: (usize, usize, usize),
    worst_primary: Option<&SortVal>,
    primary_opts: SortOptions,
    scratch: (
        &mut PrimitiveTileScratch<T>,
        Option<&datafusion::physical_plan::metrics::Count>,
    ),
    candidates: &mut [(u16, Option<T>); FL_CHUNK_SIZE],
) -> DataFusionResult<usize> {
    let (offset, tile_start, tile_end) = bounds;
    let (tile_scratch, prepared_tiles_metric) = scratch;
    let check_outer_mask = !matches!(validity, Mask::AllTrue(_));
    let all_outer_null = matches!(validity, Mask::AllFalse(_));
    let run_tile = || -> DataFusionResult<usize> {
        let tile = prepared
            .decode_tile(tile_start..tile_end, tile_scratch)
            .map_err(df_vortex_err)?;
        if let Some(counter) = prepared_tiles_metric {
            counter.add(1);
        }

        let mut cand_len = 0_usize;
        for (local_r, &raw_v) in tile.values.iter().enumerate() {
            let r = tile_start + local_r;
            let is_valid = if all_outer_null {
                false
            } else {
                let tile_ok = match tile.validity {
                    TileValidity::AllNull => false,
                    TileValidity::AllValid => true,
                    TileValidity::Mask(m) => m[local_r],
                };
                tile_ok && (!check_outer_mask || validity.value(offset + r))
            };
            let val_opt = is_valid.then_some(raw_v);
            if let Some(worst_key) = worst_primary {
                let ord = cmp_opt_against_sort_val(
                    val_opt,
                    worst_key,
                    primary_opts,
                    PrimarySortInt::cmp_sort_val,
                );
                if ord == Ordering::Greater {
                    continue;
                }
            }
            candidates[cand_len] = (u16::try_from(local_r).unwrap_or(u16::MAX), val_opt);
            cand_len += 1;
        }
        Ok(cand_len)
    };
    #[cfg(any(test, feature = "test-support"))]
    {
        super::worker_span::run_in_worker_hot_loop_scope(run_tile)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let mut run_tile = run_tile;
        run_tile()
    }
}

impl SpanProbeDictResolver {
    /// Replaces the full-domain record with the lazily read front-coded
    /// dictionary slices of scan batch `chunk` (column `col` of each struct
    /// leaf) that the batch delivers whole and whose Vortex read proved every
    /// entry referenced by a valid code
    /// (`DictArrayExt::has_all_values_referenced`, which slicing and filtering
    /// reset). A recorded slice's `n` best codes therefore each stand for a
    /// delivered row, which lets [`TopKIngestor::ingest_deferred_front_coded`]
    /// seed its part cut before reading any. Nullable rows, slices, and any
    /// other shape record nothing. The walk allocates nothing but the record,
    /// whose growth `tracked` admits on top of the worker's `live` bytes
    /// before it reallocates.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `tracked` refuses
    /// the record's growth.
    fn record_full_domain(
        &mut self,
        chunk: &VortexArrayRef,
        col: usize,
        ctx: &ExecutionCtx,
        (tracked, live): (&mut FusedReservation, usize),
    ) -> DataFusionResult<()> {
        use vortex::array::arrays::dict::{DictArrayExt as _, DictArraySlotsExt as _};
        use vortex::array::arrays::struct_::StructArrayExt as _;
        use vortex::array::arrays::{Dict, Struct};

        use crate::vortex_engine::vector::{
            unwrap_prim_extension, unwrap_shared, visit_chunked_and_slice,
        };
        let key_bytes = size_of::<FullDomainSlice>();
        let full_domain = &mut self.full_domain;
        full_domain.clear();
        let mut grown_bytes = 0_usize;
        visit_chunked_and_slice(chunk, 0, chunk.len(), 0, &mut |leaf, offset, len, _| {
            let Some(field) = leaf
                .as_opt::<Struct>()
                .filter(|_| !leaf.dtype().is_nullable())
                .and_then(|row| row.unmasked_field_opt(col).cloned())
            else {
                return Ok(());
            };
            visit_chunked_and_slice(&field, offset, len, 0, &mut |field, offset, len, _| {
                let Some(dict) = field.as_opt::<Dict>() else {
                    return Ok(());
                };
                if offset != 0 || len != field.len() || !dict.has_all_values_referenced() {
                    return Ok(());
                }
                let values = unwrap_prim_extension(unwrap_shared(dict.values().clone()));
                let Some(deferred) =
                    crate::vortex_scan::DeferredFrontCoded::detect(&values, ctx)
                else {
                    return Ok(());
                };
                let cap = full_domain.capacity();
                if full_domain.len() == cap {
                    let grown = cap.saturating_mul(2).max(4);
                    grown_bytes = grown_bytes.saturating_add((grown - cap).saturating_mul(key_bytes));
                    tracked.try_grow_to(live.saturating_add(grown_bytes))?;
                    full_domain.reserve_exact(grown - full_domain.len());
                }
                full_domain.push((deferred.key(), None));
                Ok(())
            })
        })
    }
}
