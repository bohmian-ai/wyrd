/// Sole issuer of Oracle query leases against the shared process root.
#[derive(Debug, Clone)]
pub struct OracleResources {
    governor: BifrostResourceGovernor,
    /// The one governed `DataFusion` root every query on this pod shares.
    ///
    /// Cloning this capability shares the same root, which is the point: two
    /// clones must not be able to hand out two independent memory envelopes.
    memory_root: Arc<GovernedMemoryRoot>,
    /// The pod's one spill owner every issued grant's runtime spills beneath;
    /// `None` issues memory-only runtimes.
    spill: Option<Arc<OracleSpillRuntime>>,
    /// Test-tier controller that makes one real query hold governed memory.
    ///
    /// It lives beside the root rather than inside it because it is not part of
    /// the governed accounting: it only borrows the next query's own view, so
    /// the bytes it holds are charged exactly as that query's own consumers
    /// would be.
    #[cfg(feature = "test-support")]
    memory_hold: Arc<OracleQueryMemoryHold>,
}

/// Test-tier controller that parks governed memory inside one real query view.
///
/// Journeys need a pod whose shared memory pool is genuinely occupied while a
/// second query arrives. Faking that with a counter would prove nothing about
/// the root, so this arms a byte count, and the next admitted query grows a
/// named reservation for it through the query view `DataFusion` itself would
/// use. Nothing here bypasses the governor.
#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
pub struct OracleQueryMemoryHold {
    /// Bytes the next admitted query must reserve, taken when it engages.
    armed: Mutex<Option<usize>>,
    /// Every engaged reservation, retained until the journey releases them.
    held: Mutex<Vec<MemoryReservation>>,
    /// Wakes a waiter once the reservation is live.
    reached: Notify,
    /// Set with `reached` so a waiter arriving afterwards still observes it.
    engaged: std::sync::atomic::AtomicBool,
    /// Parks the next admitted queries claim, in admission order.
    parks: Mutex<std::collections::VecDeque<Arc<OracleQueryPark>>>,
}

/// Test-tier park that holds one admitted query after its first batch frame.
///
/// Journeys need admitted queries that are provably running, having already
/// streamed rows, while a sibling fails and a third query waits. The query's
/// own frame loop parks here after emitting its first batch and, once the
/// journey resolves the park, either resumes or fails through a real refused
/// growth of its own admitted `DataFusion` pool. Nothing here bypasses the
/// governor or synthesizes the failure's error.
#[cfg(feature = "test-support")]
#[derive(Debug, Default)]
pub struct OracleQueryPark {
    /// Set once the query has emitted its first batch and parked.
    entered: std::sync::atomic::AtomicBool,
    /// Wakes a waiter once the query parks.
    entered_signal: Notify,
    /// The journey's resolution: `Some(true)` exhausts, `Some(false)` resumes.
    resolution: Mutex<Option<bool>>,
    /// Wakes the parked query once a resolution is set.
    resolved: Notify,
}

#[cfg(feature = "test-support")]
impl OracleQueryPark {
    /// Waits until the claiming query has emitted rows and parked.
    pub async fn wait_entered(&self) {
        loop {
            let entered = self.entered_signal.notified();
            if self.entered.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            entered.await;
        }
    }

    /// Resumes the parked query so it drains to its ordinary terminal.
    pub fn resume(&self) {
        self.resolve(false);
    }

    /// Fails the parked query's next allocation against its own admitted pool.
    pub fn exhaust(&self) {
        self.resolve(true);
    }

    /// Records one resolution and wakes the parked query.
    fn resolve(&self, exhaust: bool) {
        if let Ok(mut resolution) = self.resolution.lock() {
            *resolution = Some(exhaust);
        }
        self.resolved.notify_waiters();
    }

    /// Parks the calling query until resolved and returns whether to exhaust.
    ///
    /// Called once by the query's frame loop after its first batch frame.
    /// A poisoned resolution lock resumes the query rather than parking it
    /// forever.
    pub async fn park(&self) -> bool {
        self.entered
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.entered_signal.notify_waiters();
        loop {
            let resolved = self.resolved.notified();
            match self.resolution.lock().map(|resolution| *resolution) {
                Ok(Some(exhaust)) => return exhaust,
                Ok(None) => {}
                Err(_) => return false,
            }
            resolved.await;
        }
    }
}

