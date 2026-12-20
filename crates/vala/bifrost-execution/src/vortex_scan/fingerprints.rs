/// Conservative heap byte reservation for one session-local
/// [`vortex::encodings::pco::PcoScratchPool`] retaining a single
/// `PcoDecodeWorkspace` (`pco::DecompressorScratch` ~12.5 KiB plus vector/Arc
/// overhead).
const PCO_SCRATCH_POOL_RETAINED_BYTES: usize = 16 * 1024;

/// Fixed, zero-allocation capacity of live scratches tracked in
/// [`POOL_OPTIONAL_SCRATCHES`] for shared-[`MemoryPool`] optional retention
/// reclamation. A scratch refuses optional retention if the registry is full so
/// no scratch can ever hold un-reclaimable optional credit.
const MAX_POOL_OPTIONAL_SCRATCHES: usize = 256;

/// One weak registration tying an [`OptionalScratchRetention`] handle to the
/// [`MemoryPool`] admission domain against which it holds optional credit.
struct PoolOptionalSlot {
    /// Weak handle to the owning query [`MemoryPool`] (prevents address reuse
    /// while registered).
    pool: std::sync::Weak<dyn MemoryPool>,
    /// Weak handle to the reclaimable optional retention state.
    optional: std::sync::Weak<OptionalScratchRetention>,
}

/// Process-wide fixed-capacity, zero-allocation registry of live scratches
/// holding optional retention credit, keyed by shared [`MemoryPool`] identity
/// so mandatory decodes on any entry can reclaim active or idle optional credit
/// from any scratch sharing the same pool before returning OOM.
static POOL_OPTIONAL_SCRATCHES: std::sync::Mutex<
    [Option<PoolOptionalSlot>; MAX_POOL_OPTIONAL_SCRATCHES],
> = std::sync::Mutex::new([const { None }; MAX_POOL_OPTIONAL_SCRATCHES]);

/// Registers `optional` under `pool` in [`POOL_OPTIONAL_SCRATCHES`] while
/// pruning dead handles, returning `false` if all slots are occupied by live
/// scratches.
fn register_pool_optional_scratch(
    pool: &Arc<dyn MemoryPool>,
    optional: &Arc<OptionalScratchRetention>,
) -> bool {
    let mut slots = POOL_OPTIONAL_SCRATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut free_idx: Option<usize> = None;
    for (idx, slot) in slots.iter_mut().enumerate() {
        match slot.as_ref() {
            None => {
                if free_idx.is_none() {
                    free_idx = Some(idx);
                }
            }
            Some(entry) => {
                if entry.pool.strong_count() == 0 || entry.optional.strong_count() == 0 {
                    *slot = None;
                    if free_idx.is_none() {
                        free_idx = Some(idx);
                    }
                } else if std::ptr::addr_eq(entry.optional.as_ptr(), Arc::as_ptr(optional)) {
                    return true;
                }
            }
        }
    }
    if let Some(idx) = free_idx {
        slots[idx] = Some(PoolOptionalSlot {
            pool: Arc::downgrade(pool),
            optional: Arc::downgrade(optional),
        });
        true
    } else {
        false
    }
}

/// Removes `optional` (and any dead handles) from [`POOL_OPTIONAL_SCRATCHES`].
fn unregister_pool_optional_scratch(optional: &Arc<OptionalScratchRetention>) {
    let mut slots = POOL_OPTIONAL_SCRATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for slot in slots.iter_mut() {
        if let Some(entry) = slot.as_ref()
            && (entry.pool.strong_count() == 0
                || entry.optional.strong_count() == 0
                || std::ptr::addr_eq(entry.optional.as_ptr(), Arc::as_ptr(optional)))
        {
            *slot = None;
        }
    }
}

/// Reclaims optional recycler and `PcoScratchPool` retention from every live
/// scratch registered against `pool`, without holding
/// [`POOL_OPTIONAL_SCRATCHES`] during reclamation.
fn reclaim_pool_optional_scratches(pool: &Arc<dyn MemoryPool>) {
    let mut targets = [const { None }; MAX_POOL_OPTIONAL_SCRATCHES];
    let mut count = 0_usize;
    {
        let mut slots = POOL_OPTIONAL_SCRATCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in slots.iter_mut() {
            let Some(entry) = slot.as_ref() else {
                continue;
            };
            if entry.pool.strong_count() == 0 || entry.optional.strong_count() == 0 {
                *slot = None;
                continue;
            }
            if std::ptr::addr_eq(entry.pool.as_ptr(), Arc::as_ptr(pool)) {
                if let Some(opt) = entry.optional.upgrade() {
                    targets[count] = Some(opt);
                    count += 1;
                } else {
                    *slot = None;
                }
            }
        }
    }
    for opt in targets.into_iter().take(count).flatten() {
        opt.reclaim();
    }
}

/// Mutable optional decode retention state (`pco_pool` and `recycler` declared
/// before `reservation` so pooled buffers drop before releasing pool bytes).
struct OptionalScratchRetentionState {
    /// Admitted session-local PCO codec workspace pool, or `None` when disabled.
    pco_pool: Option<vortex::encodings::pco::PcoScratchPool>,
    /// Execution-local recycling allocator for transient `OnPair`/`Pco` buffers.
    recycler: vortex::array::memory::RecyclingBufferAllocator,
    /// Bytes reserved for [`Self::recycler`] parked buffers.
    recycler_reserved_bytes: usize,
    /// Bytes reserved for [`Self::pco_pool`] codec workspace retention.
    pco_pool_reserved_bytes: usize,
    /// Query memory reservation governing optional recycler + PCO pool bytes.
    reservation: Option<MemoryReservation>,
}

