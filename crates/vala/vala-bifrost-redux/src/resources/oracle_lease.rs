/// Shared, pool-governed cross-query depot of parked Vortex decode buffers.
///
/// Owned by [`BifrostResourceGovernor`] and shared across all hot, staged, and
/// distributed scans on the same resource root (both Oracle and Scribe-only
/// pods) so consecutive queries reuse warm decode buffers with zero backing
/// allocations and zero global governor mutex on warm `allocate()` /
/// `deallocate()` calls. Starts suspended at `0` bytes; activates lazily on
/// scan attach by reserving its budget-derived capacity (`managed_memory_bytes / 32`)
/// in both [`ResourceState`] and the process memory ledger, and atomically
/// suspends (`set_max_retained_bytes(0)`) and releases 100% of its reservation
/// under memory pressure, explicit [`Self::trim`] / [`Self::clear`], or owner
/// drop.
#[derive(Debug, Clone)]
pub struct DecodeBufferDepot {
    /// Shared depot state dropped when the owning governor and all handles drop.
    inner: Arc<DecodeBufferDepotInner>,
}

impl DecodeBufferDepot {
    /// Creates a new suspended [`DecodeBufferDepot`] with configured budget
    /// `configured_budget_bytes` governed by `governor`.
    #[must_use]
    fn new(configured_budget_bytes: usize, governor: Weak<ResourceGovernorInner>) -> Self {
        Self {
            inner: Arc::new(DecodeBufferDepotInner {
                recycler: vortex::array::memory::RecyclingBufferAllocator::new(0),
                configured_budget_bytes,
                governor,
                retired: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// Activates this depot if suspended by reserving its configured capacity
    /// in both [`ResourceState`] and the process memory ledger and raising the
    /// underlying recycler's `max_retained_bytes` to that capacity.
    ///
    /// Fast-paths via a single atomic load once active; if memory is already
    /// tight or the depot is retired, leaves it suspended at `0` bytes without
    /// failing the scan.
    pub fn activate(&self) {
        if let Some(gov) = self.inner.governor.upgrade() {
            BifrostResourceGovernor { inner: gov }.activate_decode_depot();
        }
    }

    /// Wraps this depot's recycling allocator directly in a
    /// [`vortex::array::memory::BufferAllocatorRef`] for forked scan session
    /// injection with zero global mutex on warm allocations or deallocations.
    #[must_use]
    pub fn as_allocator_ref(&self) -> vortex::array::memory::BufferAllocatorRef {
        self.inner.recycler.as_allocator_ref()
    }

    /// Returns the budget-derived maximum retained backing bytes configured
    /// for this depot (`managed_memory_bytes / 32`).
    #[must_use]
    pub fn max_retained_bytes(&self) -> usize {
        self.inner.configured_budget_bytes
    }

    /// Returns the live parked backing bytes currently retained by this depot
    /// via a single atomic load.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.inner.recycler.stats().retained_bytes
    }

    /// Returns a point-in-time snapshot of allocation, reuse, and retention
    /// counters for this depot.
    #[must_use]
    pub fn stats(&self) -> vortex::array::memory::RecyclingBufferAllocatorStats {
        self.inner.recycler.stats()
    }

    /// Resets monotonic allocation/hit/miss counters while preserving retained
    /// buffers (test-only helper).
    #[cfg(any(test, feature = "test-support"))]
    pub fn reset_stats(&self) {
        self.inner.recycler.reset_stats();
    }

    /// Adjusts the underlying recycler's retained-byte limit under `test-support`
    /// to exercise memory-pressure shrinking without releasing live borrowers.
    #[cfg(feature = "test-support")]
    pub fn set_max_retained_bytes_for_test(&self, max_bytes: usize) {
        self.inner.recycler.set_max_retained_bytes(max_bytes);
    }

    /// Returns the exact governed capacity currently reserved by this depot
    /// in both [`ResourceState`] and the process memory ledger (`0` while
    /// suspended, trimmed, or dropped).
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.inner.governor.upgrade().map_or(0, |gov| {
            gov.decode_depot_reserved_bytes
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }

    /// Suspends parking (`max_retained_bytes = 0`), frees all parked decode
    /// buffers back to the global allocator, and releases 100% of the depot's
    /// governed reservation from both [`ResourceState`] and the process memory
    /// ledger.
    pub fn trim(&self) {
        self.inner.recycler.set_max_retained_bytes(0);
        if let Some(gov) = self.inner.governor.upgrade() {
            BifrostResourceGovernor { inner: gov }.release_decode_depot_reservation();
        }
    }

    /// Suspends parking, frees all parked decode buffers, and releases the
    /// governed reservation (alias for [`Self::trim`]).
    pub fn clear(&self) {
        self.trim();
    }

    /// Retires this depot for a retiring Oracle owner: fences activation,
    /// then trims. Activation reads the fence under the governor state lock
    /// that the trim's release takes after setting it, so a scan still
    /// running can neither reactivate the depot nor re-reserve its budget.
    /// Never undone.
    pub fn retire(&self) {
        self.inner
            .retired
            .store(true, std::sync::atomic::Ordering::Release);
        self.trim();
    }
}

/// Focused issuer for retained decoded-metadata bytes.
///
/// Footer decodes charge nothing up front: the decode itself is bounded by the
/// node's one storage-request semaphore, and only the metadata the cache keeps
/// afterwards is charged, at its actual size.
#[derive(Debug, Clone)]
pub struct OracleMetadataResources {
    /// Shared Oracle role authority; callers cannot request arbitrary bytes.
    governor: BifrostResourceGovernor,
}

impl OracleMetadataResources {
    /// Returns the shared, pool-governed cross-query [`DecodeBufferDepot`]
    /// owned by this resource root.
    #[must_use]
    pub fn decode_depot(&self) -> DecodeBufferDepot {
        self.governor.decode_depot()
    }

    /// Constructs an Oracle metadata resource root for `test-support` harnesses
    /// with a fixed `memory_limit_bytes` snapshot.
    ///
    /// # Panics
    ///
    /// Panics if `memory_limit_bytes` cannot satisfy the minimum pod resource
    /// policy.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn for_test(memory_limit_bytes: usize) -> Self {
        let snapshot = SystemResourceSnapshot {
            memory_limit_bytes,
            effective_cpu: 4,
            scratch_capacity_bytes: 2 * 1024 * 1024 * 1024,
            scratch_available_bytes: 2 * 1024 * 1024 * 1024,
            memory_source: ResourceSource::Injected,
            cpu_source: ResourceSource::Injected,
        };
        let policy = BifrostResourcePolicy {
            roles: BTreeSet::from([BifrostRole::Oracle]),
            process_memory_limit_bytes: Some(memory_limit_bytes),
            server_memory_min_bytes: None,
            bifrost_memory_limit_bytes: None,
            scratch_limit_bytes: None,
            effective_cpu: None,
            scribe_workers: ScribeWorkerOverrides::default(),
            oracle_query_slot_limit: None,
            oracle_partition_scan_bytes: None,
            scratch_root: None,
            volume_roots: None,
        };
        BifrostRuntimeResources::from_snapshot(snapshot, policy)
            .expect("valid test-support resource snapshot")
            .compose_roles()
            .expect("compose test-support roles")
            .oracle()
            .expect("oracle role present")
            .metadata()
    }

    /// Captures exact live ownership across every role sharing this root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when a trustworthy live
    /// snapshot is unavailable.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.governor.snapshot()
    }

    /// Returns the exact bytes currently charged to the process memory ledger
    /// (test-only helper).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn process_memory_used_bytes(&self) -> u64 {
        self.governor.inner.process.memory().used()
    }

    /// Returns the lifetime high-water mark of bytes charged to the process
    /// memory ledger (test-only helper).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn process_memory_peak_bytes(&self) -> u64 {
        self.governor.inner.process.memory().peak()
    }