#[cfg(feature = "test-support")]
impl OracleQueryMemoryHold {
    /// Arms the next admitted query to hold exactly `bytes` of governed memory.
    pub fn arm(&self, bytes: usize) {
        self.engaged
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut armed) = self.armed.lock() {
            *armed = Some(bytes);
        }
    }

    /// Grows and retains the armed reservation through one query's own view.
    ///
    /// Called once from admission with the view that query will execute
    /// against. A refusal leaves the hold disarmed and unsignalled, so a
    /// journey that armed more than the root can cover fails at its wait rather
    /// than silently proceeding against an unoccupied root.
    fn engage(&self, pool: &Arc<dyn MemoryPool>) {
        let Ok(mut armed) = self.armed.lock() else {
            return;
        };
        let Some(bytes) = armed.take() else {
            return;
        };
        drop(armed);
        let reservation = MemoryConsumer::new("oracle-test-memory-hold").register(pool);
        if reservation.try_grow(bytes).is_err() {
            return;
        }
        if let Ok(mut held) = self.held.lock() {
            held.push(reservation);
        }
        self.engaged
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.reached.notify_waiters();
    }

    /// Arms the next admitted query without a park to park after its first batch.
    ///
    /// Parks are claimed in admission order, so arming two parks the next two
    /// admitted queries in the order they are admitted.
    pub fn park_next_after_rows(&self) -> Arc<OracleQueryPark> {
        let park = Arc::new(OracleQueryPark::default());
        if let Ok(mut parks) = self.parks.lock() {
            parks.push_back(Arc::clone(&park));
        }
        park
    }

    /// Claims the oldest armed park for the query being admitted, if any.
    fn claim_park(&self) -> Option<Arc<OracleQueryPark>> {
        self.parks.lock().ok()?.pop_front()
    }

    /// Waits until an admitted query is holding the armed reservation.
    pub async fn wait_engaged(&self) {
        while !self.engaged.load(std::sync::atomic::Ordering::SeqCst) {
            self.reached.notified().await;
        }
    }

    /// Drops every retained reservation, returning their bytes to the shared root.
    pub fn release(&self) {
        if let Ok(mut held) = self.held.lock() {
            held.clear();
        }
        self.engaged
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Most residual footers one shutdown warning lists individually.
const RESIDUAL_FOOTER_SAMPLE: usize = 32;

impl OracleResources {
    /// The process workload manager every query is admitted through and
    /// whose CPU lanes it executes on.
    pub fn workloads(&self) -> &wyrd_runtime::resources::WorkloadManager {
        self.governor.inner.process.workloads()
    }

    /// The Oracle capability of a test composition with 1 GiB of memory and
    /// scratch, shared by the cache and spill unit tests.
    ///
    /// # Panics
    ///
    /// Panics when the composition omits Oracle, which cannot happen for the
    /// fixed role set it requests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_test() -> Self {
        BifrostRuntimeResources::composed_for_test(1 << 30, 1 << 30, [BifrostRole::Oracle])
            .oracle()
            .expect("the composed test roles include Oracle")
    }

    /// Returns this pod's Oracle partition sizing.
    ///
    /// Planning caps a query by [`OraclePartitioning::target_partitions`],
    /// narrows it to what the query scans with
    /// [`OraclePartitioning::scan_partitions`], and hands the result to
    /// admission, so planning and execution agree without a second derivation.
    #[must_use]
    pub fn oracle_partitioning(&self) -> OraclePartitioning {
        self.governor.plan().oracle_partitioning()
    }

    /// Returns the shared process resource-health lifecycle signal.
    #[must_use]
    pub fn health(&self) -> BifrostResourceHealth {
        self.governor.inner.health.clone()
    }
    /// Returns the aggregate bytes every consumer holds in the pod's one pool.
    ///
    /// This is the shared figure, not one query's: it proves concurrent
    /// consumers compete beneath one envelope rather than beside it, and it
    /// includes infallible overshoot, so it reads zero only once every Oracle,
    /// Forge, and Scribe follower reservation has been released.
    #[must_use]
    pub fn shared_memory_reserved(&self) -> usize {
        self.memory_root.reserved()
    }

    /// Settles this Oracle owner's retained resources at shutdown.
    ///
    /// Runs after admission and workers drained. `storage`'s Oracle caches
    /// are fenced and released first, then the shared root's region depot is
    /// retired, freeing every parked buffer, and footers those drops released
    /// are swept last. Every fence holds afterwards: a late scan cannot
    /// refill a cache, and a buffer a borrower still holds frees directly on
    /// its last drop instead of parking. A footer a borrower still holds
    /// stays charged after its last drop until the next footer sweep, so a
    /// settlement that must read zero after that drop calls
    /// [`crate::storage::BifrostStorage::sweep_released_footers`] (or this
    /// method again) first. Live borrowers keep their charges; nothing is
    /// force-freed. Idempotent.
    pub fn retire(&self, storage: &crate::storage::BifrostStorage) {
        storage.release_oracle_caches();
        self.memory_root.region_depot().retire();
        storage.sweep_released_footers();
    }

    /// Logs a nonzero shutdown settlement so its residual names what still
    /// holds it: the settlement sampled `before` retirement and after it,
    /// the shared pool's largest consumers, and each footer `storage` still
    /// charges as `(bytes, strong_count)`, the charged list's own handle
    /// counting one (first [`RESIDUAL_FOOTER_SAMPLE`] footers, plus totals).
    /// A settlement that retains no byte after retirement logs one `INFO`
    /// line with `remaining_bytes = 0` and each settled component, so a clean
    /// shutdown leaves positive evidence rather than an absent warning.
    /// Reads only; releases nothing.
    pub fn warn_settlement_residual(
        &self,
        before: &Result<OracleSettlementSample, BifrostResourceError>,
        storage: &crate::storage::BifrostStorage,
    ) {
        let after = self.settlement();
        if let Ok(sample) = &after
            && sample.retained_bytes() == 0
        {
            tracing::info!(
                remaining_bytes = sample.retained_bytes(),
                query_bytes = sample.query_bytes,
                parked_bytes = sample.parked_bytes,
                cached_bytes = sample.cached_bytes,
                pinned_bytes = sample.pinned_bytes,
                allocator_committed_bytes = sample.allocator_committed_bytes,
                root_reserved_bytes = sample.root_reserved_bytes,
                "Oracle shutdown settlement released every byte"
            );
            return;
        }
        let footers = storage.charged_footers();
        let charged_footer_bytes: usize = footers.iter().map(|(bytes, _)| bytes).sum();
        let sampled = &footers[..footers.len().min(RESIDUAL_FOOTER_SAMPLE)];
        tracing::warn!(
            ?before,
            ?after,
            charged_footers = footers.len(),
            charged_footer_bytes,
            footer_bytes_and_strong_counts = ?sampled,
            top_consumers = %self.memory_root.report_top(5),
            "Oracle shutdown settlement retained bytes"
        );
    }

    /// Publishes [`Self::settlement`] as `bifrost_oracle_local_bytes` gauges
    /// with closed `kind` labels `query_used`, `parked`, `cached`, `pinned`,
    /// `allocator_committed`, and `root_reserved`. Callers publish after
    /// capacity changes and at shutdown; a poisoned snapshot is logged and
    /// leaves the gauges stale.
    pub fn publish_settlement(&self) {
        let sample = match self.settlement() {
            Ok(sample) => sample,
            Err(error) => {
                tracing::error!(%error, "Oracle settlement gauges unavailable");
                return;
            }
        };
        let as_f64 = |bytes: usize| bytes.to_f64().unwrap_or(f64::MAX);
        metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "query_used")
            .set(as_f64(sample.query_bytes));
        metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "parked")
            .set(as_f64(sample.parked_bytes));
        metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "cached")
            .set(as_f64(sample.cached_bytes));
        metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "pinned")
            .set(as_f64(sample.pinned_bytes));
        metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "allocator_committed")
            .set(as_f64(sample.allocator_committed_bytes));
        metrics::gauge!("bifrost_oracle_local_bytes", "kind" => "root_reserved")
            .set(as_f64(sample.root_reserved_bytes));
    }

    /// Samples this Oracle owner's memory, each field from its own owner.
    ///
    /// Nothing is derived by subtracting one owner from another, so a Forge
    /// or Scribe reservation in the shared root never hides an Oracle cache
    /// charge. Lease charges read as cached while the region depot is live
    /// and as pinned once [`Self::retire`] fenced it, because retirement
    /// empties every cache and leaves only borrower-held charges.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the governor ledger or the query-view
    /// registry is untrustworthy.
    pub fn settlement(&self) -> Result<OracleSettlementSample, BifrostResourceError> {
        let (lease_bytes, allocator_committed_bytes) = {
            let state = self.governor.lock_state()?;
            (state.oracle_lease_bytes, state.decode_depot_reserved_bytes)
        };
        let depot = self.memory_root.region_depot();
        let (cached_bytes, pinned_bytes) = if depot.is_retired() {
            (0, lease_bytes)
        } else {
            (lease_bytes, 0)
        };
        Ok(OracleSettlementSample {
            query_bytes: self.memory_root.oracle_query_reserved()?,
            parked_bytes: depot.parked_bytes(),
            cached_bytes,
            pinned_bytes,
            allocator_committed_bytes,
            root_reserved_bytes: self.shared_memory_reserved(),
        })
    }

    /// Returns the cooperative maximum the shared memory pool arbitrates.
    #[must_use]
    pub fn shared_memory_limit(&self) -> usize {
        self.memory_root.limit_bytes()
    }

    /// Captures the Oracle slot-and-scratch epoch before an admission attempt.
    #[must_use]
    pub fn capacity_epoch(&self) -> u64 {
        self.governor.oracle_capacity_epoch()
    }

    /// Waits until a slot or scratch return, or poison, advances the Oracle capacity epoch.
    ///
    /// Waiting never grants capacity. A queued Oracle leader uses this to learn
    /// that a follower or sibling query returned slot units or scratch, then
    /// re-runs its own scheduler; it must never treat a wake as an admission.
    /// Query-memory growth and shrink do not advance this epoch because Oracle
    /// admission never refuses on resident query memory.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when root accounting becomes
    /// untrustworthy before or during the wait.
    pub async fn wait_for_capacity_change(
        &self,
        observed_epoch: u64,
    ) -> Result<u64, BifrostResourceError> {
        self.governor
            .wait_for_oracle_capacity_change(observed_epoch)
            .await
    }

    /// Returns aggregate slot units currently held across leaders and followers.
    ///
    /// Reports zero when the shared ledger is poisoned, which is the same
    /// degradation admission already applies: a poisoned ledger refuses every
    /// acquisition, so an optimistic reading cannot admit work.
    #[must_use]
    pub fn live_slot_units(&self) -> u64 {
        self.governor
            .lock_state()
            .map_or(0, |state| u64::from(state.oracle_active_queries()))
    }

    /// Returns the immutable pod-local class split this capability admits under.
    #[must_use]
    pub fn class_split(&self) -> OracleClassSplit {
        self.governor.oracle_class_split()
    }

    /// Publishes the boot-derived class split for every capability on this root.
    ///
    /// Boot calls this once after local configuration and any approved
    /// calibration profile have resolved. A second call is a no-op and returns
    /// the already published split, so composition can never install two
    /// competing local capacities.
    pub fn install_class_split(&self, split: OracleClassSplit) -> OracleClassSplit {
        self.governor.install_oracle_class_split(split)
    }

    /// Returns the fixed-purpose Oracle metadata admission capability.
    #[must_use]
    pub fn metadata(&self) -> OracleMetadataResources {
        OracleMetadataResources {
            governor: self.governor.clone(),
        }
    }

    /// Atomically acquires one exact query envelope alongside compatible owners.
    ///
    /// Slot units are additive and analytical admission preserves one
    /// interactive quantum. The returned query owns a bounded `DataFusion`
    /// pool and a spill limit; it charges no disk.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when slot units or the
    /// protected interactive reserve cannot cover the exact request. Returns
    /// [`BifrostResourceError::InvalidPlan`] for zero, overflowing, inactive,
    /// or invalid partition demand, and a poison error for divergent root
    /// accounting. No root counter changes on refusal.
    pub fn try_acquire_query(
        &self,
        request: OracleResourceRequest,
    ) -> Result<OracleQueryResources, BifrostResourceError> {
        let resources =
            self.governor
                .try_acquire_oracle(request, &self.memory_root, self.spill.as_deref())?;
        #[cfg(feature = "test-support")]
        let resources = {
            let mut resources = resources;
            self.memory_hold.engage(resources.execution().memory_pool());
            resources.park = self.memory_hold.claim_park();
            resources
        };
        Ok(resources)
    }

    /// Returns this pod's active Oracle spill child, when it can spill.
    ///
    /// Spill evidence asserts that a query's temporary files landed inside
    /// this node's own disposable child and nowhere else.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn spill_path(&self) -> Option<&Path> {
        self.spill.as_deref().map(OracleSpillRuntime::spill_path)
    }

    /// Returns the test-tier controller that parks memory in one query view.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn memory_hold(&self) -> Arc<OracleQueryMemoryHold> {
        Arc::clone(&self.memory_hold)
    }

    /// Captures exact live ownership for inspection and cleanup assertions.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when a trustworthy live
    /// snapshot is unavailable.
    pub fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.governor.snapshot()
    }

    /// Reports whether `other` was issued from this exact process root.
    #[must_use]
    pub fn shares_root_with(&self, other: &BifrostRoleResources) -> bool {
        Arc::ptr_eq(&self.governor.inner, &other.governor.inner)
    }
}

/// Forge rewrite memory capability backed by the shared process root.
///
/// Every managed rewrite attempt draws its `DataFusion` pool from here, so
/// Forge competes for the same shared cap Scribe, Oracle, and transport hold
/// instead of reserving an estimated share in advance.
#[derive(Debug, Clone)]
pub struct ForgeResources {
    /// The pod's one governed pool every Forge rewrite grows through.
    memory_root: Arc<GovernedMemoryRoot>,
    /// The process scratch ledger every written Forge spill byte is charged
    /// to, shared with Oracle spill and hosted verification workspaces.
    scratch: wyrd_runtime::resources::ByteLedger,
    /// The process workload manager every rewrite is admitted through and
    /// whose CPU lanes it executes on.
    workloads: wyrd_runtime::resources::WorkloadManager,
}

impl ForgeResources {
    /// The process workload manager every rewrite is admitted through and
    /// whose CPU lanes it executes on.
    #[must_use]
    pub const fn workloads(&self) -> &wyrd_runtime::resources::WorkloadManager {
        &self.workloads
    }

    /// The process scratch ledger Forge spill is charged to.
    #[must_use]
    pub fn scratch(&self) -> &wyrd_runtime::resources::ByteLedger {
        &self.scratch
    }

    /// Issues one rewrite attempt's pool over the shared memory pool.
    ///
    /// The view's ceiling is the shared cap itself: Forge has no independent
    /// finite budget. Fallible growth refuses when the shared cap is full, so
    /// spillable operators spill and non-spillable ones fail only this
    /// attempt. Infallible growth above the cap is accounted as headroom and
    /// returned when the consumer shrinks or drops.
    #[must_use]
    pub fn rewrite_memory_pool(&self) -> Arc<dyn MemoryPool> {
        self.memory_root.query_view(
            MemoryHolder::Forge,
            self.memory_root.limit_bytes(),
            &Arc::new(AtomicUsize::new(0)),
        )
    }

    /// Captures exact live ownership across every role sharing this root.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when a trustworthy live
    /// snapshot is unavailable.
    pub fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        self.memory_root.governor.snapshot()
    }

    /// Fills every free byte of the shared root through one Forge view.
    ///
    /// Test-tier pressure for journeys proving a refused Forge growth fails
    /// only its attempt: the reservation is grown fallibly in halving chunks
    /// until one byte more is refused, so the root is exactly full and every
    /// later fallible growth on any role sharing it is refused. Dropping the
    /// returned reservation returns the bytes.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn occupy_root_for_test(&self) -> MemoryReservation {
        let reservation =
            MemoryConsumer::new("forge-test-root-occupant").register(&self.rewrite_memory_pool());
        let mut chunk = self.memory_root.limit_bytes();
        while chunk > 0 {
            if reservation.try_grow(chunk).is_err() {
                chunk /= 2;
            }
        }
        reservation
    }
}