/// Thread-safe reclaimable handle for one [`FrontCodedResolveScratch`]'s
/// optional recycler and `PcoScratchPool` retention.
struct OptionalScratchRetention {
    /// Lock-free mirror of `recycler_reserved_bytes + pco_pool_reserved_bytes`.
    reserved_bytes: std::sync::atomic::AtomicUsize,
    /// Set by [`Self::reclaim`] when a live `PcoScratchPool` was cleared so
    /// the owning scratch detaches it from `ExecutionCtx` before next decode.
    pco_detach_pending: std::sync::atomic::AtomicBool,
    /// Whether this handle is currently registered in
    /// [`POOL_OPTIONAL_SCRATCHES`] (mutated exclusively by the owning scratch).
    registered: std::sync::atomic::AtomicBool,
    /// Mutex-protected optional retention state.
    state: std::sync::Mutex<OptionalScratchRetentionState>,
}

impl std::fmt::Debug for OptionalScratchRetention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OptionalScratchRetention")
            .field("reserved_bytes", &self.reserved_bytes())
            .finish_non_exhaustive()
    }
}

impl OptionalScratchRetention {
    /// Creates an empty optional retention controller bound to `recycler`.
    fn new(recycler: vortex::array::memory::RecyclingBufferAllocator) -> Self {
        Self {
            reserved_bytes: std::sync::atomic::AtomicUsize::new(0),
            pco_detach_pending: std::sync::atomic::AtomicBool::new(false),
            registered: std::sync::atomic::AtomicBool::new(false),
            state: std::sync::Mutex::new(OptionalScratchRetentionState {
                pco_pool: None,
                recycler,
                recycler_reserved_bytes: 0,
                pco_pool_reserved_bytes: 0,
                reservation: None,
            }),
        }
    }