    /// Reserves exact retained-metadata bytes against the same shared pool.
    ///
    /// This is the ownership of bytes the node intends to keep and share after
    /// a decode returns. It spends the one Oracle managed-memory root, which is
    /// what stops a decoded-metadata cache from becoming a second, ungoverned
    /// memory pool beside the queries it serves.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when the remaining room in
    /// the shared cap cannot cover `bytes`, or a poison/invalid-plan error
    /// when root accounting or role configuration is not trustworthy.
    pub fn try_reserve_metadata(
        &self,
        bytes: usize,
    ) -> Result<MetadataReservation, BifrostResourceError> {
        let lease = self.governor.try_acquire_oracle_memory(bytes)?;
        Ok(MetadataReservation { lease })
    }

    /// Atomically transfers `reservation`'s exact bytes from a query
    /// [`MemoryReservation`] on this same [`BifrostResourceGovernor`] into a
    /// resident [`MetadataReservation`] without ever holding a transient `2x`
    /// reservation or leaving the allocation momentarily uncharged.
    ///
    /// Returns `Ok(Some(meta_res))` when `reservation` belonged to a live
    /// Oracle [`GovernedMemoryView`] attached to this governor (leaving
    /// `reservation.size() == 0`), or `Ok(None)` when `reservation` belongs to
    /// a different [`MemoryPool`] (such as an isolated unit-test pool).
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError`] if transferring infallible overshoot
    /// exceeds the shared cap or if root accounting is poisoned; `reservation`
    /// is left completely untouched on error.
    pub(crate) fn try_transfer_query_reservation_to_metadata(
        &self,
        reservation: &mut MemoryReservation,
    ) -> Result<Option<MetadataReservation>, BifrostResourceError> {
        let bytes = reservation.size();
        if bytes == 0 {
            return Ok(None);
        }
        let consumer_id = reservation.consumer().id();
        let live_views: Vec<Arc<GovernedMemoryView>> = {
            let mut views = self.governor.inner.query_views.lock().map_err(|_| {
                BifrostResourceError::Poisoned {
                    detail: "Oracle query-view registry lock poisoned".to_owned(),
                }
            })?;
            views.retain(|w| w.strong_count() > 0);
            views.iter().filter_map(Weak::upgrade).collect()
        };
        for view in live_views {
            if view.holder != MemoryHolder::Oracle {
                continue;
            }
            let lease_opt = {
                let mut ledger =
                    view.ledger
                        .lock()
                        .map_err(|_| BifrostResourceError::Poisoned {
                            detail: "Oracle query memory ledger is poisoned".to_owned(),
                        })?;
                let Some(charge) = ledger.consumers.get(&consumer_id).copied() else {
                    continue;
                };
                if charge.total() < bytes {
                    continue;
                }
                let headroom = charge.headroom_bytes.min(bytes);
                let governed = bytes - headroom;
                let lease = self
                    .governor
                    .try_transfer_query_memory_to_oracle_lease(governed, headroom)?;
                let _ = ledger.release(consumer_id, bytes);
                ledger.total = ledger.total.saturating_sub(bytes);
                view.set_reserved(ledger.total);
                let pending = ledger
                    .transferred_to_metadata
                    .entry(consumer_id)
                    .or_insert(0);
                *pending = pending.saturating_add(bytes);
                Some(lease)
            };
            if let Some(lease) = lease_opt {
                reservation.free();
                return Ok(Some(MetadataReservation { lease }));
            }
        }
        Ok(None)
    }
}

/// Non-cloneable ownership of retained decoded-metadata bytes.
///
/// Held by the cache entry and by every borrower of that entry's metadata
/// through one shared `Arc`, so the charge returns to the shared pool only when
/// the last of them is gone. That coupling is the point: evicting an entry
/// whose decoded metadata a running query still holds must not tell the root
/// those bytes are free, because they are not.
#[derive(Debug)]
pub struct MetadataReservation {
    /// Exact floor-first root-memory ownership for the retained bytes.
    lease: OracleMemoryLease,
}

impl MetadataReservation {
    /// Returns the exact bytes this reservation owns.
    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.lease.bytes
    }
}

/// One pool reservation split into governed cap bytes and process headroom.
///
/// `DataFusion` requires an infallible growth path, so a consumer can hold
/// bytes the shared cap did not have room for. Keeping the split on the
/// charge is what makes every byte releasable exactly once: governed bytes
/// return to the holder's attribution, headroom bytes return to the explicit
/// overshoot counter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GovernedMemoryCharge {
    /// Bytes charged against the shared Bifrost cap.
    governed_bytes: usize,
    /// Bytes held above that capacity through the infallible path.
    headroom_bytes: usize,
}

impl GovernedMemoryCharge {
    /// Returns every byte this charge holds, governed or not.
    const fn total(self) -> usize {
        self.governed_bytes.saturating_add(self.headroom_bytes)
    }
}

/// The pod's one governed `DataFusion` memory pool.
///
/// Every Oracle query, Oracle and Scribe follower, operator, exchange, and
/// Forge rewrite reservation competes beneath this single tracked
/// [`FairSpillPool`] sized at the shared cap while the governor keeps the one
/// process ledger. A per-query or per-attempt view above it enforces that
/// owner's ceiling and carries the holder its bytes are attributed to.
#[derive(Debug)]
pub(crate) struct GovernedMemoryRoot {
    /// Shared spill-fair pool that arbitrates every consumer of this holder.
    ///
    /// Concrete so a refusal can report the pod's largest consumers.
    pool: Arc<TrackConsumersPool<FairSpillPool>>,
    /// Process ledger charged in lockstep with that pool.
    governor: BifrostResourceGovernor,
    /// Cooperative maximum: the shared Bifrost cap.
    ///
    /// No root-wide lock serializes operations: each view's ledger lock makes
    /// one query's ledger, governor, and pool steps atomic for that query, and
    /// the governor and the pool each guard their own state. Operations of
    /// different queries may interleave between those steps; the only effect
    /// is that a charge another query is about to roll back can refuse a
    /// concurrent growth near the cap, which `DataFusion` handles by spilling.
    limit_bytes: usize,
    /// The pod's one cross-query Oracle parking depot.
    ///
    /// Parked buffers stay charged to this root's pool and governor through
    /// [`GovernedParkingPool`], [`Self::try_grow`] trims them before refusing
    /// any view, and dropping the root frees them and settles the charge.
    region_depot: Arc<RegionDepot>,
}

impl GovernedMemoryRoot {
    /// Builds the pod's one pool at the shared Bifrost cap.
    fn new(governor: BifrostResourceGovernor) -> Self {
        let limit_bytes = governor.plan().managed_memory_bytes;
        let pool = tracked_pool(limit_bytes);
        let parking = Arc::new(GovernedParkingPool {
            pool: Arc::clone(&pool),
            governor: governor.clone(),
            limit_bytes,
            ledger: Mutex::new(GovernedMemoryLedger::default()),
        });
        Self {
            pool,
            governor,
            limit_bytes,
            region_depot: RegionDepot::governed_by(parking),
        }
    }

    /// Returns this root's cross-query Oracle parking depot.
    pub(crate) const fn region_depot(&self) -> &Arc<RegionDepot> {
        &self.region_depot
    }

    /// Composes a fresh governed root at a `limit_bytes` shared cap and
    /// issues one full-ceiling view over it, for unit tests that need the
    /// production parking path.
    ///
    /// # Panics
    ///
    /// Panics when the injected observation cannot compose a Forge role.
    #[cfg(test)]
    pub(crate) fn view_for_test(limit_bytes: usize) -> (Arc<Self>, Arc<dyn MemoryPool>) {
        let roles =
            BifrostRuntimeResources::composed_for_test(limit_bytes, 1 << 30, [BifrostRole::Forge]);
        let forge = roles.forge().expect("Forge capability");
        (Arc::clone(&forge.memory_root), forge.rewrite_memory_pool())
    }

    /// Trims parked buffers so `additional` more bytes may fit, reporting
    /// whether anything was released and a retry is worthwhile.
    fn reclaim_parked(&self, additional: usize) -> bool {
        let parked = self.region_depot.parked_bytes();
        parked > 0 && self.region_depot.trim_to(parked.saturating_sub(additional)) > 0
    }

    /// Returns the immutable cooperative maximum this root arbitrates.
    pub(crate) const fn limit_bytes(&self) -> usize {
        self.limit_bytes
    }

    /// Returns the aggregate bytes every consumer of this pool holds.
    pub(crate) fn reserved(&self) -> usize {
        self.pool.reserved()
    }

    /// Names this pool's `top` largest consumers and their bytes, for
    /// attributing a residual reservation.
    pub(crate) fn report_top(&self, top: usize) -> String {
        self.pool.report_top(top)
    }

    /// Returns the bytes live Oracle query views hold, summed from each
    /// view's own counter; Forge, Scribe, and parked charges are excluded.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the query-view
    /// registry lock is poisoned.
    pub(crate) fn oracle_query_reserved(&self) -> Result<usize, BifrostResourceError> {
        let views = self.governor.inner.query_views.lock().map_err(|_| {
            BifrostResourceError::Poisoned {
                detail: "Oracle query-view registry lock poisoned".to_owned(),
            }
        })?;
        Ok(views
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|view| view.holder == MemoryHolder::Oracle)
            .map(|view| view.reserved_bytes.load(std::sync::atomic::Ordering::Relaxed))
            .fold(0, usize::saturating_add))
    }

    /// Issues one owner's private view over this shared pool.
    ///
    /// The view owns only a ceiling, the holder its charges are attributed to,
    /// and its own consumer ledger; it allocates nothing of its own, so two
    /// views can never sum above the pool. It records its peak into
    /// `peak_bytes`, shared with the owner that issued it.
    fn query_view(
        self: &Arc<Self>,
        holder: MemoryHolder,
        ceiling_bytes: usize,
        peak_bytes: &Arc<AtomicUsize>,
    ) -> Arc<dyn MemoryPool> {
        let view = Arc::new(GovernedMemoryView {
            root: Arc::clone(self),
            holder,
            ceiling_bytes,
            ledger: Mutex::new(GovernedMemoryLedger::default()),
            reserved_bytes: AtomicUsize::new(0),
            peak_bytes: Arc::clone(peak_bytes),
        });
        if let Ok(mut views) = self.governor.inner.query_views.lock() {
            views.retain(|w| w.strong_count() > 0);
            views.push(Arc::downgrade(&view));
        }
        self.region_depot.attach_pool(view)
    }

    /// Grows one consumer fallibly through query, governor, and pool in order.
    ///
    /// Refusal happens before any mutation when the query ceiling cannot cover
    /// the request. A refusal from the governor or the shared pool first trims
    /// parked [`RegionDepot`] buffers and retries once; a final refusal rolls
    /// the completed steps back in reverse order, so a refused growth retains
    /// no bytes anywhere.
    ///
    /// # Errors
    ///
    /// Returns `DataFusion` resource exhaustion when the query ceiling, the
    /// governed process root, or the shared pool cannot cover `additional`.
    fn try_grow(
        &self,
        view: &GovernedMemoryView,
        reservation: &MemoryReservation,
        additional: usize,
    ) -> Result<(), DataFusionError> {
        let mut ledger = view.lock_ledger()?;
        let next_total = ledger.total.checked_add(additional).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("Oracle query memory overflowed".to_owned())
        })?;
        if next_total > view.ceiling_bytes {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "Oracle query memory ceiling of {} bytes exhausted: {} requested {additional} \
                 bytes with {} held by the query; top pod consumers: {}",
                view.ceiling_bytes,
                reservation.consumer().name(),
                ledger.total,
                self.pool.report_top(5)
            )));
        }
        let charge = match self
            .governor
            .try_reserve_pool_memory(view.holder, additional)
        {
            Err(_) if self.reclaim_parked(additional) => self
                .governor
                .try_reserve_pool_memory(view.holder, additional),
            charged => charged,
        }
        .map_err(|error| root_growth_refusal(&error))?;
        if let Err(error) = self.pool.try_grow(reservation, additional)
            && !(self.reclaim_parked(additional)
                && self.pool.try_grow(reservation, additional).is_ok())
        {
            // Reverse order: the governor charge is the only completed step.
            let _ = self.governor.release_pool_memory(view.holder, charge);
            return Err(error);
        }
        ledger.charge(reservation.consumer().id(), charge);
        ledger.total = next_total;
        view.set_reserved(ledger.total);
        view.observe(ledger.total);
        Ok(())
    }

    /// Grows one consumer through the path `DataFusion` does not let fail.
    ///
    /// Bytes above the governed root, or above this query's remaining ceiling,
    /// are still resident, so the governor records them as this consumer's
    /// headroom charge rather than dropping them. The ceiling bound is what
    /// keeps an idle pod from letting one query govern more than its immutable
    /// grant. The ledger keeps the same split, so a query that overshoots here
    /// is refused any further fallible growth and gives its headroom back first
    /// on shrink.
    fn grow(&self, view: &GovernedMemoryView, reservation: &MemoryReservation, additional: usize) {
        let Ok(mut ledger) = view.lock_ledger() else {
            return;
        };
        let remaining_ceiling = view.ceiling_bytes.saturating_sub(ledger.governed);
        let charge = match self.governor.reserve_pool_memory_infallible(
            view.holder,
            additional,
            remaining_ceiling,
        ) {
            Ok(charge) => charge,
            Err(error) => {
                tracing::error!(%error, "Oracle infallible growth could not be accounted");
                return;
            }
        };
        self.pool.grow(reservation, additional);
        ledger.charge(reservation.consumer().id(), charge);
        ledger.total = ledger.total.saturating_add(additional);
        view.set_reserved(ledger.total);
        view.observe(ledger.total);
    }

    /// Releases bytes from the shared pool, the governor, and the query ledger.
    ///
    /// This is the only callback that returns successful bytes. Headroom is
    /// released before governed bytes so an overshooting consumer gives back
    /// its overshoot first.
    fn shrink(&self, view: &GovernedMemoryView, reservation: &MemoryReservation, shrink: usize) {
        let Ok(mut ledger) = view.lock_ledger() else {
            return;
        };
        self.pool.shrink(reservation, shrink);
        let consumer_id = reservation.consumer().id();
        let already_transferred = ledger.take_transferred(consumer_id, shrink);
        let remaining_shrink = shrink.saturating_sub(already_transferred);
        if remaining_shrink > 0 {
            let released = ledger.release(consumer_id, remaining_shrink);
            if let Err(error) = self.governor.release_pool_memory(view.holder, released) {
                tracing::error!(%error, "Oracle memory release could not be reconciled");
            }
            ledger.total = ledger.total.saturating_sub(remaining_shrink);
            view.set_reserved(ledger.total);
        }
    }
}

/// Per-consumer and aggregate bytes one query view currently holds.
#[derive(Debug, Default)]
struct GovernedMemoryLedger {
    /// Aggregate bytes held by this query, checked against its ceiling.
    total: usize,
    /// Bytes of `total` charged against the governed shared pool.
    ///
    /// Infallible growth bounds its governed component by the ceiling this
    /// counter has left, so the remainder becomes explicit process headroom.
    governed: usize,
    /// Governed/headroom split per process-unique `MemoryConsumer::id()`.
    consumers: BTreeMap<usize, GovernedMemoryCharge>,
    /// Bytes per `MemoryConsumer::id()` already atomically transferred to a
    /// resident [`MetadataReservation`] on the same governor, pending the
    /// paired `MemoryReservation::free()` callback that shrinks `FairSpillPool`.
    transferred_to_metadata: BTreeMap<usize, usize>,
}

impl GovernedMemoryLedger {
    /// Consumes up to `bytes` of already-transferred metadata handoff credit
    /// for `consumer` during the paired `MemoryReservation::free()` shrink.
    fn take_transferred(&mut self, consumer: usize, bytes: usize) -> usize {
        let Some(pending) = self.transferred_to_metadata.get_mut(&consumer) else {
            return 0;
        };
        let taken = (*pending).min(bytes);
        *pending -= taken;
        if *pending == 0 {
            self.transferred_to_metadata.remove(&consumer);
        }
        taken
    }
    /// Adds one accepted charge to a consumer's retained split.
    fn charge(&mut self, consumer: usize, charge: GovernedMemoryCharge) {
        self.governed = self.governed.saturating_add(charge.governed_bytes);
        let entry = self.consumers.entry(consumer).or_default();
        entry.governed_bytes = entry.governed_bytes.saturating_add(charge.governed_bytes);
        entry.headroom_bytes = entry.headroom_bytes.saturating_add(charge.headroom_bytes);
    }

    /// Removes `bytes` from one consumer, headroom first, and reports the split.
    fn release(&mut self, consumer: usize, bytes: usize) -> GovernedMemoryCharge {
        let Some(entry) = self.consumers.get_mut(&consumer) else {
            return GovernedMemoryCharge::default();
        };
        let headroom = entry.headroom_bytes.min(bytes);
        let governed = entry.governed_bytes.min(bytes - headroom);
        entry.headroom_bytes -= headroom;
        entry.governed_bytes -= governed;
        self.governed = self.governed.saturating_sub(governed);
        if entry.total() == 0 {
            self.consumers.remove(&consumer);
        }
        GovernedMemoryCharge {
            governed_bytes: governed,
            headroom_bytes: headroom,
        }
    }
}

/// One query's private view over the shared Oracle memory root.
///
/// It owns a ceiling and a ledger, never capacity: every registration and
/// reservation is forwarded to the root so the shared pool can arbitrate
/// fairly across all live queries while this view refuses anything past this
/// query's own grant.
#[derive(Debug)]
struct GovernedMemoryView {
    /// Shared root that owns the pool and the process ledger.
    root: Arc<GovernedMemoryRoot>,
    /// Holder every charge through this view is attributed to.
    holder: MemoryHolder,
    /// Immutable maximum governed bytes this query may hold.
    ceiling_bytes: usize,
    /// This query's consumer split and aggregate counter.
    ledger: Mutex<GovernedMemoryLedger>,
    /// Lock-free mirror of `ledger.total` updated while holding `ledger`.
    reserved_bytes: AtomicUsize,
    /// Query-local observed peak, read by capacity journeys.
    peak_bytes: Arc<AtomicUsize>,
}

impl GovernedMemoryView {
    /// Updates the lock-free reserved mirror while holding [`Self::ledger`].
    fn set_reserved(&self, total: usize) {
        self.reserved_bytes
            .store(total, std::sync::atomic::Ordering::Relaxed);
    }
    /// Locks this view's ledger, refusing rather than panicking on poison.
    fn lock_ledger(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, GovernedMemoryLedger>, DataFusionError> {
        self.ledger.lock().map_err(|_| {
            DataFusionError::ResourcesExhausted("Oracle query memory ledger is poisoned".to_owned())
        })
    }

    /// Records the query-local peak after a successful growth operation.
    fn observe(&self, total: usize) {
        self.peak_bytes
            .fetch_max(total, std::sync::atomic::Ordering::AcqRel);
    }
}

impl std::fmt::Display for GovernedMemoryView {
    /// Renders the pool name `DataFusion` reports in exhaustion errors.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("oracle_shared_root")
    }
}

impl MemoryPool for GovernedMemoryView {
    /// Returns the stable pool name `DataFusion` attributes reservations to.
    fn name(&self) -> &'static str {
        "oracle_shared_root"
    }

    /// Registers this query's consumer with the shared root.
    fn register(&self, consumer: &MemoryConsumer) {
        self.root.pool.register(consumer);
    }

    /// Forwards removal; sibling consumers may still hold bytes.
    fn unregister(&self, consumer: &MemoryConsumer) {
        self.root.pool.unregister(consumer);
        if let Ok(mut ledger) = self.lock_ledger()
            && ledger
                .consumers
                .get(&consumer.id())
                .is_none_or(|charge| charge.total() == 0)
        {
            ledger.consumers.remove(&consumer.id());
        }
    }

    /// Charges infallible growth to the query, governor, and shared pool.
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.root.grow(self, reservation, additional);
    }

    /// Returns bytes to the shared pool, the governor, and this query.
    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.root.shrink(self, reservation, shrink);
    }

    /// Refuses at this query's ceiling or at the governed process root.
    fn try_grow(
        &self,
        reservation: &MemoryReservation,
        additional: usize,
    ) -> datafusion::error::Result<()> {
        self.root.try_grow(self, reservation, additional)
    }

    /// Returns every byte this query holds, governed or headroom.
    fn reserved(&self) -> usize {
        self.reserved_bytes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Reports the immutable maximum governed allocation for this query.
    fn memory_limit(&self) -> MemoryLimit {
        MemoryLimit::Finite(self.ceiling_bytes)
    }
}

impl Drop for GovernedMemoryView {
    /// Fails the process closed when a query view is dropped holding bytes.
    fn drop(&mut self) {
        let held = self.ledger.lock().map_or(0, |ledger| ledger.total);
        if held != 0 {
            self.root
                .governor
                .poison("Oracle query memory view dropped while holding bytes");
        }
    }
}

/// Pool the root's [`RegionDepot`] charges parked buffers through.
///
/// Every byte goes to the same governor holder and shared pool a query view
/// charges, so parked buffers count against the pod cap exactly as the query
/// bytes they replaced did. It never reclaims on refusal: a park the root
/// cannot admit drops its buffer instead. `reserved()` reports the whole root
/// so the depot's half-pool budget sees pod-wide pressure.
#[derive(Debug)]
struct GovernedParkingPool {
    /// The root's shared spill-fair pool.
    pool: Arc<TrackConsumersPool<FairSpillPool>>,
    /// The root's process ledger.
    governor: BifrostResourceGovernor,
    /// The root's cooperative maximum.
    limit_bytes: usize,
    /// Governed/headroom split of the depot's consumer.
    ledger: Mutex<GovernedMemoryLedger>,
}

impl std::fmt::Display for GovernedParkingPool {
    /// Renders the pool name `DataFusion` reports in exhaustion errors.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("oracle_parked_regions")
    }
}

impl MemoryPool for GovernedParkingPool {
    /// Returns the stable pool name parked charges are attributed to.
    fn name(&self) -> &'static str {
        "oracle_parked_regions"
    }

    /// Registers the depot's consumer with the shared root pool.
    fn register(&self, consumer: &MemoryConsumer) {
        self.pool.register(consumer);
    }

    /// Unregisters the depot's consumer from the shared root pool.
    fn unregister(&self, consumer: &MemoryConsumer) {
        self.pool.unregister(consumer);
    }

    /// Charges infallible growth, recording any overshoot as headroom.
    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        let Ok(mut ledger) = self.ledger.lock() else {
            return;
        };
        let ceiling = self.limit_bytes.saturating_sub(ledger.governed);
        match self.governor.reserve_pool_memory_infallible(
            MemoryHolder::Oracle,
            additional,
            ceiling,
        ) {
            Ok(charge) => {
                self.pool.grow(reservation, additional);
                ledger.charge(reservation.consumer().id(), charge);
            }
            Err(error) => tracing::error!(%error, "Oracle parked growth could not be accounted"),
        }
    }

    /// Returns parked bytes to the shared pool and the governor.
    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        let Ok(mut ledger) = self.ledger.lock() else {
            return;
        };
        self.pool.shrink(reservation, shrink);
        let released = ledger.release(reservation.consumer().id(), shrink);
        if let Err(error) = self
            .governor
            .release_pool_memory(MemoryHolder::Oracle, released)
        {
            tracing::error!(%error, "Oracle parked release could not be reconciled");
        }
    }

    /// Admits a park against the governor, then the shared pool.
    ///
    /// # Errors
    ///
    /// Returns `DataFusion` resource exhaustion when either refuses; nothing
    /// stays charged.
    fn try_grow(
        &self,
        reservation: &MemoryReservation,
        additional: usize,
    ) -> datafusion::error::Result<()> {
        let mut ledger = self.ledger.lock().map_err(|_| {
            DataFusionError::ResourcesExhausted("Oracle parking ledger is poisoned".to_owned())
        })?;
        let charge = self
            .governor
            .try_reserve_pool_memory(MemoryHolder::Oracle, additional)
            .map_err(|error| root_growth_refusal(&error))?;
        if let Err(error) = self.pool.try_grow(reservation, additional) {
            let _ = self
                .governor
                .release_pool_memory(MemoryHolder::Oracle, charge);
            return Err(error);
        }
        ledger.charge(reservation.consumer().id(), charge);
        Ok(())
    }

    /// Returns every byte the shared root pool holds.
    fn reserved(&self) -> usize {
        self.pool.reserved()
    }

    /// Reports the root's cooperative maximum.
    fn memory_limit(&self) -> MemoryLimit {
        MemoryLimit::Finite(self.limit_bytes)
    }
}

/// Projects a governed-root refusal onto `DataFusion`'s typed exhaustion error.
fn root_growth_refusal(error: &BifrostResourceError) -> DataFusionError {
    DataFusionError::ResourcesExhausted(error.to_string())
}

/// Internal exact Oracle shared-cap lease shared by the two public shapes.
#[derive(Debug)]
struct OracleMemoryLease {
    /// Total Oracle bytes owned by this lease.
    bytes: usize,
    /// Root ledger that issued the ownership.
    governor: BifrostResourceGovernor,
    /// Whether exact ownership has already returned to the root.
    released: bool,
}

impl OracleMemoryLease {
    /// Returns exact counters once and poisons on any ownership mismatch.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the retained Oracle
    /// attribution cannot cover this lease.
    fn release(&mut self) -> Result<(), BifrostResourceError> {
        if self.released {
            return Ok(());
        }
        let mut state = self.governor.lock_state()?;
        let plan = self.governor.plan();
        let Some(lease_bytes) = state.oracle_lease_bytes.checked_sub(self.bytes) else {
            return Err(self
                .governor
                .poison_locked(&mut state, "Oracle lease release underflow"));
        };
        self.governor
            .release_locked(&mut state, MemoryHolder::Oracle, self.bytes)?;
        state.oracle_lease_bytes = lease_bytes;
        record_oracle_capacity(
            &state,
            &plan,
            self.governor.oracle_class_split(),
            self.governor.memory_metrics(),
        );
        self.released = true;
        Ok(())
    }
}

impl Drop for OracleMemoryLease {
    /// Returns the exact shared-cap ownership and poisons on divergence.
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error, "Oracle role resource cleanup failed");
        }
    }
}

/// Query-lifetime Oracle memory, slot, and adaptive parallelism owner.
#[derive(Debug)]
pub struct OracleQueryResources {
    /// Scheduling class charged by this query owner.
    query_class: QueryClass,
    /// The query's one execution, issued with its grant.
    ///
    /// Its memory ceiling is derived once at admission by
    /// [`BifrostResourceGovernor::oracle_memory_grant`] and held for the
    /// query's life; admission charges no memory of its own, so the ceiling is
    /// the most the query's consumers may grow to, never a resident
    /// reservation. Its runtime spills up to [`oracle_query_spill_limit`]
    /// beneath the pod's spill owner, and every leader, fragment, and stage
    /// session of this query executes on it.
    execution: OracleExecution,
    /// Largest reservation this query's own pool has held, in bytes.
    ///
    /// Query-local rather than process-global: a journey that runs several
    /// queries concurrently needs each one's peak attributable to the grant it
    /// was admitted under. Only the observing pool wrapper writes it, so it
    /// stays zero on a build without `test-support`.
    memory_peak_bytes: Arc<AtomicUsize>,
    governor: BifrostResourceGovernor,
    released: bool,
    /// Leader-local admission charge returned with this owner's slots.
    ///
    /// Opaque on purpose: the governor never inspects it, it only drops it
    /// after the slot units return and before the capacity wake, so a queued
    /// leader woken by that wake sees the slot and its tenant charge free
    /// together. A remote follower's owner carries none.
    admission_charge: Option<Box<dyn std::any::Any + Send + Sync>>,
    /// Test-tier park this query claimed at admission, if a journey armed one.
    #[cfg(feature = "test-support")]
    pub(crate) park: Option<Arc<OracleQueryPark>>,
}

impl OracleQueryResources {
    /// Attaches the leader-local admission charge this owner returns on release.
    ///
    /// Oracle admission calls this once, under its own lock, immediately after
    /// the governor grants the slot charge. The charge's drop is its release:
    /// it runs exactly once, after the slot units return and before queued
    /// admission is woken. A later call replaces and drops the earlier charge.
    pub(crate) fn attach_admission_charge(&mut self, charge: Box<dyn std::any::Any + Send + Sync>) {
        self.admission_charge = Some(charge);
    }

    /// Returns the execution every session of this query runs under.
    #[must_use]
    pub const fn execution(&self) -> &OracleExecution {
        &self.execution
    }

    /// Returns the query-local counter the observing pool records peaks into.
    ///
    /// The counter is shared, not copied: an owner that transfers this envelope
    /// away still names the same peak the pool keeps updating.
    #[must_use]
    pub fn memory_peak_bytes(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.memory_peak_bytes)
    }

    /// Splits one named memory child from the already admitted query pool.
    ///
    /// # Errors
    ///
    /// Returns `DataFusion` resource exhaustion when sibling children have
    /// consumed the query owner. This never admits capacity at the root again.
    pub fn try_split_memory(
        &self,
        consumer: &'static str,
        bytes: usize,
    ) -> Result<OracleQueryMemoryReservation, DataFusionError> {
        OracleQueryMemoryReservation::try_new(
            self.execution.memory_pool(),
            self.governor.clone(),
            consumer,
            bytes,
        )
    }

    /// Releases the query envelope's slot.
    ///
    /// A nested child that is still being torn down keeps its own reference to
    /// the query's memory view, so its bytes return through the shared root as
    /// it shrinks; the view's drop is what poisons on bytes that never return.
    /// Slot units return under the governor lock; the attached admission
    /// charge is then dropped outside it, and only after both is the Oracle
    /// capacity wake sent, so queued admission is reconsidered once with the
    /// whole query's capacity already free.
    ///
    /// # Errors
    ///
    /// Returns a poison error when root counters diverge.
    fn release(&mut self) -> Result<(), BifrostResourceError> {
        if self.released {
            return Ok(());
        }
        let mut state = self.governor.lock_state()?;
        let class_count = match self.query_class {
            QueryClass::Interactive => state.oracle_interactive_queries,
            QueryClass::Analytical => state.oracle_analytical_queries,
        };
        // Query memory is released by the shared root as each consumer shrinks,
        // so this owner returns only what it actually charged: its one slot,
        // which is its place in the live query counters.
        if class_count == 0 {
            return Err(self
                .governor
                .poison_locked(&mut state, "Oracle query release underflow"));
        }
        match self.query_class {
            QueryClass::Interactive => state.oracle_interactive_queries -= 1,
            QueryClass::Analytical => state.oracle_analytical_queries -= 1,
        }
        BifrostResourceGovernor::advance_oracle_capacity(&mut state);
        self.governor.record_memory_transition(
            MemoryHolder::Oracle,
            MemoryTransitionResult::Released,
            state.held(MemoryHolder::Oracle),
        );
        record_oracle_capacity(
            &state,
            &self.governor.plan(),
            self.governor.oracle_class_split(),
            self.governor.memory_metrics(),
        );
        self.released = true;
        drop(state);
        // After the slots return and before the wake: the admission charge
        // takes the admission lock, which is ordered before the governor lock,
        // so it must not run under the state lock above; and the wake below is
        // what reconsiders queued work, so the charge must already be free.
        drop(self.admission_charge.take());
        self.governor.notify_oracle_capacity();
        Ok(())
    }
}

/// Query-local ownership registered in the same pool as `DataFusion` operators.
///
/// The reservation is a nested accounting owner inside an already-admitted
/// pod envelope. It never charges the pod governor a second time.
#[derive(Debug)]
pub struct OracleQueryMemoryReservation {
    reservation: MemoryReservation,
    governor: BifrostResourceGovernor,
}

impl OracleQueryMemoryReservation {
    /// Registers one named query consumer and reserves its exact byte owner.
    ///
    /// # Errors
    ///
    /// Returns `DataFusion`'s typed resource-exhaustion error when the aggregate
    /// query pool cannot grow by `bytes`; failed growth retains no bytes.
    pub(crate) fn try_new(
        pool: &Arc<dyn MemoryPool>,
        governor: BifrostResourceGovernor,
        consumer: &'static str,
        bytes: usize,
    ) -> Result<Self, DataFusionError> {
        let reservation = MemoryConsumer::new(consumer).register(pool);
        reservation.try_grow(bytes)?;
        Ok(Self {
            reservation,
            governor,
        })
    }

    /// Returns the exact bytes retained by this query-local owner.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.reservation.size()
    }

    /// Fails closed when telemetry and query-pool ownership diverge.
    pub fn poison(&self) {
        self.governor
            .poison("Oracle query memory telemetry diverged");
    }
}

impl Drop for OracleQueryResources {
    /// Releases the complete envelope exactly once and poisons on corruption.
    ///
    /// The query's spill directory goes with it, even when the release itself
    /// fails: a directory is disk, not governed memory, and keeping it would
    /// only add a second residue to the one the poison already reports.
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error, "Oracle query resource cleanup failed");
        }
        self.execution.remove_spill_directories();
    }
}

impl ResourcePlan {
    /// Returns the Oracle partition sizing this plan resolves.
    #[must_use]
    pub const fn oracle_partitioning(&self) -> OraclePartitioning {
        OraclePartitioning::new(self.effective_cpu, self.oracle_partition_scan_bytes)
    }
}

/// Most bytes one Oracle query or worker fragment may spill on this pod.
///
/// Half the resolved scratch limit, mirroring [`oracle_query_memory_limit`]:
/// one query may spill as far as it may grow, and a second concurrent spill
/// still has room. Each query's own disk manager enforces it.
#[must_use]
pub const fn oracle_query_spill_limit(scratch_limit_bytes: u64) -> u64 {
    scratch_limit_bytes / 2
}

/// Refuses a detected pod memory limit below [`MIN_POD_MEMORY_BYTES`].
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] naming the detected and
/// required bytes when `memory_limit_bytes` is below the floor.
fn require_pod_memory_floor(memory_limit_bytes: usize) -> Result<(), BifrostResourceError> {
    if memory_limit_bytes < MIN_POD_MEMORY_BYTES {
        return Err(BifrostResourceError::InvalidPlan {
            detail: format!(
                "pod memory {memory_limit_bytes} bytes is below the \
                 {MIN_POD_MEMORY_BYTES}-byte Wyrd minimum"
            ),
        });
    }
    Ok(())
}

/// Memory limit one Oracle query may grow into on a pod with this managed budget.
///
/// Half the managed budget, never below [`ORACLE_PARTITION_MEMORY_BYTES`], and never above the
/// budget itself. It is not divided by concurrency or partitions.
#[must_use]
pub fn oracle_query_memory_limit(managed_memory_bytes: usize) -> usize {
    (managed_memory_bytes / 2)
        .max(ORACLE_PARTITION_MEMORY_BYTES)
        .min(managed_memory_bytes)
}

/// Fixed execution batch size for every Oracle session.
///
/// 16,384 rows amortizes per-batch DataFusion operator dispatch and vector
/// setup on wide analytical scans without inflating per-query working sets.
pub const ORACLE_BATCH_SIZE: usize = 16_384;

/// Ratio of input rows to distinct groups below which partial aggregation
/// skips local hashing and streams directly to final aggregation.
const ORACLE_SKIP_PARTIAL_AGGREGATION_PROBE_RATIO_THRESHOLD: f64 = 0.5;

/// `DataFusion` session shape for one Oracle query, leader or follower.
///
/// Partitions come from [`oracle_target_partitions`](crate::scan_sizing::oracle_target_partitions);
/// execution batch size and partial-aggregation skip threshold are fixed
/// Oracle defaults, while join preference and sort-merge reservation stay at
/// the `DataFusion` defaults. No knob is derived from the memory grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleSessionShape {
    /// `DataFusion` target partition count for this query.
    pub target_partitions: usize,
}

impl OracleSessionShape {
    /// Shapes a session that runs `target_partitions`, at least one.
    #[must_use]
    pub fn new(target_partitions: usize) -> Self {
        Self {
            target_partitions: target_partitions.max(1),
        }
    }

    /// Shapes a crate test's Oracle session: Oracle's smallest partition
    /// count with Oracle's fixed Parquet read options, so a test reads the way
    /// a production session does instead of with `DataFusion` defaults.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test() -> Self {
        Self::new(crate::scan_sizing::ORACLE_MIN_TARGET_PARTITIONS)
    }

    /// Returns the `DataFusion` options of [`Self::session_config`], for a
    /// crate test that builds a scan without a session.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn config_options(self) -> ConfigOptions {
        self.session_config().options().as_ref().clone()
    }

    /// Builds the `DataFusion` session configuration this shape describes.
    #[must_use]
    pub fn session_config(self) -> datafusion::execution::context::SessionConfig {
        self.apply(datafusion::execution::context::SessionConfig::new())
    }

    /// Applies this shape and Oracle's fixed Parquet read options to `config`.
    ///
    /// A predicate `DataFusion` pushes into a Parquet scan only prunes files,
    /// row groups, and pages if the session that opens the
    /// Parquet files enables pushdown, reorders filters ahead of decoding, and
    /// consults bloom filters and page indexes. Scans report row counts as
    /// inexact (an exact count would let `count(*)` skip the footer tenant
    /// proof), so the planner is told to trust those estimates: a scan that
    /// fits in one batch is then neither split nor round-robined, as it is for
    /// an exact count. The logical optimizer runs two passes, not
    /// `DataFusion`'s default three: each pass walks the whole plan and costs
    /// tens of microseconds on every query, but one is too few, because
    /// `ExtractEquijoinPredicate` runs before `PushDownFilter` within a pass.
    /// An equality pushed into a join — such as the one a scalar subquery
    /// rewritten to a join leaves behind — only becomes a hash join key on
    /// the second pass, and stays a nested-loop filter without it. The
    /// optimizer does not split
    /// file scans: an Oracle Parquet leaf splits itself, capped at the row
    /// groups it can give work to, and a second split by the optimizer would
    /// spread those row groups back over every target partition. The leader's planning and
    /// execution sessions, the follower's per-request session, and every
    /// distributed stage session route through this one function, so no path
    /// can silently drift onto defaults.
    #[must_use]
    pub fn apply(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> datafusion::execution::context::SessionConfig {
        let mut config = config
            .with_target_partitions(self.target_partitions)
            .with_batch_size(ORACLE_BATCH_SIZE);
        let parquet_options = &mut config.options_mut().execution.parquet;
        parquet_options.pushdown_filters = true;
        parquet_options.reorder_filters = true;
        parquet_options.bloom_filter_on_read = true;
        parquet_options.enable_page_index = true;
        config
            .options_mut()
            .execution
            .use_row_number_estimates_to_optimize_partitioning = true;
        config
            .options_mut()
            .execution
            .skip_partial_aggregation_probe_ratio_threshold =
            ORACLE_SKIP_PARTIAL_AGGREGATION_PROBE_RATIO_THRESHOLD;
        config.options_mut().optimizer.max_passes = 2;
        config.options_mut().optimizer.repartition_file_scans = false;
        config
    }
}

/// The execution material one Oracle grant carries.
///
/// A grant is issued with exactly one of these, and every session that runs
/// under the grant — the leader's own, a live or remote fragment, an
/// Analytical stage — is built from it. The runtime is the grant's private
/// view over the pod's one memory pool plus its spill share; the shape is
/// derived from the same grant. Nothing else builds either, so no session can
/// pair one grant's pool with another's shape.
#[derive(Clone)]
pub struct OracleExecution {
    /// The grant's runtime: its memory view and its governed spill share.
    runtime: Arc<RuntimeEnv>,
    /// Ceiling the grant's memory view may grow to.
    granted_memory_bytes: usize,
    /// Session shape derived from `granted_memory_bytes` and the grant's partitions.
    shape: OracleSessionShape,
    /// Lazy handle to the query's own spill disk manager, which owns its spill
    /// directories once a spill occurs; `None` when spill is disabled.
    spill_disk: Option<LazySpillDisk>,
}

impl std::fmt::Debug for OracleExecution {
    /// Formats the grant bounds without rendering the pool's accounting.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OracleExecution")
            .field("granted_memory_bytes", &self.granted_memory_bytes)
            .field("shape", &self.shape)
            .finish_non_exhaustive()
    }
}

impl OracleExecution {
    /// Issues one grant's execution over `memory_pool`.
    ///
    /// Only the grant issuers in this module call this, through
    /// [`build_query_runtime`]; see it for the spill rules.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Unavailable`] when `DataFusion` cannot
    /// build the runtime.
    fn issue(
        spill: Option<&OracleSpillRuntime>,
        memory_pool: Arc<dyn MemoryPool>,
        granted_memory_bytes: usize,
        target_partitions: usize,
        spill_limit_bytes: u64,
    ) -> Result<Self, BifrostResourceError> {
        let (runtime, spill_disk) = build_query_runtime(spill, memory_pool, spill_limit_bytes)?;
        Ok(Self {
            spill_disk,
            ..Self::new(runtime, granted_memory_bytes, target_partitions)
        })
    }

    /// Names an execution over an already-built runtime.
    ///
    /// Production reaches this only through [`Self::issue`]; crate tests use
    /// it to pair a fixture runtime with a grant.
    #[must_use]
    pub(crate) fn new(
        runtime: Arc<RuntimeEnv>,
        granted_memory_bytes: usize,
        target_partitions: usize,
    ) -> Self {
        Self {
            runtime,
            granted_memory_bytes,
            shape: OracleSessionShape::new(target_partitions),
            spill_disk: None,
        }
    }

    /// Returns the grant's runtime every session under it installs.
    #[must_use]
    pub fn runtime(&self) -> &Arc<RuntimeEnv> {
        &self.runtime
    }

    /// The query's `DataFusion` spill directories created so far.
    fn spill_directories(&self) -> Vec<std::path::PathBuf> {
        self.spill_disk
            .as_ref()
            .map(LazySpillDisk::temp_dir_paths)
            .unwrap_or_default()
    }

    /// Removes the query's `DataFusion` spill directories now.
    ///
    /// `DataFusion` removes them only when the last `Arc<RuntimeEnv>` drops,
    /// and an upstream task context can hold the runtime after its query has
    /// ended. The query envelope that owns this execution calls this as it
    /// drops, so the directory ends with the query rather than trailing it.
    /// A holder that spills afterwards gets an IO error on a query that is
    /// already over; the runtime's own later cleanup ignores the missing path.
    /// Failures are logged, never raised, because this runs inside `Drop`.
    fn remove_spill_directories(&self) {
        for path in self.spill_directories() {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    %error,
                    path = %path.display(),
                    "Oracle query spill directory removal failed"
                ),
            }
        }
    }

    /// Returns the grant's memory view, the pool of [`Self::runtime`].
    #[must_use]
    pub fn memory_pool(&self) -> &Arc<dyn MemoryPool> {
        &self.runtime.memory_pool
    }

    /// Returns the ceiling the grant's memory view may grow to.
    #[must_use]
    pub const fn granted_memory_bytes(&self) -> usize {
        self.granted_memory_bytes
    }

    /// Returns the grant's `DataFusion` target partition count.
    #[must_use]
    pub const fn target_partitions(&self) -> usize {
        self.shape.target_partitions
    }

    /// Returns the session shape derived from this grant.
    #[must_use]
    pub const fn shape(&self) -> OracleSessionShape {
        self.shape
    }

    /// Applies this grant's shape and Oracle's fixed read options to `config`.
    #[must_use]
    pub fn configure(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> datafusion::execution::context::SessionConfig {
        self.shape.apply(config)
    }

    /// Builds one session under this grant: the Oracle session state for
    /// `config` (see [`OracleSessionTemplate::session`]), which plans and
    /// decodes, and the task context that executes its plans on the grant's
    /// runtime.
    ///
    /// The state keeps the template's process runtime; only the task context
    /// carries the grant's runtime, memory pool, and spill limit, and the task
    /// context is all execution reads. Rebuilding the state around the
    /// grant's runtime instead would re-register every built-in function on
    /// every query. Sessions that need upstream's distributed builder hooks
    /// compose [`Self::configure`] and [`Self::runtime`] themselves; every
    /// other session under a grant is built here.
    #[must_use]
    pub fn session(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> (
        datafusion::execution::SessionState,
        Arc<datafusion::execution::TaskContext>,
    ) {
        let state = OracleSessionTemplate::shared().session(self.configure(config));
        let task = Arc::new(
            datafusion::execution::TaskContext::from(&state)
                .with_runtime(Arc::clone(&self.runtime)),
        );
        (state, task)
    }

    /// Builds one execution [`datafusion::execution::TaskContext`] under this
    /// grant directly, without cloning `OracleSessionTemplate`'s
    /// `SessionState` or its built-in function registries.
    ///
    /// Already-built physical plans carry bound `Arc<ScalarUDF>`,
    /// `Arc<AggregateUDF>`, and `Arc<WindowUDF>` handles, so execution only
    /// needs the configured [`datafusion::execution::context::SessionConfig`]
    /// (preserving attached extensions such as `OracleExecutionLock`) and the
    /// grant's governed [`RuntimeEnv`]. Callers that plan SQL or decode
    /// `datafusion-proto` plans still use [`Self::session`].
    #[must_use]
    pub fn task_context(
        &self,
        config: datafusion::execution::context::SessionConfig,
    ) -> Arc<datafusion::execution::TaskContext> {
        Arc::new(datafusion::execution::TaskContext::new(
            None,
            OracleSessionTemplate::shared().session_id().to_owned(),
            self.configure(config),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
            Arc::clone(&self.runtime),
        ))
    }
}

/// Builds a finite spill-fair pool for a nested resource envelope.
///
/// A query now runs across many execution partitions. A first-come pool lets one
/// partition claim the whole envelope while its peers are starved into spilling
/// early. [`FairSpillPool`] divides the envelope evenly across live spillable
/// reservations, so each partition gets a predictable share and operators spill
/// only when the query as a whole is genuinely out of memory.
///
/// The caller must retain the outer [`BifrostResourceGovernor`] lease for at
/// least as long as this pool can be referenced. A zero limit is normalized to
/// one byte only for defensive construction; production admission never grants
/// a zero-byte envelope.
///
/// Oracle queries no longer use this: they share one governed root instead.
/// It remains for the fixtures that still need a standalone finite envelope.
#[cfg(test)]
#[must_use]
pub(crate) fn bounded_memory_pool(limit_bytes: usize) -> Arc<dyn MemoryPool> {
    tracked_pool(limit_bytes)
}

/// Builds the consumer-tracking spill-fair pool every Bifrost owner allocates from.
///
/// Tracking lets a refusal name the pod's largest holders.
fn tracked_pool(limit_bytes: usize) -> Arc<TrackConsumersPool<FairSpillPool>> {
    Arc::new(TrackConsumersPool::new(
        FairSpillPool::new(limit_bytes.max(1)),
        NonZeroUsize::new(16).unwrap_or(NonZeroUsize::MIN),
    ))
}

fn cap_positive(
    detected: usize,
    override_value: Option<usize>,
    name: &str,
) -> Result<usize, BifrostResourceError> {
    if detected == 0 {
        return Err(BifrostResourceError::Unavailable {
            detail: format!("no positive {name} bound was detected"),
        });
    }
    let resolved = override_value.map_or(detected, |value| value.min(detected));
    if resolved == 0 {
        return Err(BifrostResourceError::InvalidPlan {
            detail: format!("{name} override must be positive"),
        });
    }
    Ok(resolved)
}

/// Returns the poison raised when resource arithmetic overflows.
pub(crate) fn accounting_overflow() -> BifrostResourceError {
    BifrostResourceError::Poisoned {
        detail: "resource accounting overflow".to_owned(),
    }
}

/// Projects private root refusals onto the stable Scribe behavior boundary.
fn scribe_resource_error(error: BifrostResourceError) -> crate::contracts::ScribeError {
    match error {
        BifrostResourceError::Occupied { .. } => crate::contracts::ScribeError::IngestBusy {
            table: "memory".to_owned(),
        },
        error => crate::contracts::ScribeError::Internal {
            detail: error.to_string(),
        },
    }
}

fn detect_snapshot(
    scratch_root: &Path,
    memory_override: Option<usize>,
) -> Result<SystemResourceSnapshot, BifrostResourceError> {
    let (host_memory, host_source) = match host_memory() {
        Ok(detected) => (detected, ResourceSource::Host),
        Err(_) => (
            memory_override.ok_or_else(|| BifrostResourceError::Unavailable {
                detail: "host memory probe is unavailable; set \
                         WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES"
                    .to_owned(),
            })?,
            ResourceSource::Override,
        ),
    };
    let (memory_limit_bytes, memory_source) = (host_memory, host_source);
    let effective_cpu = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .map_err(|error| BifrostResourceError::Unavailable {
            detail: format!("available CPU detection failed: {error}"),
        })?;
    let cpu_source = ResourceSource::Host;
    let stats = statvfs(scratch_root).map_err(|error| BifrostResourceError::Unavailable {
        detail: format!("scratch filesystem inspection failed: {error}"),
    })?;
    let block_size = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    Ok(SystemResourceSnapshot {
        memory_limit_bytes,
        effective_cpu,
        scratch_capacity_bytes: stats
            .f_blocks
            .checked_mul(block_size)
            .ok_or_else(accounting_overflow)?,
        scratch_available_bytes: stats
            .f_bavail
            .checked_mul(block_size)
            .ok_or_else(accounting_overflow)?,
        memory_source,
        cpu_source,
    })
}

/// Reads the host's physical memory through `sysinfo`, the same way on
/// every supported platform.
///
/// # Errors
///
/// Returns [`BifrostResourceError::Unavailable`] when the operating system
/// reports no memory total.
fn host_memory() -> Result<usize, BifrostResourceError> {
    let system = System::new_with_specifics(
        RefreshKind::nothing().with_memory(MemoryRefreshKind::nothing().with_ram()),
    );
    usize::try_from(system.total_memory())
        .ok()
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| BifrostResourceError::Unavailable {
            detail: "host memory total is unavailable".to_owned(),
        })
}