#[derive(Debug)]
struct ResourceGovernorInner {
    plan: ResourcePlan,
    /// Immutable pod-local Oracle class split, installed once during boot.
    ///
    /// Boot installs the split derived from configuration or an approved
    /// calibration profile; every capability cloned from this root therefore
    /// reads one value. Callers that never install fall back to the plan's own
    /// derivation so focused tests and inspection paths stay consistent.
    oracle_class_split: OnceLock<OracleClassSplit>,
    sources: ResolvedResourceSources,
    state: Mutex<ResourceState>,
    /// Lost-wakeup-safe notification paired with `ResourceState::oracle_capacity_epoch`.
    oracle_capacity_changed: Notify,
    /// The process plan every non-Bifrost capability charges too; the
    /// governor's whole governed total is one charge on its memory ledger.
    process: wyrd_runtime::resources::ProcessResources,
    /// Lock-free first-poison signal observed by application supervision.
    health: BifrostResourceHealth,
    /// Lazily initialized shared cross-query decode buffer depot governed by
    /// this root's memory cap and automatically trimmed on pool pressure.
    decode_depot: OnceLock<DecodeBufferDepot>,
    /// Atomic mirror of `ResourceState::decode_depot_reserved_bytes` for
    /// lock-free `DecodeBufferDepot::reserved_bytes()` and fast-path
    /// activation checks (zero strong back-reference, preventing `Arc` cycles).
    decode_depot_reserved_bytes: AtomicUsize,
    /// Pre-registered `metrics` handles for role-memory lifecycle transitions.
    memory_metrics: OnceLock<MemoryTransitionMetrics>,
    /// Weak registry of live [`GovernedMemoryView`] query pools attached to
    /// this governor root so resident caches can atomically hand off a query
    /// [`MemoryReservation`] to a [`MetadataReservation`] on the same ledger
    /// without a transient `2x` reservation or uncharged window.
    query_views: Mutex<Vec<Weak<GovernedMemoryView>>>,
    /// Weak diagnostic handle to the shared governed memory root.
    oracle_depot_observer: OnceLock<Weak<GovernedMemoryRoot>>,
}

impl Drop for ResourceGovernorInner {
    fn drop(&mut self) {
        if let Some(depot) = self.decode_depot.get() {
            depot.inner.recycler.set_max_retained_bytes(0);
        }
    }
}

/// Resolves the server headroom and the one shared Bifrost cap.
///
/// The cap is `process limit - server minimum`, optionally lowered by an
/// operator. The server minimum may only rise above
/// [`DEFAULT_SERVER_MEMORY_MIN_BYTES`] and the operator cap may only fall, so
/// neither setting can raise the cap above what the process limit leaves.
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] when the server minimum is
/// below the default, when it leaves no Bifrost memory, or when the operator
/// cap is zero or exceeds `process limit - server minimum`. Nothing clamps: a
/// setting the pod cannot honour refuses boot.
fn shared_memory_cap(
    memory_limit_bytes: usize,
    server_memory_min_bytes: Option<usize>,
    bifrost_memory_limit_bytes: Option<usize>,
) -> Result<(usize, usize), BifrostResourceError> {
    let server_min = server_memory_min_bytes.unwrap_or(DEFAULT_SERVER_MEMORY_MIN_BYTES);
    if server_min < DEFAULT_SERVER_MEMORY_MIN_BYTES {
        return Err(BifrostResourceError::InvalidPlan {
            detail: format!(
                "server memory minimum {server_min} is below {DEFAULT_SERVER_MEMORY_MIN_BYTES}"
            ),
        });
    }
    let available = memory_limit_bytes
        .checked_sub(server_min)
        .filter(|available| *available > 0)
        .ok_or_else(|| BifrostResourceError::InvalidPlan {
            detail: format!(
                "process memory {memory_limit_bytes} leaves no Bifrost memory above the \
                 {server_min}-byte server minimum"
            ),
        })?;
    let cap = match bifrost_memory_limit_bytes {
        None => available,
        Some(cap) if cap > 0 && cap <= available => cap,
        Some(cap) => {
            return Err(BifrostResourceError::InvalidPlan {
                detail: format!(
                    "Bifrost memory limit {cap} must be positive and at most the {available} \
                     bytes process memory {memory_limit_bytes} leaves above the \
                     {server_min}-byte server minimum"
                ),
            });
        }
    };
    Ok((server_min, cap))
}

/// Resolves the disposable scratch budget and the availability it was cut from.
///
/// The configured limit never raises detected capacity, and the filesystem
/// floor is reserved before anything is offered, so a full disk yields zero
/// rather than a negative figure. Oracle cannot plan against zero disposable
/// scratch, so that combination refuses the plan here instead of failing at
/// the first spill. The second returned figure is the post-floor availability
/// the caller records as the plan's scratch source evidence.
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] when availability cannot
/// preserve the filesystem floor, or when Oracle is enabled and no disposable
/// scratch remains after it.
fn scratch_budget(
    snapshot: &SystemResourceSnapshot,
    policy: &BifrostResourcePolicy,
) -> Result<(u64, u64), BifrostResourceError> {
    let configured_scratch = policy
        .scratch_limit_bytes
        .map_or(snapshot.scratch_capacity_bytes, |limit| {
            limit.min(snapshot.scratch_capacity_bytes)
        });
    let available_after_floor = snapshot
        .scratch_available_bytes
        .checked_sub(MIN_SCRATCH_FREE_BYTES)
        .ok_or_else(|| BifrostResourceError::InvalidPlan {
            detail: format!(
                "scratch availability {} cannot preserve filesystem floor {MIN_SCRATCH_FREE_BYTES}",
                snapshot.scratch_available_bytes
            ),
        })?;
    let scratch_limit_bytes = configured_scratch.min(available_after_floor);
    if policy.roles.contains(&BifrostRole::Oracle) && scratch_limit_bytes == 0 {
        return Err(BifrostResourceError::InvalidPlan {
            detail: "Oracle requires positive disposable scratch after the filesystem floor"
                .to_owned(),
        });
    }
    Ok((scratch_limit_bytes, available_after_floor))
}

impl BifrostResourceGovernor {
    /// Constructs the governor from deterministic inputs and checked policy.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] when an override inflates a
    /// detected resource, weakens a minimum floor, or checked plan arithmetic
    /// cannot fit every enabled role.
    pub(crate) fn from_snapshot(
        snapshot: SystemResourceSnapshot,
        policy: BifrostResourcePolicy,
    ) -> Result<Self, BifrostResourceError> {
        if snapshot.memory_limit_bytes == 0 {
            return Err(BifrostResourceError::Unavailable {
                detail: "no positive memory bound was detected".to_owned(),
            });
        }
        let memory_limit_bytes = cap_positive(
            snapshot.memory_limit_bytes,
            policy.process_memory_limit_bytes,
            "process memory",
        )?;
        let effective_cpu = cap_positive(snapshot.effective_cpu, policy.effective_cpu, "CPU")?;
        let scribe_workers = ScribeWorkers::resolve(effective_cpu, policy.scribe_workers);
        let oracle_query_slot_limit = policy.oracle_query_slot_limit;
        let oracle_partition_scan_bytes = match policy.oracle_partition_scan_bytes {
            Some(0) => {
                return Err(BifrostResourceError::InvalidPlan {
                    detail: "Oracle partition scan bytes must be positive".to_owned(),
                });
            }
            configured => configured.unwrap_or(ORACLE_PARTITION_SCAN_BYTES),
        };
        let (server_memory_min_bytes, managed_memory_bytes) = shared_memory_cap(
            memory_limit_bytes,
            policy.server_memory_min_bytes,
            policy.bifrost_memory_limit_bytes,
        )?;
        let (scratch_limit_bytes, available_after_floor) = scratch_budget(&snapshot, &policy)?;
        drop(policy.scratch_root);
        // The process ceiling is the detected memory limit; the process
        // ledger is everything above the measured server baseline, which is
        // the headroom pressure never charges. The Bifrost cap equals the
        // ledger unless an operator lowered it.
        let process = wyrd_runtime::resources::ProcessResources::with_ceiling(
            NonZeroUsize::new(effective_cpu).ok_or_else(accounting_overflow)?,
            u64::try_from(memory_limit_bytes).map_err(|_| accounting_overflow())?,
            u64::try_from(memory_limit_bytes - server_memory_min_bytes)
                .map_err(|_| accounting_overflow())?,
            scratch_limit_bytes,
        );
        process.workloads().set_local_cap(
            wyrd_runtime::resources::Workload::Bifrost,
            u64::try_from(managed_memory_bytes).map_err(|_| accounting_overflow())?,
        );
        let root = Self {
            inner: Arc::new(ResourceGovernorInner {
                plan: ResourcePlan {
                    memory_limit_bytes,
                    effective_cpu,
                    oracle_query_slot_limit,
                    oracle_partition_scan_bytes,
                    server_memory_min_bytes,
                    managed_memory_bytes,
                    scribe_enabled: policy.roles.contains(&BifrostRole::Scribe),
                    oracle_enabled: policy.roles.contains(&BifrostRole::Oracle),
                    forge_enabled: policy.roles.contains(&BifrostRole::Forge),
                    scratch_limit_bytes,
                    scribe_workers,
                },
                sources: ResolvedResourceSources {
                    memory: if policy
                        .process_memory_limit_bytes
                        .is_some_and(|limit| limit <= snapshot.memory_limit_bytes)
                    {
                        ResourceSource::Override
                    } else {
                        snapshot.memory_source
                    },
                    cpu: if policy
                        .effective_cpu
                        .is_some_and(|limit| limit <= snapshot.effective_cpu)
                    {
                        ResourceSource::Override
                    } else {
                        snapshot.cpu_source
                    },
                    scratch: if policy.scratch_limit_bytes.is_some_and(|limit| {
                        limit <= snapshot.scratch_capacity_bytes && limit <= available_after_floor
                    }) {
                        ResourceSource::Override
                    } else {
                        ResourceSource::Filesystem
                    },
                },
                oracle_class_split: OnceLock::new(),
                state: Mutex::new(ResourceState::charging(&process)),
                oracle_capacity_changed: Notify::new(),
                process,
                health: BifrostResourceHealth::default(),
                decode_depot: OnceLock::new(),
                decode_depot_reserved_bytes: AtomicUsize::new(0),
                memory_metrics: OnceLock::new(),
                query_views: Mutex::new(Vec::new()),
                oracle_depot_observer: OnceLock::new(),
            }),
        };
        root.record_plan_metrics();
        Ok(root)
    }

    /// Publishes immutable server-headroom, shared-cap, and scratch gauges.
    fn record_plan_metrics(&self) {
        let plan = self.plan();
        let planned = [
            ("server", "memory", plan.server_memory_min_bytes),
            ("bifrost", "memory", plan.managed_memory_bytes),
        ];
        for (role, resource, bytes) in planned {
            metrics::gauge!(
                "bifrost_resource_planned_bytes",
                "role" => role,
                "resource" => resource
            )
            .set(bytes.to_f64().unwrap_or(f64::MAX));
        }
        metrics::gauge!(
            "bifrost_resource_planned_bytes",
            "role" => "shared",
            "resource" => "scratch"
        )
        .set(plan.scratch_limit_bytes.to_f64().unwrap_or(f64::MAX));
    }