    /// Returns total bytes currently reserved for optional retention.
    #[inline]
    fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Returns `true` when this handle is registered in
    /// [`POOL_OPTIONAL_SCRATCHES`].
    #[inline]
    fn is_registered(&self) -> bool {
        self.registered.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Consumes and returns whether a reclaimed `PcoScratchPool` must be
    /// detached from the owning scratch's `ExecutionCtx`.
    #[inline]
    fn take_pco_detach_pending(&self) -> bool {
        self.pco_detach_pending
            .load(std::sync::atomic::Ordering::Acquire)
            && self
                .pco_detach_pending
                .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Immediately frees parked recycler buffers and PCO codec workspaces,
    /// releases all optional pool reservations, and marks `PcoScratchPool` for
    /// session detachment.
    fn reclaim(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.recycler.set_max_retained_bytes(0);
        if let Some(pco_pool) = state.pco_pool.take() {
            pco_pool.clear();
            self.pco_detach_pending
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let optional_bytes = state
            .recycler_reserved_bytes
            .saturating_add(state.pco_pool_reserved_bytes);
        state.recycler_reserved_bytes = 0;
        state.pco_pool_reserved_bytes = 0;
        self.reserved_bytes
            .store(0, std::sync::atomic::Ordering::Release);
        if let Some(res) = state.reservation.as_mut()
            && optional_bytes > 0
        {
            res.shrink(optional_bytes.min(res.size()));
        }
    }

    /// Opportunistically admits `desired_recycler` plus
    /// [`PCO_SCRATCH_POOL_RETAINED_BYTES`] against `pool`, returning any newly
    /// created `PcoScratchPool` to attach to `ExecutionCtx`.
    ///
    /// Registers `self` in [`POOL_OPTIONAL_SCRATCHES`] BEFORE reserving optional
    /// bytes against `pool` so concurrent or subsequent mandatory decodes on any
    /// entry sharing `pool` can always reclaim this credit; refuses optional
    /// retention if the bounded registry is full.
    fn try_grow(
        self: &Arc<Self>,
        pool: Option<&Arc<dyn MemoryPool>>,
        desired_recycler: usize,
    ) -> Option<vortex::encodings::pco::PcoScratchPool> {
        let mut newly_registered = false;
        if let Some(p) = pool
            && !self.is_registered()
        {
            if !register_pool_optional_scratch(p, self) {
                return None;
            }
            self.registered
                .store(true, std::sync::atomic::Ordering::Release);
            newly_registered = true;
        }
        let (new_pco, active) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target_recycler = state.recycler_reserved_bytes.max(desired_recycler);
            let target_pco = PCO_SCRATCH_POOL_RETAINED_BYTES;
            if target_recycler == state.recycler_reserved_bytes && state.pco_pool.is_some() {
                return None;
            }
            let grow_by = target_recycler
                .saturating_sub(state.recycler_reserved_bytes)
                .saturating_add(target_pco.saturating_sub(state.pco_pool_reserved_bytes));
            let admitted = match pool {
                Some(p) => {
                    let res = state.reservation.get_or_insert_with(|| {
                        MemoryConsumer::new("bifrost-vortex-front-coded-resolve-optional")
                            .register(p)
                    });
                    grow_by == 0 || res.try_grow(grow_by).is_ok()
                }
                None => true,
            };
            if admitted {
                state.recycler_reserved_bytes = target_recycler;
                state.recycler.set_max_retained_bytes(target_recycler);
                state.pco_pool_reserved_bytes = target_pco;
                self.reserved_bytes.store(
                    target_recycler.saturating_add(target_pco),
                    std::sync::atomic::Ordering::Release,
                );
                let new_pco = state.pco_pool.is_none().then(|| {
                    let pco_pool = vortex::encodings::pco::PcoScratchPool::new();
                    state.pco_pool = Some(pco_pool.clone());
                    self.pco_detach_pending
                        .store(false, std::sync::atomic::Ordering::Release);
                    pco_pool
                });
                (new_pco, true)
            } else {
                (
                    None,
                    state.recycler_reserved_bytes > 0 || state.pco_pool.is_some(),
                )
            }
        };
        if newly_registered && !active {
            unregister_pool_optional_scratch(self);
            self.registered
                .store(false, std::sync::atomic::Ordering::Release);
        }
        new_pco
    }
}

/// Caller-owned reusable scratch buffer, Vortex execution context, and
/// governed query memory reservations for repeated deferred front-coded
/// dictionary entry resolution.
pub(crate) struct FrontCodedResolveScratch {
    /// Reusable decoded entry byte buffer retained at high-water capacity.
    output: Vec<u8>,
    /// Forked Vortex execution context backed by [`Self::recycler`] (and an
    /// admitted `PcoScratchPool` only while charged in [`Self::optional`]).
    exec: vortex::array::ExecutionCtx,
    /// Execution-local recycling allocator for transient `OnPair`/`Pco` buffers.
    recycler: vortex::array::memory::RecyclingBufferAllocator,
    /// Reclaimable optional retention controller; declared after `exec` and
    /// `recycler` so pooled buffers drop before releasing optional pool bytes.
    optional: Arc<OptionalScratchRetention>,
    /// Query memory pool for lazy optional retention registration.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Mandatory query memory reservation governing `output` and transient
    /// decode peak; declared last so `output` drops before releasing the pool.
    reservation: Option<MemoryReservation>,
    /// Test-only marker set after this scratch completes its first valid miss.
    #[cfg(test)]
    resolved_any_miss: bool,
    /// Optional fixture-owned metrics collector bound by the owning
    /// [`CachedFrontCodedFingerprintsEntry`].
    #[cfg(test)]
    metrics: Option<Arc<FrontCodedResolveMetricsCollector>>,
}

impl Drop for FrontCodedResolveScratch {
    fn drop(&mut self) {
        if self.optional.is_registered() {
            unregister_pool_optional_scratch(&self.optional);
        }
    }
}

impl FrontCodedResolveScratch {
    /// Constructs a reusable scratch bound to `entry`'s query execution
    /// memory pool.
    #[must_use]
    pub(crate) fn for_entry(entry: &CachedFrontCodedFingerprintsEntry) -> Self {
        let scratch = Self::new(entry.pool());
        #[cfg(test)]
        let scratch = scratch.with_metrics(&entry.resolve_metrics);
        scratch
    }

    /// Builds a forked Vortex execution context backed by `recycler` and an
    /// optional admitted [`vortex::encodings::pco::PcoScratchPool`].
    fn build_exec(
        recycler: &vortex::array::memory::RecyclingBufferAllocator,
        pco_pool: Option<vortex::encodings::pco::PcoScratchPool>,
    ) -> vortex::array::ExecutionCtx {
        use vortex::array::VortexSessionExecute as _;

        let session = ORACLE_VORTEX_SESSION
            .fork()
            .with_allocator(recycler.as_allocator_ref());
        match pco_pool {
            Some(pool) => session.with_some(pool).create_execution_ctx(),
            None => session.create_execution_ctx(),
        }
    }

    /// Constructs one reusable front-coded resolution scratch bound to `pool`,
    /// without pre-attaching `PcoScratchPool` until optional retention is
    /// admitted.
    #[must_use]
    pub(crate) fn new(pool: Option<&Arc<dyn MemoryPool>>) -> Self {
        let recycler = vortex::array::memory::RecyclingBufferAllocator::new(0);
        let exec = Self::build_exec(&recycler, None);
        let optional = Arc::new(OptionalScratchRetention::new(recycler.clone()));
        Self {
            output: Vec::new(),
            exec,
            recycler,
            optional,
            pool: pool.map(Arc::clone),
            reservation: pool.map(|p| {
                MemoryConsumer::new("bifrost-vortex-front-coded-lazy-resolve").register(p)
            }),
            #[cfg(test)]
            resolved_any_miss: false,
            #[cfg(test)]
            metrics: None,
        }
    }

    /// Attaches a fixture-owned [`FrontCodedResolveMetricsCollector`] and
    /// records this scratch construction.
    #[cfg(test)]
    #[must_use]
    fn with_metrics(mut self, collector: &Arc<FrontCodedResolveMetricsCollector>) -> Self {
        let pooled = self.pool.is_some();
        collector.update(|m| {
            m.scratch_constructions = m.scratch_constructions.saturating_add(1);
            if pooled {
                m.consumer_registrations = m.consumer_registrations.saturating_add(1);
            }
        });
        self.metrics = Some(Arc::clone(collector));
        self
    }

    /// Detaches any reclaimed `PcoScratchPool` from [`Self::exec`].
    #[inline]
    fn detach_pco_pool_if_reclaimed(&mut self) {
        if self.optional.take_pco_detach_pending() {
            self.exec = Self::build_exec(&self.recycler, None);
        }
    }

    /// Settles [`Self::reservation`] down to [`Self::output`]'s exact capacity.
    #[inline]
    fn settle_mandatory_reservation(&mut self) {
        let live = self.output.capacity();
        if let Some(res) = self.reservation.as_mut()
            && res.size() > live
        {
            res.shrink(res.size() - live);
        }
    }

    /// Admits `peak_bytes` of mandatory scratch capacity in `reservation`,
    /// reclaiming optional retention (self, every active or idle scratch
    /// registered against `pool`, and unborrowed memo entries on `entry`)
    /// before returning OOM.
    fn admit_mandatory_reservation(
        reservation: Option<&mut MemoryReservation>,
        pool: Option<&Arc<dyn MemoryPool>>,
        optional: &OptionalScratchRetention,
        entry: &CachedFrontCodedFingerprintsEntry,
        peak_bytes: usize,
    ) -> Result<(), DataFusionError> {
        let Some(res) = reservation else {
            return Ok(());
        };
        if peak_bytes <= res.size() || res.try_grow(peak_bytes - res.size()).is_ok() {
            return Ok(());
        }
        optional.reclaim();
        if let Some(p) = pool {
            reclaim_pool_optional_scratches(p);
        }
        entry.reclaim_optional_memory();
        if peak_bytes > res.size() {
            res.try_grow(peak_bytes - res.size())?;
        }
        Ok(())
    }

    /// Expands optional recycler retention and attaches a charged session-local
    /// `PcoScratchPool` after consumer completion when the pool admits both.
    fn grow_optional_retention_if_admitted(&mut self, before_req: u64) {
        let delta_req = usize::try_from(
            self.recycler
                .stats()
                .requested_bytes
                .saturating_sub(before_req),
        )
        .unwrap_or(0);
        if delta_req == 0 {
            return;
        }
        let desired_recycler = delta_req.checked_next_power_of_two().unwrap_or(delta_req);
        if let Some(pco_pool) = self.optional.try_grow(self.pool.as_ref(), desired_recycler) {
            self.exec = Self::build_exec(&self.recycler, Some(pco_pool));
            self.detach_pco_pool_if_reclaimed();
        }
    }

    /// Records test-only metrics for a restart-block memo hit.
    #[cfg(test)]
    fn record_memo_hit_metrics(
        &self,
        entry: &CachedFrontCodedFingerprintsEntry,
        memo_stats: crate::fused::test_support::AllocStats,
    ) {
        entry.record_resolve_block_call();
        crate::storage::dictionary::diagnostics::record_restart_block_resolution();
        let collector = self.metrics.as_deref().unwrap_or(&entry.resolve_metrics);
        collector.update(|m| {
            m.memo_hits = m.memo_hits.saturating_add(1);
            m.memo_hit_alloc_calls = m
                .memo_hit_alloc_calls
                .saturating_add(memo_stats.total_calls());
            m.memo_hit_realloc_calls = m
                .memo_hit_realloc_calls
                .saturating_add(memo_stats.realloc_calls);
            m.memo_hit_allocated_bytes = m.memo_hit_allocated_bytes.saturating_add(
                memo_stats
                    .allocated_bytes
                    .saturating_add(memo_stats.reallocated_bytes),
            );
        });
    }

    /// Records test-only metrics for a restart-block memo miss.
    #[cfg(test)]
    fn record_miss_metrics(
        &mut self,
        entry: &CachedFrontCodedFingerprintsEntry,
        before_cap: usize,
        miss_stats: crate::fused::test_support::AllocStats,
    ) {
        let grew = self.allocated_bytes() > before_cap;
        let is_warm = self.resolved_any_miss;
        self.resolved_any_miss = true;
        let collector = self.metrics.as_deref().unwrap_or(&entry.resolve_metrics);
        collector.update(|m| {
            m.valid_misses = m.valid_misses.saturating_add(1);
            if grew {
                m.scratch_growths = m.scratch_growths.saturating_add(1);
            }
            if is_warm {
                m.warm_resolution_alloc_calls = m
                    .warm_resolution_alloc_calls
                    .saturating_add(miss_stats.total_calls());
                m.warm_resolution_realloc_calls = m
                    .warm_resolution_realloc_calls
                    .saturating_add(miss_stats.realloc_calls);
                m.warm_resolution_allocated_bytes =
                    m.warm_resolution_allocated_bytes.saturating_add(
                        miss_stats
                            .allocated_bytes
                            .saturating_add(miss_stats.reallocated_bytes),
                    );
            }
        });
    }

    /// Resolves `code` from `entry` into this reusable scratch (or borrows a
    /// cached restart block on memo hit) and invokes `f` with the resolved
    /// `Option<&[u8]>`.
    ///
    /// Optional recycler and `PcoScratchPool` retention is never reserved
    /// before `f` completes, and any held optional retention is reclaimable by
    /// nested or sibling mandatory decodes before returning OOM.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses mandatory scratch admission even after reclaiming optional
    /// retention, or [`DataFusionError::External`] if decoding fails.
    pub(crate) fn with_entry<R>(
        &mut self,
        entry: &CachedFrontCodedFingerprintsEntry,
        code: u32,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let Some(target_idx) = usize::try_from(code).ok().filter(|_| entry.resolvable(code)) else {
            let result = f(None);
            self.detach_pco_pool_if_reclaimed();
            return Ok(result);
        };
        let block_idx_usize = target_idx / FRONT_CODE_BLOCK_SIZE;
        let offset_in_block = target_idx - block_idx_usize * FRONT_CODE_BLOCK_SIZE;
        if let Ok(block_idx) = u32::try_from(block_idx_usize) {
            #[cfg(test)]
            let (cached_block, memo_stats) =
                crate::fused::test_support::count_thread_allocation_stats(|| {
                    entry.memoized_block(block_idx)
                });
            #[cfg(not(test))]
            let cached_block = entry.memoized_block(block_idx);
            if let Some(block) = cached_block {
                #[cfg(test)]
                self.record_memo_hit_metrics(entry, memo_stats);
                let result = f(block.entry(offset_in_block));
                self.detach_pco_pool_if_reclaimed();
                return Ok(result);
            }
        }

        self.detach_pco_pool_if_reclaimed();
        let before_cap = self.allocated_bytes();
        let before_req = self.recycler.stats().requested_bytes;
        let optional = &self.optional;
        let pool = self.pool.as_ref();
        let mut admit_err: Option<DataFusionError> = None;
        let mut admit = |peak_bytes: usize| -> VortexResult<()> {
            if let Err(err) = Self::admit_mandatory_reservation(
                self.reservation.as_mut(),
                pool,
                optional,
                entry,
                peak_bytes,
            ) {
                admit_err = Some(err);
                return Err(vortex::error::vortex_err!(
                    "query memory pool exhausted growing lazy front-coded resolve scratch"
                ));
            }
            Ok(())
        };

        #[cfg(test)]
        let (resolved, miss_stats) =
            crate::fused::test_support::count_thread_allocation_stats(|| {
                entry.resolve_entry_bytes_into(code, &mut self.output, &mut self.exec, &mut admit)
            });
        #[cfg(not(test))]
        let resolved =
            entry.resolve_entry_bytes_into(code, &mut self.output, &mut self.exec, &mut admit);

        self.detach_pco_pool_if_reclaimed();
        self.settle_mandatory_reservation();
        if let Some(err) = admit_err {
            return Err(err);
        }
        let valid = resolved.map_err(|err| DataFusionError::External(Box::new(err)))?;
        #[cfg(test)]
        self.record_miss_metrics(entry, before_cap, miss_stats);
        let _ = before_cap;
        let result = f(valid.then_some(self.output.as_slice()));
        self.detach_pco_pool_if_reclaimed();
        if valid {
            self.grow_optional_retention_if_admitted(before_req);
        }
        Ok(result)
    }

    /// Returns the retained byte capacity of the reusable output buffer.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.output.capacity()
    }

    /// Returns `true` when this scratch's execution session currently attaches
    /// a `PcoScratchPool`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn has_pco_scratch_pool(&self) -> bool {
        use vortex::session::SessionExt as _;
        self.exec
            .session()
            .get_opt::<vortex::encodings::pco::PcoScratchPool>()
            .is_some()
    }

    /// Returns bytes currently reserved for optional retention on this scratch.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn optional_reserved_bytes(&self) -> usize {
        self.optional.reserved_bytes()
    }

    /// Returns `(retained_bytes, requested_bytes)` from [`Self::recycler`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn recycler_bytes(&self) -> (usize, usize) {
        let s = self.recycler.stats();
        (
            s.retained_bytes,
            usize::try_from(s.requested_bytes).unwrap_or(0),
        )
    }
}

/// Maximum number of entries tracked in [`FrontCodedDictCache::fingerprints_cache`]
/// before dead/oldest entries are pruned.
const MAX_FINGERPRINT_CACHE_ENTRIES: usize = 4_096;

/// Borrows `values` directly when already flat, or stages a compressed leaf
/// into a `VarBinViewArray` after pre-admitting staging memory against
/// `attempt`.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` on memory-pool refusal or execution
/// failure.
fn stage_front_coded_fingerprint_source(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<(FrontCodedEncodedSource, Option<MemoryReservation>), FrontCodedDecodeErr> {
    use vortex::array::arrays::VarBinViewArray;

    if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
        return Ok((borrowed, None));
    }
    let n = values.len();
    let staging_est = usize::try_from(values.nbytes())
        .unwrap_or(0)
        .max(n.saturating_mul(std::mem::size_of::<u128>()));
    let staging_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fp-staging",
        staging_est,
        "staging compressed front-coded dictionary for fingerprints",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;
    immutable_file_cache.record_staged_varbinview_copy();
    let vbv = values
        .clone()
        .execute::<VarBinViewArray>(exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    Ok((FrontCodedEncodedSource::VarBinView { vbv }, staging_res))
}

/// Grows `rolling_buf` to accommodate `needed_len` while admitting full
/// `old + next` reallocation overlap against `table_res` before allocating.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` if the query memory pool or allocator
/// refuses the growth.
fn grow_fingerprint_rolling_buf(
    rolling_buf: &mut Vec<u8>,
    reserved_rolling_cap: &mut usize,
    needed_len: usize,
    table_res: &mut Option<MemoryReservation>,
) -> Result<(), FrontCodedDecodeErr> {
    if needed_len <= *reserved_rolling_cap {
        return Ok(());
    }
    let next_cap = needed_len.next_power_of_two();
    if let Some(res) = table_res.as_mut() {
        res.try_grow(next_cap).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted growing fingerprint rolling scratch: {err}"
            ))
        })?;
    }
    if rolling_buf
        .try_reserve_exact(next_cap.saturating_sub(rolling_buf.len()))
        .is_err()
    {
        if let Some(res) = table_res.as_mut() {
            res.shrink(next_cap.min(res.size()));
        }
        return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
            "allocator refused growing fingerprint rolling scratch"
        )));
    }
    let old_cap = *reserved_rolling_cap;
    *reserved_rolling_cap = rolling_buf.capacity();
    if let Some(res) = table_res.as_mut() {
        res.shrink(old_cap.min(res.size()));
        let extra = reserved_rolling_cap.saturating_sub(next_cap);
        if extra > 0 {
            res.try_grow(extra).map_err(|err| {
                FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "query memory pool exhausted reconciling fingerprint rolling scratch: {err}"
                ))
            })?;
        }
    }
    Ok(())
}