    /// Returns the immutable boot resource calculation.
    #[must_use]
    pub fn plan(&self) -> ResourcePlan {
        self.inner.plan
    }

    /// Returns the portable source selected for each resource dimension.
    #[must_use]
    pub fn sources(&self) -> ResolvedResourceSources {
        self.inner.sources
    }

    /// Captures exact live shared-cap ownership and its attribution.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the shared lock or prior
    /// accounting failure makes a trustworthy snapshot unavailable.
    pub fn snapshot(&self) -> Result<ResourceSnapshot, BifrostResourceError> {
        let state = self.lock_state()?;
        self.validate_scribe_reconciliation(&state)?;
        let plan = self.plan();
        Ok(ResourceSnapshot {
            plan,
            governed_memory_used_bytes: state.governed_total(),
            scribe_memory_used_bytes: state.held(MemoryHolder::Scribe),
            oracle_memory_used_bytes: if plan.oracle_enabled {
                state
                    .held(MemoryHolder::Oracle)
                    .saturating_add(state.decode_depot_reserved_bytes)
            } else {
                state.held(MemoryHolder::Oracle)
            },
            forge_memory_used_bytes: state.held(MemoryHolder::Forge),
            transport_memory_used_bytes: state.held(MemoryHolder::Transport),
            oracle_active_queries: state.oracle_active_queries(),
            oracle_interactive_queries: state.oracle_interactive_queries,
            oracle_analytical_queries: state.oracle_analytical_queries,
            oracle_query_memory_used_bytes: state.oracle_query_memory_used_bytes,
            infallible_headroom_bytes: state.infallible_headroom_bytes,
            oracle_query_active: state.oracle_active_queries() > 0,
        })
    }

    /// Captures closed Scribe attribution after validating it against role use.
    ///
    /// # Errors
    ///
    /// Returns a poison error when category, shard, or generation attribution
    /// does not reconcile exactly to live Scribe ownership.
    #[cfg(test)]
    pub(crate) fn attribution_snapshot(
        &self,
    ) -> Result<ResourceAttributionSnapshot, BifrostResourceError> {
        let state = self.lock_state()?;
        self.validate_scribe_reconciliation(&state)?;
        Ok(ResourceAttributionSnapshot {
            category_bytes: state.scribe_category_bytes,
            shard_bytes: state.scribe_shard_bytes.clone(),
        })
    }

    /// Validates every Scribe attribution projection against root role use.
    ///
    /// # Errors
    ///
    /// Returns a poison error when checked totals overflow or any attribution
    /// projection diverges from the authoritative role counters.
    fn validate_scribe_reconciliation(
        &self,
        state: &ResourceState,
    ) -> Result<(), BifrostResourceError> {
        let category_total = state
            .scribe_category_bytes
            .iter()
            .try_fold(0usize, |total, bytes| {
                total.checked_add(*bytes).ok_or_else(accounting_overflow)
            })?;
        let shard_total = state
            .scribe_shard_bytes
            .values()
            .try_fold(0usize, |total, bytes| {
                total.checked_add(*bytes).ok_or_else(accounting_overflow)
            })?;
        let held_total = state
            .held_bytes
            .iter()
            .try_fold(state.decode_depot_reserved_bytes, |total, bytes| {
                total.checked_add(*bytes).ok_or_else(accounting_overflow)
            })?;
        let plan = self.plan();
        let scribe = state.held(MemoryHolder::Scribe);
        if category_total != scribe
            || shard_total > scribe
            || held_total > plan.managed_memory_bytes
        {
            // Emit the operands: which of the identities broke is the whole
            // diagnosis, and it is unrecoverable from the error string.
            tracing::error!(
                category_total,
                shard_total,
                held_total,
                scribe_memory_used_bytes = scribe,
                managed_memory_bytes = plan.managed_memory_bytes,
                "Scribe root attribution does not reconcile to live ownership"
            );
            self.inner
                .health
                .poison(BifrostResourcePoisonReason::Accounting);
            self.notify_oracle_capacity();
            return Err(BifrostResourceError::Poisoned {
                detail: "Scribe root attribution does not reconcile to live ownership".to_owned(),
            });
        }
        Ok(())
    }

    /// Emits the single allocator's bounded plan and live-ownership gauges.
    ///
    /// Labels use closed resource/role domains and never include tenant,
    /// table, query, path, or deployment identity.
    ///
    /// # Errors
    ///
    /// Returns a poison error when a trustworthy live snapshot is unavailable.
    pub(crate) fn emit_metrics(&self) -> Result<(), BifrostResourceError> {
        let snapshot = self.snapshot()?;
        let as_f64 = |bytes: usize| bytes.to_f64().unwrap_or(f64::MAX);
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "managed")
            .set(as_f64(snapshot.plan.managed_memory_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "governed_used")
            .set(as_f64(snapshot.governed_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "scribe_used")
            .set(as_f64(snapshot.scribe_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "oracle_used")
            .set(as_f64(snapshot.oracle_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "forge_used")
            .set(as_f64(snapshot.forge_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "transport_used")
            .set(as_f64(snapshot.transport_memory_used_bytes));
        metrics::gauge!("bifrost_resource_memory_bytes", "kind" => "infallible_headroom")
            .set(as_f64(snapshot.infallible_headroom_bytes));
        metrics::gauge!("bifrost_resource_scratch_bytes", "kind" => "total").set(
            snapshot
                .plan
                .scratch_limit_bytes
                .to_f64()
                .unwrap_or(f64::MAX),
        );
        Ok(())
    }

    /// Atomically admits one Scribe owner and its complete attribution tuple.
    ///
    /// # Errors
    ///
    /// Returns a typed root refusal with no mutation when capacity or checked
    /// attribution arithmetic cannot accept the request.
    fn try_acquire_scribe_memory(
        &self,
        request: ScribeMemoryRequest,
        ingress_limit_bytes: Option<usize>,
    ) -> Result<ScribeMemoryLease, BifrostResourceError> {
        let mut state = self.lock_state()?;
        let plan = self.plan();
        if !plan.scribe_enabled {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Scribe resources requested while the role is inactive".to_owned(),
            });
        }
        let next = state
            .held(MemoryHolder::Scribe)
            .checked_add(request.bytes)
            .ok_or_else(accounting_overflow)?;
        let category_index = request.category as usize;
        let next_category = state.scribe_category_bytes[category_index]
            .checked_add(request.bytes)
            .ok_or_else(accounting_overflow)?;
        let next_shard = request
            .shard
            .map(|shard| {
                state
                    .scribe_shard_bytes
                    .get(&shard)
                    .copied()
                    .unwrap_or_default()
                    .checked_add(request.bytes)
                    .ok_or_else(accounting_overflow)
            })
            .transpose()?;
        if ingress_limit_bytes.is_some_and(|limit| next > limit) {
            self.record_memory_transition(
                MemoryHolder::Scribe,
                MemoryTransitionResult::Refused,
                state.held(MemoryHolder::Scribe),
            );
            return Err(BifrostResourceError::Occupied {
                detail: "Scribe request exceeds the ingress sublimit".to_owned(),
            });
        }
        self.charge_locked(&mut state, MemoryHolder::Scribe, request.bytes)?;
        state.scribe_category_bytes[category_index] = next_category;
        if let (Some(shard), Some(bytes)) = (request.shard, next_shard) {
            state.scribe_shard_bytes.insert(shard, bytes);
        }
        self.record_memory_transition(MemoryHolder::Scribe, MemoryTransitionResult::Acquired, next);
        Ok(ScribeMemoryLease {
            root: self.clone(),
            bytes: request.bytes,
            category: request.category,
            shard: request.shard,
            released: false,
        })
    }

    /// Returns the Oracle slot-and-scratch epoch from the authoritative lock.
    fn oracle_capacity_epoch(&self) -> u64 {
        self.inner
            .state
            .lock()
            .map_or(u64::MAX, |state| state.oracle_capacity_epoch)
    }

    /// Waits for a strictly newer Oracle capacity epoch without granting capacity.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the root becomes untrustworthy.
    async fn wait_for_oracle_capacity_change(
        &self,
        observed_epoch: u64,
    ) -> Result<u64, BifrostResourceError> {
        loop {
            let notified = self.inner.oracle_capacity_changed.notified();
            let current_epoch = { self.lock_state()?.oracle_capacity_epoch };
            if current_epoch > observed_epoch {
                return Ok(current_epoch);
            }
            notified.await;
        }
    }

    /// Advances the Oracle capacity epoch after slots or scratch returned.
    ///
    /// The caller holds the state lock and must call
    /// [`Self::notify_oracle_capacity`] after dropping it.
    fn advance_oracle_capacity(state: &mut ResourceState) {
        state.oracle_capacity_epoch = state.oracle_capacity_epoch.wrapping_add(1);
    }

    /// Wakes queued Oracle admission after a capacity return or poison.
    fn notify_oracle_capacity(&self) {
        self.inner.oracle_capacity_changed.notify_waiters();
    }

    /// Returns the immutable pod-local Oracle class split for this root.
    ///
    /// Falls back to the plan's own derivation when boot never installed one,
    /// so focused tests and inspection paths observe the same total and
    /// Analytical maxima production admission enforces.
    fn oracle_class_split(&self) -> OracleClassSplit {
        *self.inner.oracle_class_split.get_or_init(|| {
            let raw = oracle_worker_slots(self.plan()).unwrap_or(1);
            OracleClassSplit::derive(u32::try_from(raw).unwrap_or(u32::MAX))
        })
    }

    /// Installs the boot-derived class split exactly once for this process root.
    ///
    /// Returns the installed split, which is the previously installed value
    /// when boot composition already published one.
    fn install_oracle_class_split(&self, split: OracleClassSplit) -> OracleClassSplit {
        *self.inner.oracle_class_split.get_or_init(|| split)
    }

    /// Derives the memory ceiling one admitted query may grow into.
    ///
    /// Every admitted query, leader or follower, receives the same
    /// [`oracle_query_memory_limit`] of the configured budget regardless of how
    /// many others are running. The pod's one
    /// [`GovernedMemoryRoot`] bounds what concurrent queries hold together, so
    /// the limit only stops one query from taking more than its share; slot
    /// units remain the admission authority.
    ///
    /// The grant is a pure function of the plan, so the partition count planned
    /// before admission is sized against exactly the limit execution receives.
    fn oracle_memory_grant(plan: ResourcePlan) -> usize {
        oracle_query_memory_limit(plan.managed_memory_bytes)
    }

    /// Atomically acquires one exact Oracle query envelope.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when the local slot total or
    /// the Analytical maximum has no unit left for this query. An inactive
    /// Oracle role or overflowing accounting returns
    /// [`BifrostResourceError::InvalidPlan`], and a runtime `DataFusion` cannot
    /// build returns [`BifrostResourceError::Unavailable`]. No counter changes
    /// on refusal.
    ///
    /// The query's runtime is built here, before any slot is charged, over the
    /// query's own view of `memory_root` and spilling beneath `spill`; the
    /// grant carries it so every session of this query shares it.
    pub(crate) fn try_acquire_oracle(
        &self,
        request: OracleResourceRequest,
        memory_root: &Arc<GovernedMemoryRoot>,
        spill: Option<&OracleSpillRuntime>,
    ) -> Result<OracleQueryResources, BifrostResourceError> {
        let plan = self.plan();
        if !plan.oracle_enabled {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Oracle resources requested while the role is inactive".to_owned(),
            });
        }
        let granted_memory_bytes = Self::oracle_memory_grant(plan);
        let target_partitions = request.target_partitions.max(1);
        let spill_limit_bytes = oracle_query_spill_limit(plan.scratch_limit_bytes);
        let memory_peak_bytes = Arc::new(AtomicUsize::new(0));
        let memory_pool = memory_root.query_view(
            MemoryHolder::Oracle,
            granted_memory_bytes,
            &memory_peak_bytes,
        );
        let execution = OracleExecution::issue(
            spill,
            memory_pool,
            granted_memory_bytes,
            target_partitions,
            spill_limit_bytes,
        )?;
        let mut state = self.lock_state()?;
        // What a query actually reserves is charged as its `DataFusion`
        // consumers grow through the shared memory pool, and spill is bytes
        // `DataFusion` writes under its own per-query limit; neither is an
        // admission charge. Admission charges one slot unit per query. The live
        // query counters are that ledger, shared by leaders and graph
        // followers, so Analytical work on either side cannot together spend the
        // units the Interactive floor is guaranteed.
        let next_interactive = state
            .oracle_interactive_queries
            .checked_add(u32::from(request.query_class == QueryClass::Interactive))
            .ok_or_else(accounting_overflow)?;
        let next_analytical = state
            .oracle_analytical_queries
            .checked_add(u32::from(request.query_class == QueryClass::Analytical))
            .ok_or_else(accounting_overflow)?;
        let next_active = next_interactive
            .checked_add(next_analytical)
            .ok_or_else(accounting_overflow)?;
        let split = self.oracle_class_split();
        if next_active > split.total_units() || next_analytical > split.analytical_max_units {
            self.record_memory_transition(
                MemoryHolder::Oracle,
                MemoryTransitionResult::Refused,
                state.held(MemoryHolder::Oracle),
            );
            return Err(BifrostResourceError::Occupied {
                detail: "Oracle slot units exceed local class capacity".to_owned(),
            });
        }
        state.oracle_interactive_queries = next_interactive;
        state.oracle_analytical_queries = next_analytical;
        self.record_memory_transition(
            MemoryHolder::Oracle,
            MemoryTransitionResult::Acquired,
            state.held(MemoryHolder::Oracle),
        );
        record_oracle_capacity(
            &state,
            &plan,
            self.oracle_class_split(),
            self.memory_metrics(),
        );
        Ok(OracleQueryResources {
            query_class: request.query_class,
            execution,
            memory_peak_bytes,
            governor: self.clone(),
            released: false,
            admission_charge: None,
            #[cfg(feature = "test-support")]
            park: None,
        })
    }

    /// Returns the shared, role-agnostic, pool-governed cross-query
    /// [`DecodeBufferDepot`] owned by this governor (infallible; lazily
    /// initialized suspended at `0` bytes and usable on both Oracle and
    /// Scribe-only roots).
    #[must_use]
    fn decode_depot(&self) -> DecodeBufferDepot {
        self.inner
            .decode_depot
            .get_or_init(|| {
                let budget = derive_decode_depot_budget(self.plan().managed_memory_bytes);
                DecodeBufferDepot::new(budget, Arc::downgrade(&self.inner))
            })
            .clone()
    }

    /// Activates the shared [`DecodeBufferDepot`] if currently suspended by
    /// reserving its configured capacity (`managed_memory_bytes / 32`) in both
    /// [`ResourceState`] and the process memory ledger, then enabling
    /// `recycler.set_max_retained_bytes(cap)`.
    ///
    /// If memory is already tight, or the depot is retired, leaves it
    /// suspended at `0` bytes without failing the caller.
    fn activate_decode_depot(&self) {
        if self
            .inner
            .decode_depot_reserved_bytes
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
        {
            return;
        }
        let Ok(mut state) = self.lock_state() else {
            return;
        };
        if state.decode_depot_reserved_bytes > 0 {
            return;
        }
        let Some(depot) = self.inner.decode_depot.get() else {
            return;
        };
        if depot.inner.retired.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let cap = depot.inner.configured_budget_bytes;
        if cap == 0 {
            return;
        }
        let Some(next_total) = state.governed_total().checked_add(cap) else {
            return;
        };
        if next_total > self.plan().managed_memory_bytes {
            return;
        }
        let Ok(cap_u64) = u64::try_from(cap) else {
            return;
        };
        if state.process_charge.try_grow(cap_u64).is_err() {
            return;
        }
        state.decode_depot_reserved_bytes = cap;
        self.inner
            .decode_depot_reserved_bytes
            .store(cap, std::sync::atomic::Ordering::Release);
        depot.inner.recycler.set_max_retained_bytes(cap);
    }

    /// Suspends the shared [`DecodeBufferDepot`] (setting
    /// `max_retained_bytes = 0` and clearing all parked blocks first so no
    /// in-flight buffer can park afterward) and releases its governed
    /// reservation from both [`ResourceState`] and the process memory ledger.
    ///
    /// Returns `true` when non-zero governed capacity was released.
    fn release_decode_depot_locked(&self, state: &mut ResourceState) -> bool {
        if let Some(depot) = self.inner.decode_depot.get() {
            depot.inner.recycler.set_max_retained_bytes(0);
        }
        let released = state.decode_depot_reserved_bytes;
        if released == 0 {
            return false;
        }
        state.decode_depot_reserved_bytes = 0;
        state.process_charge.shrink(released as u64);
        self.inner
            .decode_depot_reserved_bytes
            .store(0, std::sync::atomic::Ordering::Release);
        true
    }

    /// Suspends and trims the shared [`DecodeBufferDepot`] and releases its
    /// governed reservation from both [`ResourceState`] and the process memory
    /// ledger.
    fn release_decode_depot_reservation(&self) {
        if let Ok(mut state) = self.lock_state() {
            let _ = self.release_decode_depot_locked(&mut state);
        } else if let Some(depot) = self.inner.decode_depot.get() {
            depot.inner.recycler.set_max_retained_bytes(0);
        }
    }