/// Records an empty-string dictionary code `code_u32`, pre-admitting
/// reallocation overlap when duplicate empty entries grow `extra_empty_codes`.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` if the query memory pool or allocator
/// refuses backing growth.
fn record_fingerprint_empty_code(
    code_u32: u32,
    empty_code: &mut Option<u32>,
    extra_empty_codes: &mut Vec<u32>,
    table_res: &mut Option<MemoryReservation>,
) -> Result<(), FrontCodedDecodeErr> {
    if empty_code.is_none() {
        *empty_code = Some(code_u32);
        return Ok(());
    }
    if extra_empty_codes.len() == extra_empty_codes.capacity() {
        let old_cap_bytes = extra_empty_codes
            .capacity()
            .saturating_mul(std::mem::size_of::<u32>());
        let next_cap = extra_empty_codes.capacity().saturating_mul(2).max(4);
        let next_cap_bytes = next_cap.saturating_mul(std::mem::size_of::<u32>());
        if let Some(res) = table_res.as_mut() {
            res.try_grow(next_cap_bytes).map_err(|err| {
                FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "query memory pool exhausted growing duplicate empty-code list: {err}"
                ))
            })?;
        }
        if extra_empty_codes
            .try_reserve_exact(next_cap.saturating_sub(extra_empty_codes.len()))
            .is_err()
        {
            if let Some(res) = table_res.as_mut() {
                res.shrink(next_cap_bytes.min(res.size()));
            }
            return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "allocator refused growing duplicate empty-code list"
            )));
        }
        if let Some(res) = table_res.as_mut() {
            res.shrink(old_cap_bytes.min(res.size()));
        }
    }
    extra_empty_codes.push(code_u32);
    Ok(())
}