    /// Acquires an exact Oracle-role memory owner against the shared cap.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] when Oracle is inactive,
    /// [`BifrostResourceError::Occupied`] when the shared cap cannot cover
    /// `bytes`, and a poison error for an untrustworthy ledger.
    fn try_acquire_oracle_memory(
        &self,
        bytes: usize,
    ) -> Result<OracleMemoryLease, BifrostResourceError> {
        let mut state = self.lock_state()?;
        let plan = self.plan();
        if !plan.oracle_enabled {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Oracle resources requested while the role is inactive".to_owned(),
            });
        }
        self.charge_locked(&mut state, MemoryHolder::Oracle, bytes)?;
        state.oracle_lease_bytes = state.oracle_lease_bytes.saturating_add(bytes);
        record_oracle_capacity(
            &state,
            &plan,
            self.oracle_class_split(),
            self.memory_metrics(),
        );
        Ok(OracleMemoryLease {
            bytes,
            governor: self.clone(),
            released: false,
        })
    }

    /// Atomically transfers `governed + headroom` bytes already charged to an
    /// Oracle query pool view on this governor into a resident
    /// [`OracleMemoryLease`] without changing the aggregate process charge.
    ///
    /// When `headroom == 0`, the transfer requires zero additional headroom on
    /// the shared cap and never bumps the process memory high-water mark. When
    /// `headroom > 0`, promotes those infallible-overshoot bytes into governed
    /// Oracle bytes only if `governed_total() <= managed_memory_bytes` (trimming
    /// the decode depot first if needed), leaving all counters untouched on
    /// refusal.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] when Oracle is inactive,
    /// [`BifrostResourceError::Occupied`] when `headroom > 0` cannot fit inside
    /// the shared cap, or [`BifrostResourceError::Poisoned`] on ledger
    /// underflow or overflow.
    fn try_transfer_query_memory_to_oracle_lease(
        &self,
        governed: usize,
        headroom: usize,
    ) -> Result<OracleMemoryLease, BifrostResourceError> {
        let bytes = governed
            .checked_add(headroom)
            .ok_or_else(accounting_overflow)?;
        let metrics = self.memory_metrics();
        let mut state = self.lock_state()?;
        let plan = self.plan();
        if !plan.oracle_enabled {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Oracle resources requested while the role is inactive".to_owned(),
            });
        }
        if headroom > 0 {
            if state.governed_total() > plan.managed_memory_bytes {
                let _ = self.release_decode_depot_locked(&mut state);
            }
            if state.governed_total() > plan.managed_memory_bytes {
                return Err(BifrostResourceError::Occupied {
                    detail: "Oracle memory transfer exceeds the shared Bifrost cap".to_owned(),
                });
            }
            if state.infallible_headroom_bytes < headroom
                || state.oracle_infallible_headroom_bytes < headroom
            {
                return Err(self.poison_locked(&mut state, "query transfer headroom underflow"));
            }
        }
        if state.oracle_query_memory_used_bytes < governed
            || state.held(MemoryHolder::Oracle) < governed
        {
            return Err(self.poison_locked(&mut state, "query transfer governed underflow"));
        }
        let next_held = state
            .held(MemoryHolder::Oracle)
            .checked_add(headroom)
            .ok_or_else(accounting_overflow)?;
        state.oracle_query_memory_used_bytes -= governed;
        state.oracle_lease_bytes = state.oracle_lease_bytes.saturating_add(bytes);
        if headroom > 0 {
            state.infallible_headroom_bytes -= headroom;
            state.oracle_infallible_headroom_bytes -= headroom;
            state.held_bytes[MemoryHolder::Oracle as usize] = next_held;
        }
        record_oracle_capacity(&state, &plan, self.oracle_class_split(), metrics);
        metrics.record_oracle_memory_used(state.oracle_memory_used());
        drop(state);
        Ok(OracleMemoryLease {
            bytes,
            governor: self.clone(),
            released: false,
        })
    }

    /// Charges `bytes` to `holder` when the shared cap covers them.
    ///
    /// This is the one fallible admission every governed holder uses: it
    /// checks `held + headroom + bytes <= cap` under the state lock and either
    /// records the whole charge or nothing.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] without mutation when the
    /// shared cap cannot cover `bytes`, and an overflow poison error when the
    /// checked addition fails.
    fn charge_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<(), BifrostResourceError> {
        let charged = self.apply_charge_locked(state, holder, bytes);
        Self::record_charge_outcome_with(
            self.memory_metrics(),
            holder,
            &charged,
            state.held(holder),
        );
        charged.map(|_| ())
    }

    /// Applies [`Self::charge_locked`]'s cap check and charge without
    /// emitting metrics, returning `holder`'s held bytes after the charge.
    ///
    /// The hot `DataFusion` pool path uses it so metric emission happens after
    /// the state lock is released; [`record_charge_outcome`] emits what
    /// [`Self::charge_locked`] would have.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] without mutation when the
    /// shared cap cannot cover `bytes`, and an overflow poison error when the
    /// checked addition fails.
    fn apply_charge_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<usize, BifrostResourceError> {
        let cap = self.plan().managed_memory_bytes;
        let mut next_total = state
            .governed_total()
            .checked_add(bytes)
            .ok_or_else(accounting_overflow)?;
        if next_total > cap && self.release_decode_depot_locked(state) {
            next_total = state
                .governed_total()
                .checked_add(bytes)
                .ok_or_else(accounting_overflow)?;
        }
        if next_total > cap {
            return Err(BifrostResourceError::Occupied {
                detail: format!(
                    "{} memory request exceeds the shared Bifrost cap",
                    holder.label()
                ),
            });
        }
        let next = state
            .held(holder)
            .checked_add(bytes)
            .ok_or_else(accounting_overflow)?;
        let bytes_u64 = u64::try_from(bytes).map_err(|_| accounting_overflow())?;
        if let Err(first_refusal) = state.process_charge.try_grow(bytes_u64)
            && (!self.release_decode_depot_locked(state)
                || state.process_charge.try_grow(bytes_u64).is_err())
        {
            return Err(BifrostResourceError::Occupied {
                detail: format!(
                    "{} memory request exceeds process memory other capabilities share: {first_refusal}",
                    holder.label()
                ),
            });
        }
        state.held_bytes[holder as usize] = next;
        Ok(next)
    }

    /// Returns `bytes` held by `holder`.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] after poisoning the root
    /// when `holder` does not hold `bytes`.
    fn release_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<(), BifrostResourceError> {
        let next = self.apply_release_locked(state, holder, bytes)?;
        self.record_memory_transition(holder, MemoryTransitionResult::Released, next);
        Ok(())
    }

    /// Applies [`Self::release_locked`] without emitting metrics, returning
    /// `holder`'s held bytes after the release.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] and poisons resource health
    /// when `holder` does not hold `bytes`.
    fn apply_release_locked(
        &self,
        state: &mut ResourceState,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<usize, BifrostResourceError> {
        let Some(next) = state.held(holder).checked_sub(bytes) else {
            return Err(self.poison_locked(state, "shared memory release underflow"));
        };
        state.held_bytes[holder as usize] = next;
        state.process_charge.shrink(bytes as u64);
        Ok(next)
    }

    /// Charges one `DataFusion` pool growth fallibly against the shared cap.
    ///
    /// This is the safety boundary behind every `MemoryPool::try_grow` a
    /// governed pool issues. Oracle growth also updates the query-memory
    /// attribution Oracle capacity telemetry reads.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] when the shared cap cannot
    /// cover `bytes`, and a poison error when the ledger is untrustworthy or
    /// the addition overflows. Refusal changes no counter.
    /// Returns the cached [`MemoryTransitionMetrics`] handle table for this
    /// governor root, initializing it once on first use.
    #[inline]
    fn memory_metrics(&self) -> &MemoryTransitionMetrics {
        self.inner
            .memory_metrics
            .get_or_init(MemoryTransitionMetrics::register)
    }

    fn try_reserve_pool_memory(
        &self,
        holder: MemoryHolder,
        bytes: usize,
    ) -> Result<GovernedMemoryCharge, BifrostResourceError> {
        let metrics = self.memory_metrics();
        let mut state = self.lock_state()?;
        let charged = self.apply_charge_locked(&mut state, holder, bytes);
        let held = state.held(holder);
        let oracle_used = match &charged {
            Ok(_) if holder == MemoryHolder::Oracle => {
                state.oracle_query_memory_used_bytes = state
                    .oracle_query_memory_used_bytes
                    .checked_add(bytes)
                    .ok_or_else(accounting_overflow)?;
                Some(state.oracle_memory_used())
            }
            _ => None,
        };
        Self::record_charge_outcome_with(metrics, holder, &charged, held);
        if let Some(used) = oracle_used {
            metrics.record_oracle_memory_used(used);
        }
        drop(state);
        charged.map(|_| GovernedMemoryCharge {
            governed_bytes: bytes,
            headroom_bytes: 0,
        })
    }

    /// Charges `DataFusion`'s mandatory infallible growth without refusing.
    ///
    /// The portion that fits both the shared cap and `governed_ceiling` is
    /// charged exactly as a fallible reservation would be. The remainder is
    /// real memory the process now holds, so it is accounted as infallible
    /// headroom instead of being ignored; it counts toward the held total, so
    /// later fallible growth refuses sooner until it is released.
    ///
    /// `governed_ceiling` is the calling pool's remaining grant. A pod with
    /// free capacity must not let one Oracle query's infallible path govern
    /// bytes above that grant, because the grant is what keeps sibling queries
    /// fundable.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the ledger is untrustworthy or the checked
    /// addition overflows.
    fn reserve_pool_memory_infallible(
        &self,
        holder: MemoryHolder,
        bytes: usize,
        governed_ceiling: usize,
    ) -> Result<GovernedMemoryCharge, BifrostResourceError> {
        let metrics = self.memory_metrics();
        let mut state = self.lock_state()?;
        let free = self
            .plan()
            .managed_memory_bytes
            .saturating_sub(state.governed_total())
            .min(usize::try_from(self.inner.process.memory().available()).unwrap_or(usize::MAX));
        let governed = bytes.min(free).min(governed_ceiling);
        let headroom = bytes - governed;
        let next = state
            .held(holder)
            .checked_add(governed)
            .ok_or_else(accounting_overflow)?;
        let next_headroom = state
            .infallible_headroom_bytes
            .checked_add(headroom)
            .ok_or_else(accounting_overflow)?;
        let next_oracle = if holder == MemoryHolder::Oracle {
            let next_query_used = state
                .oracle_query_memory_used_bytes
                .checked_add(governed)
                .ok_or_else(accounting_overflow)?;
            let next_oracle_headroom = state
                .oracle_infallible_headroom_bytes
                .checked_add(headroom)
                .ok_or_else(accounting_overflow)?;
            Some((next_query_used, next_oracle_headroom))
        } else {
            None
        };
        state.infallible_headroom_bytes = next_headroom;
        state.held_bytes[holder as usize] = next;
        state.process_charge.grow_infallible(bytes as u64);
        if let Some((next_query_used, next_oracle_headroom)) = next_oracle {
            state.oracle_query_memory_used_bytes = next_query_used;
            state.oracle_infallible_headroom_bytes = next_oracle_headroom;
        }
        metrics.record_transition(holder, MemoryTransitionResult::Acquired, next);
        if holder == MemoryHolder::Oracle {
            metrics.record_oracle_memory_used(state.oracle_memory_used());
        }
        drop(state);
        Ok(GovernedMemoryCharge {
            governed_bytes: governed,
            headroom_bytes: headroom,
        })
    }

    /// Publishes one closed role-memory lifecycle transition using pre-registered
    /// `metrics` handles cached on this governor root.
    #[inline]
    fn record_memory_transition(
        &self,
        holder: MemoryHolder,
        result: MemoryTransitionResult,
        current_bytes: usize,
    ) {
        self.memory_metrics()
            .record_transition(holder, result, current_bytes);
    }

    /// Publishes the charge outcome (`acquired` / `refused`) using cached handles.
    #[inline]
    fn record_charge_outcome_with(
        metrics: &MemoryTransitionMetrics,
        holder: MemoryHolder,
        charged: &Result<usize, BifrostResourceError>,
        held: usize,
    ) {
        match charged {
            Ok(next) => metrics.record_transition(holder, MemoryTransitionResult::Acquired, *next),
            Err(BifrostResourceError::Occupied { .. }) => {
                metrics.record_transition(holder, MemoryTransitionResult::Refused, held);
            }
            Err(_) => {}
        }
    }

    /// Returns one exact pool-memory charge and wakes capacity waiters.
    ///
    /// Headroom is released before governed bytes so a consumer that overshot
    /// the cap gives that overshoot back first; only then does governed
    /// capacity reappear for the next fallible reservation.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] and poisons process resource
    /// health when any component of the charge exceeds the retained counters,
    /// because that means two owners believe they hold the same bytes.
    fn release_pool_memory(
        &self,
        holder: MemoryHolder,
        charge: GovernedMemoryCharge,
    ) -> Result<(), BifrostResourceError> {
        if charge.governed_bytes == 0 && charge.headroom_bytes == 0 {
            return Ok(());
        }
        let metrics = self.memory_metrics();
        let mut state = self.lock_state()?;
        let query_underflow = holder == MemoryHolder::Oracle
            && (state.oracle_query_memory_used_bytes < charge.governed_bytes
                || state.oracle_infallible_headroom_bytes < charge.headroom_bytes);
        if state.infallible_headroom_bytes < charge.headroom_bytes || query_underflow {
            return Err(self.poison_locked(&mut state, "pool memory release underflow"));
        }
        let held = self.apply_release_locked(&mut state, holder, charge.governed_bytes)?;
        state.infallible_headroom_bytes -= charge.headroom_bytes;
        state.process_charge.shrink(charge.headroom_bytes as u64);
        let oracle_used = (holder == MemoryHolder::Oracle).then(|| {
            state.oracle_query_memory_used_bytes -= charge.governed_bytes;
            state.oracle_infallible_headroom_bytes -= charge.headroom_bytes;
            state.oracle_memory_used()
        });
        metrics.record_transition(holder, MemoryTransitionResult::Released, held);
        if let Some(used) = oracle_used {
            metrics.record_oracle_memory_used(used);
        }
        drop(state);
        Ok(())
    }

    /// Charges exact transport-body bytes against the shared cap.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Occupied`] without mutation when the
    /// shared cap cannot cover `bytes`, or a poison error for an untrustworthy
    /// ledger.
    pub(crate) fn try_charge_transport(&self, bytes: usize) -> Result<(), BifrostResourceError> {
        let mut state = self.lock_state()?;
        self.charge_locked(&mut state, MemoryHolder::Transport, bytes)
    }

    /// Returns exact transport-body bytes to the shared cap.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::Poisoned`] when the transport
    /// attribution cannot cover `bytes`.
    pub(crate) fn release_transport(&self, bytes: usize) -> Result<(), BifrostResourceError> {
        let mut state = self.lock_state()?;
        self.release_locked(&mut state, MemoryHolder::Transport, bytes)?;
        Ok(())
    }

    /// Returns bytes currently attributed to transport bodies.
    pub(crate) fn transport_used_bytes(&self) -> usize {
        self.lock_state()
            .map_or(0, |state| state.held(MemoryHolder::Transport))
    }

    /// Returns the process memory ledger this governor's cap is charged to.
    pub(crate) fn process_memory(&self) -> &wyrd_runtime::resources::ByteLedger {
        self.inner.process.memory()
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, ResourceState>, BifrostResourceError> {
        if let Some(reason) = self.inner.health.reason() {
            return Err(BifrostResourceError::Poisoned {
                detail: format!("resource health entered {reason:?}"),
            });
        }
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| BifrostResourceError::Poisoned {
                detail: "resource state lock is poisoned".to_owned(),
            })?;
        if state.poisoned {
            return Err(BifrostResourceError::Poisoned {
                detail: "a prior release invariant failed".to_owned(),
            });
        }
        Ok(state)
    }

    fn poison_locked(&self, state: &mut ResourceState, detail: &str) -> BifrostResourceError {
        // Log the cause here rather than relying on the returned error: callers
        // on cleanup and Drop paths routinely discard it, which is how the
        // originating imbalance has been lost before.
        tracing::error!(detail, "Bifrost resource accounting failed to reconcile");
        state.poisoned = true;
        self.inner
            .health
            .poison(BifrostResourcePoisonReason::Accounting);
        self.notify_oracle_capacity();
        BifrostResourceError::Poisoned {
            detail: detail.to_owned(),
        }
    }

    /// Marks the shared allocator untrustworthy after coupled accounting fails.
    pub fn poison(&self, detail: &'static str) {
        let reason = if detail.contains("runtime") {
            BifrostResourcePoisonReason::RuntimeOwner
        } else {
            BifrostResourcePoisonReason::Accounting
        };
        self.inner.health.poison(reason);
        if let Ok(mut state) = self.inner.state.lock() {
            state.poisoned = true;
            self.notify_oracle_capacity();
            tracing::error!(detail, "Bifrost resource accounting poisoned");
        } else {
            tracing::error!(detail, "Bifrost resource lock poisoned");
        }
    }
}

/// Move-only root-backed owner of exact Scribe memory and attribution.
#[derive(Debug)]
pub struct ScribeMemoryLease {
    /// Sole process authority that admitted this owner.
    root: BifrostResourceGovernor,
    /// Exact bytes retained by this owner.
    bytes: usize,
    /// Current lifecycle category attributed at the root.
    category: ScribeMemoryCategory,
    /// Optional shard attribution retained across ownership transformations.
    shard: Option<usize>,
    /// Whether ownership has already returned or transferred.
    released: bool,
}

impl ScribeMemoryLease {
    /// Returns the exact bytes retained by this owner.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Splits exact bytes into a second owner without new capacity admission.
    ///
    /// # Errors
    ///
    /// Returns an invalid-plan error when `bytes` exceeds this owner.
    pub fn split(&mut self, bytes: usize) -> Result<Self, BifrostResourceError> {
        if bytes > self.bytes {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "Scribe lease split exceeds owned bytes".to_owned(),
            });
        }
        self.bytes -= bytes;
        Ok(Self {
            root: self.root.clone(),
            bytes,
            category: self.category,
            shard: self.shard,
            released: false,
        })
    }

    /// Merges an identically attributed sibling without changing root totals.
    ///
    /// # Errors
    ///
    /// Returns an invalid-plan error for a foreign root, differing attribution,
    /// or checked byte overflow. The supplied owner remains live on failure.
    pub fn merge(&mut self, mut other: Self) -> Result<(), BifrostResourceError> {
        if !Arc::ptr_eq(&self.root.inner, &other.root.inner)
            || self.category != other.category
            || self.shard != other.shard
        {
            return Err(BifrostResourceError::InvalidPlan {
                detail: "only sibling Scribe leases with identical attribution may merge"
                    .to_owned(),
            });
        }
        let merged_bytes = self
            .bytes
            .checked_add(other.bytes)
            .ok_or_else(accounting_overflow)?;
        self.bytes = merged_bytes;
        other.released = true;
        other.bytes = 0;
        Ok(())
    }

    /// Resizes this owner without an ingress sublimit for pure ownership tests.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal without mutation when root capacity cannot cover
    /// growth, or a poison error when shrink accounting diverges.
    #[cfg(test)]
    fn resize(&mut self, bytes: usize) -> Result<(), BifrostResourceError> {
        self.resize_with_limit(bytes, None)
    }

    /// Resizes this owner while optionally enforcing an atomic Scribe sublimit.
    ///
    /// Growth performs real shared-cap admission and shrink returns the
    /// exact delta. The optional ingress ceiling is checked under the same root
    /// lock before any capacity or attribution mutation. Every successful size
    /// change advances the capacity epoch before waking waiters.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal without mutation when growth exceeds the supplied
    /// limit or root capacity, or a poison error when shrink accounting diverges.
    fn resize_with_limit(
        &mut self,
        bytes: usize,
        limit_bytes: Option<usize>,
    ) -> Result<(), BifrostResourceError> {
        if bytes == self.bytes {
            return Ok(());
        }
        let mut state = self.root.lock_state()?;
        if bytes > self.bytes {
            self.grow_locked(&mut state, bytes - self.bytes, limit_bytes)?;
        } else {
            self.shrink_locked(&mut state, self.bytes - bytes)?;
        }
        self.bytes = bytes;
        Ok(())
    }

    /// Applies checked Scribe growth while the sole root state lock is held.
    ///
    /// # Errors
    ///
    /// Returns a capacity refusal or arithmetic error without mutating state.
    fn grow_locked(
        &self,
        state: &mut ResourceState,
        growth: usize,
        limit_bytes: Option<usize>,
    ) -> Result<(), BifrostResourceError> {
        let next_total = state
            .held(MemoryHolder::Scribe)
            .checked_add(growth)
            .ok_or_else(accounting_overflow)?;
        if limit_bytes.is_some_and(|limit| next_total > limit) {
            return Err(BifrostResourceError::Occupied {
                detail: "Scribe resize exceeds the ingress sublimit".to_owned(),
            });
        }
        let category = self.category as usize;
        let next_category = state.scribe_category_bytes[category]
            .checked_add(growth)
            .ok_or_else(accounting_overflow)?;
        let next_shard = self
            .shard
            .map(|shard| {
                state
                    .scribe_shard_bytes
                    .get(&shard)
                    .copied()
                    .unwrap_or_default()
                    .checked_add(growth)
                    .ok_or_else(accounting_overflow)
            })
            .transpose()?;
        self.root
            .charge_locked(state, MemoryHolder::Scribe, growth)?;
        state.scribe_category_bytes[category] = next_category;
        if let (Some(shard), Some(total)) = (self.shard, next_shard) {
            state.scribe_shard_bytes.insert(shard, total);
        }
        Ok(())
    }

    /// Applies checked Scribe shrinkage while the sole root state lock is held.
    ///
    /// # Errors
    ///
    /// Returns a poison error without releasing suspect capacity when any
    /// attribution counter cannot cover the requested shrink.
    fn shrink_locked(
        &self,
        state: &mut ResourceState,
        shrink: usize,
    ) -> Result<(), BifrostResourceError> {
        let category = self.category as usize;
        let shard_total = self.shard.map(|shard| {
            state
                .scribe_shard_bytes
                .get(&shard)
                .copied()
                .unwrap_or_default()
        });
        if state.held(MemoryHolder::Scribe) < shrink
            || state.scribe_category_bytes[category] < shrink
            || shard_total.is_some_and(|total| total < shrink)
        {
            return Err(self
                .root
                .poison_locked(state, "Scribe resize attribution underflow"));
        }
        self.root
            .release_locked(state, MemoryHolder::Scribe, shrink)?;
        state.scribe_category_bytes[category] -= shrink;
        if let Some(shard) = self.shard {
            let remaining = shard_total.unwrap_or_default() - shrink;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&shard);
            } else {
                state.scribe_shard_bytes.insert(shard, remaining);
            }
        }
        Ok(())
    }

    /// Reclassifies this owner without changing root capacity.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the prior category cannot cover this owner.
    pub(crate) fn reclassify(
        &mut self,
        category: ScribeMemoryCategory,
    ) -> Result<(), BifrostResourceError> {
        if category == self.category {
            return Ok(());
        }
        let mut state = self.root.lock_state()?;
        let prior = self.category as usize;
        let next = category as usize;
        if state.scribe_category_bytes[prior] < self.bytes {
            return Err(self
                .root
                .poison_locked(&mut state, "Scribe category reclassification underflow"));
        }
        let next_bytes = state.scribe_category_bytes[next]
            .checked_add(self.bytes)
            .ok_or_else(accounting_overflow)?;
        state.scribe_category_bytes[prior] -= self.bytes;
        state.scribe_category_bytes[next] = next_bytes;
        self.category = category;
        Ok(())
    }

    /// Reclassifies this owner at the root under the historical lifecycle verb.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe error projection when attribution diverges.
    pub fn transfer_category(
        &mut self,
        category: ScribeMemoryCategory,
    ) -> Result<(), crate::contracts::ScribeError> {
        self.reclassify(category).map_err(scribe_resource_error)
    }

    /// Moves this owner's optional shard attribution under the root lock.
    ///
    /// # Errors
    ///
    /// Returns a stable Scribe internal error when prior shard attribution
    /// cannot cover the lease or checked destination arithmetic overflows.
    pub fn attach_shard(
        &mut self,
        shard: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        if self.shard == Some(shard) {
            return Ok(());
        }
        let mut state = self.root.lock_state().map_err(scribe_resource_error)?;
        let next = state
            .scribe_shard_bytes
            .get(&shard)
            .copied()
            .unwrap_or_default()
            .checked_add(self.bytes)
            .ok_or_else(|| crate::contracts::ScribeError::Internal {
                detail: "Scribe shard attribution overflowed".to_owned(),
            })?;
        if let Some(prior) = self.shard {
            let prior_bytes = state
                .scribe_shard_bytes
                .get(&prior)
                .copied()
                .unwrap_or_default();
            if prior_bytes < self.bytes {
                return Err(scribe_resource_error(
                    self.root
                        .poison_locked(&mut state, "Scribe shard reattribution underflow"),
                ));
            }
            let remaining = prior_bytes - self.bytes;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&prior);
            } else {
                state.scribe_shard_bytes.insert(prior, remaining);
            }
        }
        state.scribe_shard_bytes.insert(shard, next);
        self.shard = Some(shard);
        Ok(())
    }

    /// Clears shard identity before joining an aggregate owner.
    ///
    /// # Errors
    ///
    /// Returns a poison error when the prior shard attribution cannot cover
    /// this lease.
    pub fn clear_identity_attribution(&mut self) -> Result<(), BifrostResourceError> {
        let mut state = self.root.lock_state()?;
        if let Some(shard) = self.shard {
            let prior = state
                .scribe_shard_bytes
                .get(&shard)
                .copied()
                .unwrap_or_default();
            if prior < self.bytes {
                return Err(self
                    .root
                    .poison_locked(&mut state, "Scribe aggregate shard clear underflow"));
            }
            let remaining = prior - self.bytes;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&shard);
            } else {
                state.scribe_shard_bytes.insert(shard, remaining);
            }
            self.shard = None;
        }
        Ok(())
    }

    /// Resizes maintenance ownership through the same root transaction.
    ///
    /// Maintenance work such as claim assembly holds one lease per workspace
    /// and settles it to that workspace's current bytes, so growth is refused
    /// by the shared cap exactly as a fresh maintenance reservation would be.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe busy projection when the shared cap cannot
    /// cover growth, or the internal projection on accounting poison.
    pub fn resize_maintenance(
        &mut self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        self.resize_with_limit(bytes, None)
            .map_err(scribe_resource_error)
    }

    /// Resizes ingress ownership through the same root transaction.
    ///
    /// # Errors
    ///
    /// Returns the stable Scribe error projection on role-ceiling overflow,
    /// refusal, or poison.
    pub fn resize_ingress(
        &mut self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        let ingress_limit = self.root.plan().managed_memory_bytes;
        self.resize_with_limit(bytes, Some(ingress_limit))
            .map_err(scribe_resource_error)
    }

    /// Validates that this owner can release `bytes` without mutation.
    ///
    /// # Errors
    ///
    /// Returns a stable internal error and poisons the root on underflow.
    pub fn preflight_release(
        &self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        if self.bytes < bytes {
            self.root.poison("Scribe lease preflight underflow");
            return Err(crate::contracts::ScribeError::Internal {
                detail: "Scribe lease preflight underflow".to_owned(),
            });
        }
        Ok(())
    }

    /// Transfers exact bytes between sibling category owners without admission.
    ///
    /// # Errors
    ///
    /// Returns a stable internal error when roots differ, the source cannot
    /// cover the transfer, or destination arithmetic overflows.
    pub fn transfer_bytes_to(
        &mut self,
        other: &mut Self,
        bytes: usize,
    ) -> Result<(), crate::contracts::ScribeError> {
        if !Arc::ptr_eq(&self.root.inner, &other.root.inner) || self.bytes < bytes {
            self.root
                .poison("Scribe category transfer ownership mismatch");
            return Err(crate::contracts::ScribeError::Internal {
                detail: "Scribe category transfer ownership mismatch".to_owned(),
            });
        }
        let target = other.bytes.checked_add(bytes).ok_or_else(|| {
            crate::contracts::ScribeError::Internal {
                detail: "Scribe category transfer overflowed".to_owned(),
            }
        })?;
        let mut child = self.split(bytes).map_err(scribe_resource_error)?;
        child.transfer_category(other.category)?;
        other.merge(child).map_err(scribe_resource_error)?;
        debug_assert_eq!(other.bytes, target);
        Ok(())
    }

    /// Poisons the sole root after a lease-level invariant failure.
    pub fn poison(&self) {
        self.root.poison("Scribe lease invariant failed");
    }

    /// Reports whether this lease's sole root has entered fail-stop health.
    ///
    /// Shard owners use this observation to stop advancing admitted work after
    /// an unresolved durable-control ambiguity while retaining the exact
    /// generation owner for restart reconciliation.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.root.inner.health.reason().is_some()
    }

    /// Returns this owner's exact root capacity and attribution once.
    ///
    /// # Errors
    ///
    /// Returns a poison error and retains suspect capacity when any root
    /// projection cannot cover the lease.
    fn release(&mut self) -> Result<(), BifrostResourceError> {
        if self.released {
            return Ok(());
        }
        let mut state = self.root.lock_state()?;
        let category = self.category as usize;
        let shard_bytes = self.shard.map(|shard| {
            state
                .scribe_shard_bytes
                .get(&shard)
                .copied()
                .unwrap_or_default()
        });
        if state.held(MemoryHolder::Scribe) < self.bytes
            || state.scribe_category_bytes[category] < self.bytes
            || shard_bytes.is_some_and(|bytes| bytes < self.bytes)
        {
            return Err(self
                .root
                .poison_locked(&mut state, "Scribe lease release attribution mismatch"));
        }
        self.root
            .release_locked(&mut state, MemoryHolder::Scribe, self.bytes)?;
        state.scribe_category_bytes[category] -= self.bytes;
        if let Some(shard) = self.shard {
            let remaining = shard_bytes.unwrap_or_default() - self.bytes;
            if remaining == 0 {
                state.scribe_shard_bytes.remove(&shard);
            } else {
                state.scribe_shard_bytes.insert(shard, remaining);
            }
        }
        self.released = true;
        Ok(())
    }
}