/// Finalizes duplicate empty-string codes into `Option<Arc<[u32]>>` and
/// reconciles `table_res` to exact retained bytes after releasing rolling scratch.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` if the query memory pool refuses the
/// transient conversion peak or final retained metadata reservation.
fn finalize_fingerprint_table_reservation(
    extra_empty_codes: Vec<u32>,
    retained_bytes: usize,
    table_res: &mut Option<MemoryReservation>,
) -> Result<Option<Arc<[u32]>>, FrontCodedDecodeErr> {
    let extra_empty_bytes = extra_empty_codes
        .len()
        .saturating_mul(std::mem::size_of::<u32>());
    if extra_empty_bytes > 0
        && let Some(res) = table_res.as_mut()
    {
        res.try_grow(extra_empty_bytes).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted finalizing duplicate empty-code metadata: {err}"
            ))
        })?;
    }
    let extra_empty_arc = (!extra_empty_codes.is_empty())
        .then(|| Arc::<[u32]>::from(extra_empty_codes.into_boxed_slice()));
    let final_retained_bytes = retained_bytes.saturating_add(extra_empty_bytes);
    if let Some(res) = table_res.as_mut() {
        if res.size() > final_retained_bytes {
            res.shrink(res.size() - final_retained_bytes);
        } else if final_retained_bytes > res.size() {
            res.try_grow(final_retained_bytes - res.size())
                .map_err(|err| {
                    FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                        "query memory pool exhausted reserving duplicate empty-code metadata: {err}"
                    ))
                })?;
        }
    }
    Ok(extra_empty_arc)
}

/// Output buffers produced by [`stream_front_coded_fingerprints_and_lengths`].
struct StreamedFrontCodedMeta {
    /// Per-code 128-bit fingerprints.
    fingerprints: Vec<[u64; 2]>,
    /// Optional freshly computed per-code decoded byte lengths (`0` for NULLs).
    byte_lengths: Vec<u32>,
    /// First valid empty-string code, if present.
    empty_code: Option<u32>,
    /// Additional valid empty-string codes when duplicates exist.
    extra_empty_codes: Vec<u32>,
    /// `true` iff the complete dictionary has no `NULL`s and strictly increasing
    /// byte order across every entry including restart boundaries.
    strictly_byte_sorted: bool,
}

/// Streams front-coded entries from `source` in a single `O(max_entry_len)`
/// rolling-buffer pass to compute 128-bit fingerprints, empty-string codes,
/// and (when `collect_lengths` is `true`) exact checked per-code byte lengths.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any decoded length
/// overflows `u32`, or `FrontCodedDecodeErr::Vortex` on corrupt stream data or
/// memory-pool exhaustion.
fn stream_front_coded_fingerprints_and_lengths(
    source: &FrontCodedEncodedSource,
    mask: &vortex::mask::Mask,
    n: usize,
    collect_lengths: bool,
    table_res: &mut Option<MemoryReservation>,
) -> Result<StreamedFrontCodedMeta, FrontCodedDecodeErr> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let all_valid = mask.all_true();
    let mut strictly_byte_sorted = all_valid;
    let fp_keys = crate::storage::dictionary::key::FingerprintKeys::process();
    let mut fingerprints = Vec::with_capacity(n);
    let mut byte_lengths = if collect_lengths {
        Vec::with_capacity(n)
    } else {
        Vec::new()
    };
    let mut rolling_buf: Vec<u8> = Vec::with_capacity(128);
    let mut reserved_rolling_cap = rolling_buf.capacity();
    let mut empty_code: Option<u32> = None;
    let mut extra_empty_codes: Vec<u32> = Vec::new();

    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            rolling_buf.clear();
            fingerprints.push([0_u64, 0_u64]);
            if collect_lengths {
                byte_lengths.push(0_u32);
            }
            continue;
        }
        let encoded = source.encoded_slice(idx).ok_or_else(|| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "corrupt front-coded dictionary entry at index {idx}"
            ))
        })?;
        let (shared, suffix) = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            (0_usize, encoded)
        } else {
            parse_front_coded_prefix(encoded, idx, rolling_buf.len())
                .map_err(FrontCodedDecodeErr::Vortex)?
        };
        if idx > 0 && strictly_byte_sorted {
            strictly_byte_sorted = front_coded_follows(&rolling_buf, shared, suffix);
        }
        let needed_len = shared
            .checked_add(suffix.len())
            .ok_or(FrontCodedDecodeErr::FallbackToDefault)?;
        let len_u32 =
            u32::try_from(needed_len).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?;
        grow_fingerprint_rolling_buf(
            &mut rolling_buf,
            &mut reserved_rolling_cap,
            needed_len,
            table_res,
        )?;
        rolling_buf.truncate(shared);
        rolling_buf.extend_from_slice(suffix);
        if rolling_buf.is_empty()
            && let Ok(code_u32) = u32::try_from(idx)
        {
            record_fingerprint_empty_code(
                code_u32,
                &mut empty_code,
                &mut extra_empty_codes,
                table_res,
            )?;
        }
        if collect_lengths {
            byte_lengths.push(len_u32);
        }
        fingerprints.push(fp_keys.fingerprint(&rolling_buf));
    }
    Ok(StreamedFrontCodedMeta {
        fingerprints,
        byte_lengths,
        empty_code,
        extra_empty_codes,
        strictly_byte_sorted,
    })
}