impl Drop for ScribeMemoryLease {
    /// Returns exact root ownership and poisons rather than releasing on mismatch.
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error, "Scribe root lease cleanup failed");
        }
    }
}

/// Divisor applied to the node's configured `managed_memory_bytes` to derive
/// the retained-byte ceiling of the shared cross-query [`DecodeBufferDepot`].
///
/// Equals `1 / 16` of the `managed_memory_bytes / 2` Oracle query budget
/// (`managed_memory_bytes / 32`), scaling strictly proportionally with the
/// configured memory budget with zero hardcoded ceiling.
pub const DECODE_DEPOT_MANAGED_MEMORY_DIVISOR: usize = 32;

/// Derives the retained-byte ceiling of a [`DecodeBufferDepot`] directly from
/// the configured `managed_memory_bytes` budget (`managed_memory_bytes / 32`).
///
/// Scales strictly proportionally with `managed_memory_bytes` with zero
/// hardcoded cap and returns `0` when `managed_memory_bytes == 0`.
#[must_use]
pub const fn derive_decode_depot_budget(managed_memory_bytes: usize) -> usize {
    managed_memory_bytes / DECODE_DEPOT_MANAGED_MEMORY_DIVISOR
}

/// Inner state of a shared, pool-governed cross-query [`DecodeBufferDepot`].
#[derive(Debug)]
struct DecodeBufferDepotInner {
    /// Per-size-class spinlocked recycling allocator retaining freed Vortex
    /// decode buffers across queries. Starts suspended (`max_retained_bytes == 0`)
    /// until activated on scan attach, and returns to `0` on trim/pressure/drop.
    recycler: vortex::array::memory::RecyclingBufferAllocator,
    /// Budget-derived capacity (`managed_memory_bytes / 32`) reserved in both
    /// [`ResourceState`] and the process memory ledger while active.
    configured_budget_bytes: usize,
    /// Weak link to the owning [`ResourceGovernorInner`] for activation and
    /// trim transitions (zero strong back-reference, preventing `Arc` cycles).
    governor: Weak<ResourceGovernorInner>,
    /// Set once by [`DecodeBufferDepot::retire`]; activation reads it under
    /// the governor state lock, so a retired depot never reserves again.
    retired: std::sync::atomic::AtomicBool,
}

impl Drop for DecodeBufferDepotInner {
    fn drop(&mut self) {
        self.recycler.set_max_retained_bytes(0);
    }
}

#[cfg(test)]
mod roles_settlement_tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use super::OracleResources;

    /// Captures each event's level, message, and fields, formatted as
    /// `name=value`.
    #[derive(Default)]
    struct Events(Arc<Mutex<Vec<String>>>);

    /// One event's fields, formatted as `name=value`.
    struct Fields(Vec<String>);

    impl tracing::field::Visit for Fields {
        /// Records one field as `name=value`.
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }

    impl tracing::Subscriber for Events {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        /// Records the event as one line: level, then its fields.
        fn event(&self, event: &tracing::Event<'_>) {
            let mut fields = Fields(vec![event.metadata().level().to_string()]);
            event.record(&mut fields);
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(fields.0.join(" "));
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A retired owner whose settlement holds no byte reports it with one
    /// `INFO` line naming `remaining_bytes = 0` and every settled component
    /// at zero, never a residual warning.
    ///
    /// # Panics
    ///
    /// Panics when the fixture owner retains bytes or the clean settlement
    /// line is missing, duplicated, or not all zero.
    #[test]
    fn clean_shutdown_settlement_logs_zero_remaining_bytes() {
        let root = tempfile::tempdir().unwrap_or_else(|error| panic!("temp root: {error}"));
        let storage = crate::storage::BifrostStorage::for_test(root.path(), true);
        let oracle = OracleResources::for_test();
        let before = oracle.settlement();
        oracle.retire(&storage);
        let events = Events::default();
        let lines = Arc::clone(&events.0);
        tracing::subscriber::with_default(events, || {
            oracle.warn_settlement_residual(&before, &storage);
        });
        let lines = lines.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            *lines,
            ["INFO message=Oracle shutdown settlement released every byte \
              remaining_bytes=0 query_bytes=0 parked_bytes=0 cached_bytes=0 pinned_bytes=0 \
              allocator_committed_bytes=0 root_reserved_bytes=0"]
        );
    }
}