/// Builds a governed [`CachedFrontCodedFingerprintsEntry`] directly from
/// front-coded dictionary `values` in a single pass using an `O(max_entry_len)`
/// rolling prefix buffer without expanding full string payloads into a
/// [`FlatDict`] or allocating dummy `VarBinView` views.
///
/// Pre-admits exact table storage (`n * 16` bytes plus optional validity
/// bitmask), cache map slot overhead, and rolling buffer growth against
/// `attempt`'s [`MemoryPool`] BEFORE allocating, charges the per-code
/// [`ChargedByteLengths`] owner independently (including conversion overlap via
/// [`ChargedByteLengths::from_vec_with_peak`], or sharing
/// `existing_byte_lengths` when already available), and retains both
/// reservations until their final borrowers drop.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any decoded length
/// overflows `u32`, or `FrontCodedDecodeErr::Vortex` on memory-pool refusal,
/// decompression failure, or corrupt front-coded stream data.
fn build_front_coded_fingerprints_direct(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
    immutable_file_cache: &ImmutableFileCache,
    existing_byte_lengths: Option<Arc<ChargedByteLengths>>,
) -> Result<CachedFrontCodedFingerprintsEntry, FrontCodedDecodeErr> {
    let n = values.len();
    let (source, _staging_res) =
        stage_front_coded_fingerprint_source(values, exec_ctx, attempt, immutable_file_cache)?;

    let mask = source
        .validity_mask(exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    let all_valid = mask.all_true();
    let map_slot_bytes =
        std::mem::size_of::<(FlatDictKey, Weak<CachedFrontCodedFingerprintsEntry>)>();
    let retained_bytes = std::mem::size_of::<CachedFrontCodedFingerprintsEntry>()
        .saturating_add(n.saturating_mul(std::mem::size_of::<[u64; 2]>()))
        .saturating_add(if all_valid { 0 } else { n.div_ceil(8) })
        .saturating_add(map_slot_bytes);
    let mut table_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fingerprints",
        retained_bytes.saturating_add(128),
        "building front-coded dictionary fingerprint table",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;

    let shared_lengths = existing_byte_lengths.filter(|lens| lens.len() == n);
    let lengths_res = if shared_lengths.is_some() {
        None
    } else {
        reserve_execution_before_alloc(
            attempt,
            "bifrost-vortex-front-coded-fp-lengths",
            n.saturating_mul(std::mem::size_of::<u32>()),
            "building front-coded dictionary byte lengths",
        )
        .map_err(FrontCodedDecodeErr::Vortex)?
    };

    let streamed = stream_front_coded_fingerprints_and_lengths(
        &source,
        &mask,
        n,
        shared_lengths.is_none(),
        &mut table_res,
    )?;
    drop(source);

    let byte_lengths = match shared_lengths {
        Some(existing) => existing,
        None => ChargedByteLengths::from_vec_with_peak(streamed.byte_lengths, lengths_res)
            .map_err(FrontCodedDecodeErr::Vortex)?,
    };
    let extra_empty_arc = finalize_fingerprint_table_reservation(
        streamed.extra_empty_codes,
        retained_bytes,
        &mut table_res,
    )?;

    immutable_file_cache.record_fingerprint_only_build();
    Ok(CachedFrontCodedFingerprintsEntry::built(
        DictFingerprintTable {
            fingerprints: streamed.fingerprints.into_boxed_slice(),
            validity: (!all_valid).then(|| mask.to_bit_buffer()),
        },
        byte_lengths,
        values.clone(),
        (streamed.empty_code, extra_empty_arc),
        streamed.strictly_byte_sorted,
        attempt.memory_pool(),
        table_res,
    ))
}

#[cfg(test)]
mod fingerprint_strict_order_tests {
    use super::*;
    use crate::storage::dictionary::cache::CachedFrontCodedFingerprintsEntry;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    /// Encodes `entries` via the shared [`deferred_front_coded_fixture`]
    /// test helper so no duplicate front-coded encoder lives here.
    fn encode_fc_values(entries: &[Option<&str>]) -> vortex::array::ArrayRef {
        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(16 << 20));
        let (_session, mut raws) =
            deferred_front_coded_fixture(&[(entries, "fp_strict_order.vortex")], &pool)
                .expect("fixture");
        raws.pop().expect("single dict")
    }

    /// Runs [`build_front_coded_fingerprints_direct`] over `values` using an
    /// isolated session and 16 MiB execution pool.
    fn build_entry(
        values: &vortex::array::ArrayRef,
        file_cache: &ImmutableFileCache,
    ) -> Result<CachedFrontCodedFingerprintsEntry, FrontCodedDecodeErr> {
        let session = oracle_vortex_session();
        let mut exec_ctx = session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(16 << 20));
        let attempt = VortexAttemptContext::new();
        attempt.bind(None, Some(pool));
        build_front_coded_fingerprints_direct(values, &mut exec_ctx, &attempt, file_cache, None)
    }

    /// Builds a fingerprint entry over `values` and panics on any decode error.
    fn must_build(
        values: &vortex::array::ArrayRef,
        file_cache: &ImmutableFileCache,
    ) -> CachedFrontCodedFingerprintsEntry {
        match build_entry(values, file_cache) {
            Ok(entry) => entry,
            Err(FrontCodedDecodeErr::Vortex(err)) => panic!("unexpected vortex error: {err}"),
            Err(FrontCodedDecodeErr::FallbackToDefault) => panic!("unexpected fallback"),
        }
    }

    /// Verifies a strictly sorted dictionary spanning 3 restart blocks proves
    /// `is_strictly_byte_sorted() == true`, including across `insert_governed`
    /// -> `from_resident` cross-query promotion.
    #[test]
    fn front_coded_fp_strictly_sorted_across_three_restart_blocks() {
        let strs: Vec<String> = (0..96)
            .map(|i| format!("https://host-{i:03}.example/path/{i:03}"))
            .collect();
        let opts: Vec<Option<&str>> = strs.iter().map(|s| Some(s.as_str())).collect();
        let arr = encode_fc_values(&opts);
        let file_cache = ImmutableFileCache::new(64 << 20, None);
        let built = must_build(&arr, &file_cache);
        assert!(built.is_strictly_byte_sorted());

        let oracle = crate::resources::OracleResources::for_test();
        let meta = oracle.metadata();
        let key = FlatDictKey {
            tenant_id: wyrd_spec::DataTenantId::new_v7(),
            object: crate::storage::file_cache::ObjectIdentity::from_path("t/sorted.vortex", None),
            col_id: 1,
            dict_slice_id: 1,
        };
        let store = file_cache.front_coded_fingerprints();
        let epoch = store.admission_epoch();
        let resident = store
            .insert_governed(key, &built, &meta, epoch)
            .expect("governed insert");
        let warm = CachedFrontCodedFingerprintsEntry::from_resident(resident, None);
        assert!(warm.is_strictly_byte_sorted());
    }

    /// Verifies duplicates and inversions right at restart boundaries clear
    /// `is_strictly_byte_sorted()`.
    #[test]
    fn front_coded_fp_restart_boundary_duplicate_and_inversion_are_unsorted() {
        let base: Vec<String> = (0..96).map(|i| format!("https://h{i:03}.example/p")).collect();
        let file_cache = ImmutableFileCache::new(64 << 20, None);

        let mut dup = base.clone();
        dup[FRONT_CODE_BLOCK_SIZE] = dup[FRONT_CODE_BLOCK_SIZE - 1].clone();
        let dup_opts: Vec<Option<&str>> = dup.iter().map(|s| Some(s.as_str())).collect();
        assert!(!must_build(&encode_fc_values(&dup_opts), &file_cache).is_strictly_byte_sorted());

        let mut inv = base;
        inv.swap(FRONT_CODE_BLOCK_SIZE - 1, FRONT_CODE_BLOCK_SIZE);
        let inv_opts: Vec<Option<&str>> = inv.iter().map(|s| Some(s.as_str())).collect();
        assert!(!must_build(&encode_fc_values(&inv_opts), &file_cache).is_strictly_byte_sorted());
    }

    /// Verifies empty, singleton, prefix-related, duplicate-empty, and NULL
    /// dictionary edge cases for `is_strictly_byte_sorted()`.
    #[test]
    fn front_coded_fp_empty_prefix_and_null_cases() {
        let file_cache = ImmutableFileCache::new(64 << 20, None);
        let cases: [(&[Option<&str>], bool); 7] = [
            (&[], true),
            (&[Some("only")], true),
            (&[None], false),
            (&[Some(""), Some("a"), Some("ab"), Some("abc")], true),
            (&[Some(""), Some(""), Some("a")], false),
            (&[Some("abc"), Some("ab")], false),
            (&[Some("a"), None, Some("b")], false),
        ];
        for (idx, (entries, want)) in cases.into_iter().enumerate() {
            let built = must_build(&encode_fc_values(entries), &file_cache);
            assert_eq!(built.is_strictly_byte_sorted(), want, "case {idx}");
        }
        let synth = CachedFrontCodedFingerprintsEntry::new_for_test(
            DictFingerprintTable { fingerprints: vec![[1, 2]].into_boxed_slice(), validity: None },
            encode_fc_values(&[Some("a")]),
        );
        assert!(!synth.is_strictly_byte_sorted());
    }

    /// Verifies corrupt prefix lengths propagate as `Err(Vortex(_))` instead
    /// of being coerced to an unsorted dictionary.
    #[test]
    fn front_coded_fp_corrupt_prefix_errors_instead_of_unsorted() {
        let rows: [&[u8]; 2] = [b"ab", &[5_u8, b'z']];
        let arr = VarBinViewArray::from_iter_bin(rows).into_array();
        let file_cache = ImmutableFileCache::new(64 << 20, None);
        assert!(matches!(build_entry(&arr, &file_cache), Err(FrontCodedDecodeErr::Vortex(_))));
    }
}
