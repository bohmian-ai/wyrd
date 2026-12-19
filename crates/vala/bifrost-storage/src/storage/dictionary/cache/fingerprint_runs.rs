/// Route-bucket exponent of [`FingerprintRuns`]: the deepest `T1` partition
/// fanout, so every owner partition at `pbits <= FINGERPRINT_RUN_BUCKET_BITS`
/// reads one contiguous bucket range of each run.
pub const FINGERPRINT_RUN_BUCKET_BITS: u8 = crate::storage::dictionary::key::PARTITION_MAX_BITS;

/// Number of route buckets in one [`FingerprintRuns`].
const FINGERPRINT_RUN_BUCKETS: usize = 1 << FINGERPRINT_RUN_BUCKET_BITS;

/// Entries each [`FingerprintRuns`] traversal visits between cancellation
/// polls: the reference build's batch boundary.
const FINGERPRINT_RUN_CANCEL_BATCH: usize = 4_096;

/// Ledger bytes one in-flight runs build holds: eight flight map buckets
/// with their control bytes and one probe group, plus the shared gate and
/// its `Arc` header.
///
/// The flights map is refitted after every removal, so it holds at most
/// eight buckets per live flight: a refitted table of `n` flights has at
/// most `max(4, 16n/7)` buckets, and one growth at most doubles a table
/// loaded above 7/16. The flights' summed charges therefore cover the
/// map's peak capacity.
pub const RUNS_FLIGHT_BYTES: usize = 8 * (std::mem::size_of::<(FlatDictKey, RunsFlight)>() + 1)
    + 16
    + std::mem::size_of::<SingleFlightGate<RunsOutcome>>()
    + 2 * std::mem::size_of::<usize>();

/// Immutable valid identities of one resident dictionary's fingerprint table
/// in route-bucket order, consumed by the plain `COUNT(DISTINCT)` owner in
/// place of re-ingesting the dictionary's entries.
///
/// Bucket `b` holds every valid `[lo, hi]` whose `KeyHash::of(&[lo, hi])`
/// top [`FINGERPRINT_RUN_BUCKET_BITS`] bits equal `b`, which is the route the
/// phase-1 table gives the same identity, so an owner partition reads exactly
/// the identities ordinary ingestion would have routed to it. Records are
/// 16 bytes: the owner treats each as its 3-word `[lo, hi, 1]` identity.
#[derive(Debug)]
pub struct FingerprintRuns {
    /// Valid `[lo, hi]` identities in bucket order.
    records: Box<[[u64; 2]]>,
    /// Bucket `b` is `records[offsets[b]..offsets[b + 1]]`.
    offsets: Box<[u32]>,
    /// Ledger and store-ceiling charge for `offsets`, reserved before the
    /// counting traversal allocates them.
    _index_reservation: CeilingCharge,
    /// Ledger and store-ceiling charge for `records`, this struct, and its
    /// `Arc` header, reserved once the counting traversal sizes them.
    _records_reservation: CeilingCharge,
}

impl FingerprintRuns {
    /// Ledger bytes of the `offsets` index, independent of the record count.
    const INDEX_BYTES: usize = (FINGERPRINT_RUN_BUCKETS + 1) * std::mem::size_of::<u32>();

    /// Returns the ledger bytes of `records` identities beside the index:
    /// the records, this struct, and the `Arc`'s strong and weak counters.
    ///
    /// # Panics
    ///
    /// Never panics.
    const fn records_bytes_for(records: usize) -> usize {
        records
            .saturating_mul(std::mem::size_of::<[u64; 2]>())
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(2 * std::mem::size_of::<std::sync::atomic::AtomicUsize>())
    }

    /// Builds the runs of `table`'s codes in two traversals: the first
    /// checks each entry's validity and counts its bucket into the index
    /// `reserve` charged up front, the second scatters each identity once,
    /// in source order, through cursors copied from the prefix-summed index
    /// into records `reserve` charged before allocating them. Both
    /// traversals poll `cancel` every [`FINGERPRINT_RUN_CANCEL_BATCH`]
    /// entries.
    ///
    /// Returns `Ok(None)` when `reserve` refuses a charge, the table holds a
    /// NULL entry, or it holds more codes than `u32` offsets address;
    /// nothing is retained.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires; the
    /// partial build and its charges are released.
    ///
    /// # Panics
    ///
    /// Never panics: every bucket index is below [`FINGERPRINT_RUN_BUCKETS`]
    /// and every scatter cursor stays below its bucket's end offset.
    fn build(
        table: &DictFingerprintTable,
        cancel: &CancellationToken,
        reserve: impl FnMut(usize) -> Option<CeilingCharge>,
    ) -> DataFusionResult<Option<Self>> {
        Self::build_visiting(table, cancel, reserve, || {})
    }

    /// [`Self::build`], calling `visit` once for every dictionary entry
    /// either traversal reads, so a caller can count the traversals' work.
    ///
    /// # Errors
    ///
    /// As [`Self::build`].
    ///
    /// # Panics
    ///
    /// As [`Self::build`].
    fn build_visiting(
        table: &DictFingerprintTable,
        cancel: &CancellationToken,
        mut reserve: impl FnMut(usize) -> Option<CeilingCharge>,
        mut visit: impl FnMut(),
    ) -> DataFusionResult<Option<Self>> {
        let mut poll = |idx: usize| {
            visit();
            if idx.is_multiple_of(FINGERPRINT_RUN_CANCEL_BATCH) {
                check_runs_cancel(cancel)?;
            }
            Ok::<_, DataFusionError>(())
        };
        let bucket = |[lo, hi]: [u64; 2]| {
            let part = crate::storage::dictionary::key::KeyHash::of(&[lo, hi])
                .partition(u32::from(FINGERPRINT_RUN_BUCKET_BITS));
            usize::try_from(part).unwrap_or(FINGERPRINT_RUN_BUCKETS - 1)
        };
        if u32::try_from(table.len()).is_err() {
            return Ok(None);
        }
        let Some(index_reservation) = reserve(Self::INDEX_BYTES) else {
            return Ok(None);
        };
        let mut offsets = vec![0_u32; FINGERPRINT_RUN_BUCKETS + 1];
        for (idx, &fp) in table.fingerprints.iter().enumerate() {
            poll(idx)?;
            if table.validity.as_ref().is_some_and(|v| !v.value(idx)) {
                return Ok(None);
            }
            offsets[bucket(fp) + 1] += 1;
        }
        let Some(records_reservation) = reserve(Self::records_bytes_for(table.len())) else {
            return Ok(None);
        };
        for b in 0..FINGERPRINT_RUN_BUCKETS {
            offsets[b + 1] += offsets[b];
        }
        let mut cursors = [0_u32; FINGERPRINT_RUN_BUCKETS];
        cursors.copy_from_slice(&offsets[..FINGERPRINT_RUN_BUCKETS]);
        let mut records = vec![[0_u64; 2]; table.len()];
        for (idx, &fp) in table.fingerprints.iter().enumerate() {
            poll(idx)?;
            let b = bucket(fp);
            records[cursors[b] as usize] = fp;
            cursors[b] += 1;
        }
        Ok(Some(Self {
            records: records.into_boxed_slice(),
            offsets: offsets.into_boxed_slice(),
            _index_reservation: index_reservation,
            _records_reservation: records_reservation,
        }))
    }

    /// Returns the identities of owner partition `part` of `2^pbits`, or
    /// `None` when `pbits` exceeds [`FINGERPRINT_RUN_BUCKET_BITS`] or `part`
    /// is out of range.
    ///
    /// # Panics
    ///
    /// Never panics.
    #[must_use]
    pub fn partition(&self, part: u32, pbits: u8) -> Option<&[[u64; 2]]> {
        let shift = FINGERPRINT_RUN_BUCKET_BITS.checked_sub(pbits)?;
        let first = usize::try_from(part).ok()? << shift;
        let end = first.checked_add(1 << shift)?;
        let lo = *self.offsets.get(first)? as usize;
        let hi = *self.offsets.get(end)? as usize;
        self.records.get(lo..hi)
    }

    /// Returns the number of valid identities.
    ///
    /// # Panics
    ///
    /// Never panics.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.records.len()
    }

    /// Reports whether no valid identities are recorded.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the bytes `records` occupy (16 per identity).
    ///
    /// # Panics
    ///
    /// Never panics.
    #[must_use]
    pub const fn record_bytes(&self) -> usize {
        self.records.len() * std::mem::size_of::<[u64; 2]>()
    }

    /// Returns the metadata-ledger bytes these runs hold until their last
    /// holder drops.
    ///
    /// # Panics
    ///
    /// Never panics.
    #[must_use]
    pub const fn retained_bytes(&self) -> usize {
        Self::INDEX_BYTES.saturating_add(Self::records_bytes_for(self.records.len()))
    }
}

/// Returns the query-cancelled error once `cancel` fires.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
fn check_runs_cancel(cancel: &CancellationToken) -> DataFusionResult<()> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Outcome a [`FingerprintRuns`] build leader hands its waiters.
#[derive(Clone)]
pub enum RunsOutcome {
    /// The leader published these runs.
    Ready(Arc<FingerprintRuns>),
    /// The leader ended without publishing (cancellation, error, abort, or
    /// unwind); live waiters recheck and compete again.
    Retry,
    /// The ledger refused the runs or their generation retired; waiters
    /// ingest the dictionary's entries instead.
    Refused,
}

/// One in-flight [`FingerprintRuns`] build registered in the store.
pub struct RunsFlight {
    /// Identity fencing a stale leader from detaching a newer flight.
    id: u64,
    /// Gate every waiter of this build awaits.
    gate: Arc<SingleFlightGate<RunsOutcome>>,
    /// Ledger and store-ceiling charge for this flight's registration.
    _reservation: CeilingCharge,
}

/// What a caller of [`ResidentFrontCodedFingerprints::fingerprint_runs`] does
/// after one election under the store lock.
pub enum RunsRole {
    /// Published runs were resident.
    Hit(Arc<FingerprintRuns>),
    /// Another caller leads the build.
    Wait(Arc<SingleFlightGate<RunsOutcome>>),
    /// This caller leads the build.
    Lead(RunsLeader),
    /// No flight exists and the ledger has no free room for one without
    /// eviction.
    Reserve,
    /// The entry's generation retired.
    Refused,
}

/// Elected leader of one runs flight.
///
/// Settling detaches only its own flight under the store lock, then
/// resolves its waiters outside it; dropping an unsettled leader resolves
/// [`RunsOutcome::Retry`], so cancellation, error, abort, and unwind all
/// release the flight and wake every waiter exactly once.
pub struct RunsLeader {
    /// Store the flight is registered in.
    store: Weak<FingerprintStoreShared>,
    /// Dictionary the runs are built for.
    key: FlatDictKey,
    /// Store generation the flight was elected under.
    generation: u64,
    /// This leader's flight identity.
    id: u64,
    /// Gate shared with every waiter.
    gate: Arc<SingleFlightGate<RunsOutcome>>,
}

impl RunsLeader {
    /// Reserves `bytes` against `resources` and the store ceiling, evicting
    /// unpinned store slots under pressure. Returns `None` once the store is
    /// gone or retired, or the ledger or ceiling still refuses.
    fn reserve(&self, resources: &OracleMetadataResources, bytes: usize) -> Option<CeilingCharge> {
        let store = self.store.upgrade()?;
        reserve_unpinned_with_eviction(&store, resources, bytes, bytes)
    }

    /// Builds the runs of `table` outside every lock and publishes them once.
    ///
    /// Under the store lock, publication rechecks cancellation and installs
    /// the complete charged runs only while this leader's flight and
    /// generation are still current and the map growth is admitted,
    /// detaching the flight in the same step. Waiters are resolved outside
    /// the lock.
    ///
    /// Returns `Ok(None)` when a charge is refused, the generation retired,
    /// or the store is gone; unpublished charges are released.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires; waiters
    /// are resolved with [`RunsOutcome::Retry`].
    fn build(
        self,
        table: &DictFingerprintTable,
        resources: &OracleMetadataResources,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Option<Arc<FingerprintRuns>>> {
        let built = FingerprintRuns::build(table, cancel, |bytes| self.reserve(resources, bytes))?;
        let Some(runs) = built else {
            self.settle(RunsOutcome::Refused);
            return Ok(None);
        };
        let runs = Arc::new(runs);
        if !self.publish(&runs, resources, cancel)? {
            self.settle(RunsOutcome::Refused);
            return Ok(None);
        }
        tracing::debug!(
            records = runs.len(),
            record_bytes = runs.record_bytes(),
            retained_bytes = runs.retained_bytes(),
            "published resident fingerprint runs"
        );
        self.gate.resolve(RunsOutcome::Ready(Arc::clone(&runs)));
        Ok(Some(runs))
    }

    /// Installs `runs` and detaches this leader's flight in one critical
    /// section while the flight and generation are current, returning
    /// whether they were installed.
    ///
    /// When the ledger refuses the map growth, one unpinned
    /// least-recently-used slot is unlinked, dropped after the lock, and the
    /// publication retried; with none left the runs are refused.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` has fired by the
    /// time the store lock is held; nothing is installed and the flight
    /// stays registered for the leader's drop to resolve
    /// [`RunsOutcome::Retry`].
    fn publish(
        &self,
        runs: &Arc<FingerprintRuns>,
        resources: &OracleMetadataResources,
        cancel: &CancellationToken,
    ) -> DataFusionResult<bool> {
        let Some(store) = self.store.upgrade() else {
            return Ok(false);
        };
        loop {
            let (flight, victim, installed) = {
                let mut state = lock_fingerprint_store(&store);
                check_runs_cancel(cancel)?;
                let current = !state.retired
                    && state.generation == self.generation
                    && state
                        .flights
                        .get(&self.key)
                        .is_some_and(|f| f.id == self.id);
                if !current {
                    (None, None, false)
                } else if let Ok(growth) = state.reserve_map_growth(resources) {
                    state.apply_map_growth(growth);
                    let last_access = state.tick();
                    state.entries.insert(
                        (self.key, FingerprintSlotKind::Runs),
                        ResidentFingerprintSlot {
                            value: ResidentFingerprintValue::Runs(Arc::clone(runs)),
                            last_access,
                        },
                    );
                    (state.detach_flight(self.key, self.id), None, true)
                } else if let Some(victim) = state.unlink_lru(true) {
                    state.release_empty_map();
                    (None, Some(victim), false)
                } else {
                    (state.detach_flight(self.key, self.id), None, false)
                }
            };
            let retry = victim.is_some();
            drop((flight, victim));
            if !retry {
                return Ok(installed);
            }
        }
    }

    /// Detaches this leader's flight if it is still registered, then
    /// resolves `outcome` unless the gate already settled.
    fn settle(&self, outcome: RunsOutcome) {
        if let Some(store) = self.store.upgrade() {
            let flight = lock_fingerprint_store(&store).detach_flight(self.key, self.id);
            drop(flight);
        }
        self.gate.resolve(outcome);
    }
}

impl Drop for RunsLeader {
    fn drop(&mut self) {
        self.settle(RunsOutcome::Retry);
    }
}

/// Combined byte ceiling one [`FrontCodedFingerprintsStore`] enforces across
/// its fingerprint tables, runs, map capacity, and flights.
///
/// Every [`CeilingCharge`] holds the ceiling and releases its bytes only
/// when it drops, so evicted backing a borrower still pins keeps counting.
#[derive(Debug)]
struct FingerprintCeiling {
    /// Owning cache's byte budget.
    limit: usize,
    /// Bytes every live charge holds.
    used: std::sync::atomic::AtomicUsize,
}

impl FingerprintCeiling {
    /// Charges `ceiling_bytes` against the ceiling, then `ledger_bytes`
    /// (at most `ceiling_bytes`) against `resources`, returning `None` and
    /// rolling the ceiling back when either refuses.
    fn try_charge(
        self: &Arc<Self>,
        resources: &OracleMetadataResources,
        ledger_bytes: usize,
        ceiling_bytes: usize,
    ) -> Option<CeilingCharge> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        self.used
            .try_update(AcqRel, Acquire, |used| {
                used.checked_add(ceiling_bytes)
                    .filter(|&next| next <= self.limit)
            })
            .ok()?;
        let Ok(reservation) = resources.try_reserve_metadata(ledger_bytes) else {
            self.used.fetch_sub(ceiling_bytes, AcqRel);
            return None;
        };
        Some(CeilingCharge {
            bytes: ceiling_bytes,
            ceiling: Arc::clone(self),
            _reservation: reservation,
        })
    }
}

/// One ledger reservation plus its share of a [`FingerprintCeiling`],
/// released together when the last holder drops.
#[derive(Debug)]
pub struct CeilingCharge {
    /// Bytes counted against `ceiling`.
    bytes: usize,
    /// Ceiling the bytes count against.
    ceiling: Arc<FingerprintCeiling>,
    /// Ledger reservation for the charged allocation.
    _reservation: MetadataReservation,
}

impl CeilingCharge {
    /// Wraps `reservation` in its own unbounded ceiling, for builds driven
    /// outside a store.
    #[cfg(any(test, feature = "test-support"))]
    fn detached(reservation: MetadataReservation) -> Self {
        let bytes = reservation.bytes();
        Self {
            bytes,
            ceiling: Arc::new(FingerprintCeiling {
                limit: usize::MAX,
                used: std::sync::atomic::AtomicUsize::new(bytes),
            }),
            _reservation: reservation,
        }
    }
}

impl Drop for CeilingCharge {
    fn drop(&mut self) {
        self.ceiling
            .used
            .fetch_sub(self.bytes, std::sync::atomic::Ordering::AcqRel);
    }
}

/// `entries` map growth reserved before a slot insert, applied once the
/// insert is certain.
struct MapGrowth {
    /// Capacity `entries` grows to.
    cap: usize,
    /// Ledger bytes `cap` occupies.
    bytes: usize,
    /// Charge replacing `map_reservation`.
    reservation: CeilingCharge,
}

/// Reserves `ledger_bytes` against `resources` and `ceiling_bytes` against
/// the store ceiling, unlinking unpinned least-recently-used slots under
/// pressure. Each attempt takes the store lock once; a victim is unlinked
/// under it and dropped after it releases, before the next attempt.
/// Returns `None` once the store is retired or no unpinned slot remains.
fn reserve_unpinned_with_eviction(
    shared: &FingerprintStoreShared,
    resources: &OracleMetadataResources,
    ledger_bytes: usize,
    ceiling_bytes: usize,
) -> Option<CeilingCharge> {
    loop {
        let victim = {
            let mut state = lock_fingerprint_store(shared);
            if state.retired {
                return None;
            }
            if let Some(charge) = state
                .ceiling
                .try_charge(resources, ledger_bytes, ceiling_bytes)
            {
                return Some(charge);
            }
            let victim = state.unlink_lru(true)?;
            state.release_empty_map();
            victim
        };
        drop(victim);
    }
}

impl FrontCodedFingerprintsStoreState {
    /// Creates empty live state bounded by `limit_bytes` combined.
    fn new(limit_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            map_reservation: None,
            map_reserved_bytes: 0,
            clock: 0,
            flights: HashMap::new(),
            generation: 0,
            epoch: 0,
            next_flight: 0,
            retired: false,
            ceiling: Arc::new(FingerprintCeiling {
                limit: limit_bytes,
                used: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    /// Returns the `entries` growth one more slot needs, `Ok(None)` when
    /// capacity remains, reserving it without eviction.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` when the store is retired or the ledger or ceiling
    /// refuses the growth.
    fn reserve_map_growth(
        &self,
        resources: &OracleMetadataResources,
    ) -> Result<Option<MapGrowth>, ()> {
        if self.retired {
            return Err(());
        }
        if self.entries.len() < self.entries.capacity() {
            return Ok(None);
        }
        let cap = self.entries.capacity().saturating_mul(2).max(8);
        let bytes = FrontCodedFingerprintsStore::map_capacity_bytes(cap);
        let reservation = self.ceiling.try_charge(resources, bytes, bytes).ok_or(())?;
        Ok(Some(MapGrowth {
            cap,
            bytes,
            reservation,
        }))
    }

    /// Grows `entries` to `growth`'s reserved capacity.
    fn apply_map_growth(&mut self, growth: Option<MapGrowth>) {
        if let Some(MapGrowth {
            cap,
            bytes,
            reservation,
        }) = growth
        {
            self.entries.reserve(cap.saturating_sub(self.entries.len()));
            self.map_reservation = Some(reservation);
            self.map_reserved_bytes = bytes;
        }
    }

    /// Removes `key`'s flight only when it is flight `id`.
    fn detach_flight(&mut self, key: FlatDictKey, id: u64) -> Option<RunsFlight> {
        if self.flights.get(&key).is_none_or(|flight| flight.id != id) {
            return None;
        }
        let flight = self.flights.remove(&key);
        self.fit_flights();
        flight
    }

    /// Refits the flights map to its live flights, releasing its allocation
    /// when none remain, so the per-flight charge in [`RUNS_FLIGHT_BYTES`]
    /// covers its capacity.
    fn fit_flights(&mut self) {
        if self.flights.is_empty() {
            self.flights = HashMap::new();
        } else {
            self.flights.shrink_to_fit();
        }
    }

    /// Returns whether `entry` belongs to the current generation of a live
    /// store and was not retired, so runs may be elected for or handed to it.
    fn admits(&self, entry: &ResidentFrontCodedFingerprints) -> bool {
        !self.retired
            && entry.generation == self.generation
            && !entry.retired.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Elects `entry`'s role for its runs: a resident hit, a waiter on the
    /// current flight, or a new leader whose flight bytes (`flight_bytes`,
    /// else reserved here without eviction) are charged before the flight
    /// registers. A retired generation or object is refused before any hit.
    fn elect_runs(
        &mut self,
        entry: &ResidentFrontCodedFingerprints,
        store: &Arc<FingerprintStoreShared>,
        flight_bytes: &mut Option<CeilingCharge>,
    ) -> RunsRole {
        if !self.admits(entry) {
            return RunsRole::Refused;
        }
        if let Some(slot) = self.touch(entry.key, FingerprintSlotKind::Runs)
            && let ResidentFingerprintValue::Runs(runs) = &slot.value
        {
            return RunsRole::Hit(Arc::clone(runs));
        }
        if let Some(flight) = self.flights.get(&entry.key) {
            return RunsRole::Wait(Arc::clone(&flight.gate));
        }
        let Some(reservation) = flight_bytes.take().or_else(|| {
            self.ceiling
                .try_charge(&entry.resources, RUNS_FLIGHT_BYTES, RUNS_FLIGHT_BYTES)
        }) else {
            return RunsRole::Reserve;
        };
        let id = self.next_flight;
        self.next_flight = id.wrapping_add(1);
        let gate = Arc::new(SingleFlightGate::new());
        self.flights.insert(
            entry.key,
            RunsFlight {
                id,
                gate: Arc::clone(&gate),
                _reservation: reservation,
            },
        );
        RunsRole::Lead(RunsLeader {
            store: Arc::downgrade(store),
            key: entry.key,
            generation: self.generation,
            id,
            gate,
        })
    }
}

impl ResidentFrontCodedFingerprints {
    /// Returns this dictionary's [`FingerprintRuns`], building them once per
    /// generation through a single-flight leader.
    ///
    /// A resident runs slot is a hit. On a miss one caller is elected leader
    /// under the store lock before any allocation or traversal and builds
    /// outside it; concurrent callers await its gate, returning
    /// cancellation locally, the published runs once cancellation and
    /// retirement are rechecked, `Ok(None)` on refusal, or competing again
    /// after a leader that ended without publishing.
    ///
    /// Returns `Ok(None)` when the store is gone, the entry's generation
    /// retired, or the ledger refuses the flight or the runs after evicting
    /// every unpinned slot; nothing is cached negatively.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires while
    /// waiting or building.
    async fn fingerprint_runs(
        &self,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Option<Arc<FingerprintRuns>>> {
        let mut flight_bytes = None;
        loop {
            check_runs_cancel(cancel)?;
            let Some(store) = self.store.upgrade() else {
                return Ok(None);
            };
            let role = lock_fingerprint_store(&store).elect_runs(self, &store, &mut flight_bytes);
            let gate = match role {
                RunsRole::Hit(runs) => return Ok(Some(runs)),
                RunsRole::Refused => return Ok(None),
                RunsRole::Lead(leader) => {
                    return leader.build(&self.table, &self.resources, cancel);
                }
                RunsRole::Reserve => {
                    flight_bytes = reserve_unpinned_with_eviction(
                        &store,
                        &self.resources,
                        RUNS_FLIGHT_BYTES,
                        RUNS_FLIGHT_BYTES,
                    );
                    if flight_bytes.is_none() {
                        return Ok(None);
                    }
                    continue;
                }
                RunsRole::Wait(gate) => gate,
            };
            drop(store);
            match gate.wait_async(Some(cancel)).await {
                Ok(RunsOutcome::Ready(runs)) => {
                    check_runs_cancel(cancel)?;
                    let current = self
                        .store
                        .upgrade()
                        .is_some_and(|store| lock_fingerprint_store(&store).admits(self));
                    return Ok(current.then_some(runs));
                }
                Ok(RunsOutcome::Refused) => return Ok(None),
                Ok(RunsOutcome::Retry) => {}
                Err(SingleFlightCancelled) => check_runs_cancel(cancel)?,
            }
        }
    }
}

impl CachedFrontCodedFingerprintsEntry {
    /// Returns the [`FingerprintRuns`] of this entry's resident dictionary,
    /// or `Ok(None)` when the entry is query-scoped, its generation retired,
    /// or the ledger refuses the runs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires while
    /// waiting for or building the runs.
    pub async fn resident_fingerprint_runs(
        &self,
        cancel: &CancellationToken,
    ) -> DataFusionResult<Option<Arc<FingerprintRuns>>> {
        match &self.resident {
            Some(resident) => resident.fingerprint_runs(cancel).await,
            None => Ok(None),
        }
    }

    /// Admits this test entry into `store` under `key` and `resources` and
    /// returns it wrapped around its resident handle, or `None` when
    /// admission is refused.
    #[cfg(any(test, feature = "test-support"))]
    pub fn resident_for_test(
        mut self,
        key: FlatDictKey,
        store: &FrontCodedFingerprintsStore,
        resources: &OracleMetadataResources,
    ) -> Option<Arc<Self>> {
        self.resident =
            Some(store.insert_governed(key, &self, resources, store.admission_epoch())?);
        Some(Arc::new(self))
    }
}

#[cfg(test)]
mod fingerprint_store_tests {
    use super::*;

    /// Returns a dictionary key over a fresh tenant and `path`'s object.
    fn test_key(path: &str) -> FlatDictKey {
        FlatDictKey {
            tenant_id: DataTenantId::new_v7(),
            object: ObjectIdentity::from_path(path, None),
            col_id: 0,
            dict_slice_id: 0,
        }
    }

    /// Returns a three-code fingerprint table and a query-scoped entry over it.
    fn test_entry() -> (DictFingerprintTable, CachedFrontCodedFingerprintsEntry) {
        use vortex::array::IntoArray as _;

        let fingerprints = vec![[1_u64, 2], [3, 4], [5, 6]].into_boxed_slice();
        let table = || DictFingerprintTable {
            fingerprints: fingerprints.clone(),
            validity: None,
        };
        let raw =
            vortex::array::arrays::VarBinViewArray::from_iter_str(["a", "b", "c"]).into_array();
        (
            table(),
            CachedFrontCodedFingerprintsEntry::new_for_test(table(), raw),
        )
    }

    /// A table built before a clear never publishes into the next epoch,
    /// and retiring an object unlinks both of its slot kinds and stops a
    /// held handle from electing new runs, while held runs stay readable.
    ///
    /// # Errors
    ///
    /// Propagates a failed runs build.
    #[tokio::test]
    async fn retired_epochs_and_objects_never_publish() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let key = test_key("tenant/retire.vortex");
        let (_, entry) = test_entry();
        let before = resources.process_memory_used_bytes();

        let stale = store.admission_epoch();
        store.clear();
        assert!(
            store
                .insert_governed(key, &entry, &resources, stale)
                .is_none()
        );
        assert_eq!(store.resident_count(), 0);

        let resident = store
            .insert_governed(key, &entry, &resources, store.admission_epoch())
            .ok_or_else(|| DataFusionError::Internal("admission refused".to_owned()))?;
        let cancel = CancellationToken::new();
        let runs = resident
            .fingerprint_runs(&cancel)
            .await?
            .ok_or_else(|| DataFusionError::Internal("runs refused".to_owned()))?;
        assert!(store.resident_bytes() > runs.retained_bytes());

        store.retire_where(|retired| retired.object == key.object);
        assert_eq!(store.resident_count(), 0);
        assert_eq!(store.resident_bytes(), 0);
        assert!(resident.fingerprint_runs(&cancel).await?.is_none());
        assert_eq!(runs.len(), 3, "held runs survive retirement");
        drop((resident, runs, entry));
        assert_eq!(resources.process_memory_used_bytes(), before);
        Ok(())
    }

    /// Retiring the owning cache resolves a pending runs flight, and a
    /// borrower that begins preparation afterwards is refused at lookup,
    /// election, reservation, and publication, leaving nothing charged once
    /// the last handle drops.
    ///
    /// # Errors
    ///
    /// Propagates a failed admission or runs build.
    #[tokio::test]
    async fn reset_1a_retired_store_refuses_late_preparation() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let cache = ImmutableFileCache::new(64 << 20, Some(resources.clone()));
        let store = cache.front_coded_fingerprints();
        let (table, held) = test_entry();
        let epoch = store.admission_epoch();
        let resident = store
            .insert_governed(test_key("tenant/held.vortex"), &held, &resources, epoch)
            .ok_or_else(|| DataFusionError::Internal("admission refused".to_owned()))?;
        let role =
            lock_fingerprint_store(&store.state).elect_runs(&resident, &store.state, &mut None);
        let RunsRole::Lead(leader) = role else {
            return Err(DataFusionError::Internal("expected a leader".to_owned()));
        };
        let gate = Arc::clone(&leader.gate);

        cache.retire();
        let waited = tokio::time::timeout(Duration::from_secs(5), gate.wait_async(None)).await;
        assert!(matches!(waited, Ok(Ok(RunsOutcome::Refused))));
        let cancel = CancellationToken::new();
        assert!(leader.build(&table, &resources, &cancel)?.is_none());
        assert!(resident.fingerprint_runs(&cancel).await?.is_none());

        let key = test_key("tenant/late.vortex");
        let (_, late) = test_entry();
        let epoch = store.admission_epoch();
        assert!(store.insert_governed(key, &late, &resources, epoch).is_none());
        assert!(store.get(key).is_none());
        assert_eq!(store.resident_bytes(), 0);
        drop((resident, held, late, cache));
        assert_eq!(resources.process_memory_used_bytes(), before);
        Ok(())
    }

    /// With abundant process memory, the owner's small budget still bounds
    /// tables, runs, and flights combined: a pinned table keeps a second
    /// table and its own runs out, and once unpinned it is evicted for the
    /// second table.
    ///
    /// # Errors
    ///
    /// Propagates a failed admission, ledger reservation, or runs build.
    #[tokio::test]
    async fn reset_1a_fingerprint_ceiling_binds_before_process_memory() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let refused = || DataFusionError::Internal("admission refused".to_owned());
        let admit = |store: &FrontCodedFingerprintsStore, path: &str| {
            let (_, entry) = test_entry();
            store.insert_governed(test_key(path), &entry, &resources, store.admission_epoch())
        };
        let probe = FrontCodedFingerprintsStore::new();
        drop(admit(&probe, "tenant/probe.vortex").ok_or_else(refused)?);
        let one = probe.resident_bytes();
        let limit = one + (one - FrontCodedFingerprintsStore::map_capacity_bytes(8)) / 2;
        let cache = ImmutableFileCache::new(limit, Some(resources.clone()));
        let store = cache.front_coded_fingerprints();
        let charged = || {
            let state = lock_fingerprint_store(&store.state);
            state.ceiling.used.load(std::sync::atomic::Ordering::Acquire)
        };
        drop(resources.try_reserve_metadata(64 * limit).map_err(|e| {
            DataFusionError::Internal(format!("process memory is not abundant: {e}"))
        })?);

        let first = admit(store, "tenant/a.vortex").ok_or_else(refused)?;
        assert!(admit(store, "tenant/b.vortex").is_none(), "pinned table holds");
        let cancel = CancellationToken::new();
        assert!(first.fingerprint_runs(&cancel).await?.is_none(), "runs exceed");
        assert!(charged() <= limit);

        drop(first);
        let second = admit(store, "tenant/b.vortex").ok_or_else(refused)?;
        assert_eq!(store.resident_count(), 1, "the unpinned table was evicted");
        assert!(charged() <= limit);
        drop(second);
        Ok(())
    }

    /// Cancellation that lands after the build but before publication is
    /// observed under the store lock: nothing is installed, the flight
    /// detaches, waiters see `Retry`, and every charge is released.
    ///
    /// # Errors
    ///
    /// Propagates a failed admission or runs build.
    #[tokio::test]
    async fn cancellation_at_publication_resolves_retry() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let store = FrontCodedFingerprintsStore::new();
        let key = test_key("tenant/cancel.vortex");
        let (table, entry) = test_entry();
        let resident = store
            .insert_governed(key, &entry, &resources, store.admission_epoch())
            .ok_or_else(|| DataFusionError::Internal("admission refused".to_owned()))?;
        let charged = resources.process_memory_used_bytes();

        let role =
            lock_fingerprint_store(&store.state).elect_runs(&resident, &store.state, &mut None);
        let RunsRole::Lead(leader) = role else {
            return Err(DataFusionError::Internal("expected a leader".to_owned()));
        };
        let gate = Arc::clone(&leader.gate);
        let live = CancellationToken::new();
        let runs =
            FingerprintRuns::build(&table, &live, |bytes| leader.reserve(&resources, bytes))?
                .ok_or_else(|| DataFusionError::Internal("runs refused".to_owned()))?;
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            leader
                .publish(&Arc::new(runs), &resources, &cancelled)
                .is_err()
        );
        drop(leader);

        assert!(matches!(
            gate.wait_async(None).await,
            Ok(RunsOutcome::Retry)
        ));
        let state = lock_fingerprint_store(&store.state);
        assert!(state.flights.is_empty());
        assert!(
            !state
                .entries
                .contains_key(&(key, FingerprintSlotKind::Runs))
        );
        drop(state);
        assert_eq!(resources.process_memory_used_bytes(), charged);
        Ok(())
    }

    /// A table with a NULL entry declines its runs during the counting
    /// traversal and returns every charge, while an all-valid table yields
    /// one identity per entry, each in its route bucket.
    ///
    /// # Errors
    ///
    /// Propagates a failed runs build.
    #[test]
    fn null_entries_decline_and_valid_entries_scatter_once() -> DataFusionResult<()> {
        let resources = crate::resources::OracleResources::for_test().metadata();
        let before = resources.process_memory_used_bytes();
        let cancel = CancellationToken::new();
        let reserve = |bytes| {
            resources
                .try_reserve_metadata(bytes)
                .ok()
                .map(CeilingCharge::detached)
        };
        let fingerprints: Box<[[u64; 2]]> = (1..=5_000_u64).map(|i| [i, !i]).collect();
        let nullable = DictFingerprintTable {
            fingerprints: fingerprints.clone(),
            validity: Some((0..5_000).map(|i| i != 4_500).collect()),
        };
        assert!(FingerprintRuns::build(&nullable, &cancel, reserve)?.is_none());
        assert_eq!(resources.process_memory_used_bytes(), before);

        let valid = DictFingerprintTable {
            fingerprints,
            validity: None,
        };
        let runs = FingerprintRuns::build(&valid, &cancel, reserve)?
            .ok_or_else(|| DataFusionError::Internal("runs refused".to_owned()))?;
        assert_eq!(runs.len(), 5_000);
        assert_eq!(runs.record_bytes(), 5_000 * 16);
        for part in 0..1_u32 << FINGERPRINT_RUN_BUCKET_BITS {
            for &fp in runs
                .partition(part, FINGERPRINT_RUN_BUCKET_BITS)
                .unwrap_or_default()
            {
                let route = crate::storage::dictionary::key::KeyHash::of(&fp)
                    .partition(u32::from(FINGERPRINT_RUN_BUCKET_BITS));
                assert_eq!(route, part);
            }
        }
        Ok(())
    }

    /// The flights map never holds more bucket bytes than its live flights
    /// are charged for, while flights register and detach in any order.
    #[test]
    fn flight_charges_cover_the_flight_map() {
        let mut state = FrontCodedFingerprintsStoreState::new(usize::MAX);
        let map_bytes = |cap: usize| {
            if cap == 0 {
                return 0;
            }
            cap.saturating_mul(8).div_ceil(7).next_power_of_two()
                * (std::mem::size_of::<(FlatDictKey, RunsFlight)>() + 1)
                + 16
        };
        let resources = crate::resources::OracleResources::for_test().metadata();
        let keys: Vec<FlatDictKey> = (0..40).map(|i| test_key(&format!("tenant/{i}"))).collect();
        for (id, key) in (0_u64..).zip(&keys) {
            let reservation = resources
                .try_reserve_metadata(RUNS_FLIGHT_BYTES)
                .unwrap_or_else(|e| panic!("flight charge: {e}"));
            state.flights.insert(
                *key,
                RunsFlight {
                    id,
                    gate: Arc::new(SingleFlightGate::new()),
                    _reservation: CeilingCharge::detached(reservation),
                },
            );
            let live = state.flights.len();
            assert!(map_bytes(state.flights.capacity()) <= live * RUNS_FLIGHT_BYTES);
        }
        for (id, key) in (0_u64..40).rev().zip(keys.iter().rev()) {
            drop(state.detach_flight(*key, id));
            let live = state.flights.len();
            assert!(map_bytes(state.flights.capacity()) <= live * RUNS_FLIGHT_BYTES);
        }
    }
}

/// Test access to one resident dictionary's runs store, for contract tests
/// outside this module that drive elections, cancellation, refusal, and
/// eviction without reaching into store internals.
#[cfg(any(test, feature = "test-support"))]
pub mod runs_harness {
    use super::{Arc, CachedFrontCodedFingerprintsEntry, CancellationToken, CeilingCharge, DataFusionError, DataFusionResult, DataTenantId, DictFingerprintTable, FingerprintRuns, FingerprintSlotKind, FlatDictKey, FrontCodedFingerprintsStore, MetadataReservation, ObjectIdentity, OracleMetadataResources, ResidentFingerprintValue, RunsLeader, RunsRole, lock_fingerprint_store};

    /// One dictionary admitted into a fresh store over an isolated ledger.
    pub struct RunsHarness {
        /// Isolated metadata ledger every charge lands in.
        pub resources: OracleMetadataResources,
        /// Store the dictionary is resident in.
        store: FrontCodedFingerprintsStore,
        /// Admitted entry; holding it pins the table slot.
        entry: Option<Arc<CachedFrontCodedFingerprintsEntry>>,
        /// Fingerprint table the runs are built from.
        table: DictFingerprintTable,
    }

    /// A runs leader elected by [`RunsHarness::lead`]; dropping it unbuilt
    /// aborts the flight.
    pub struct HeldLeader(RunsLeader);

    impl HeldLeader {
        /// Builds and publishes the runs as the elected leader.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::Execution`] when `cancel` fires.
        pub fn finish(
            self,
            harness: &RunsHarness,
            cancel: &CancellationToken,
        ) -> DataFusionResult<Option<Arc<FingerprintRuns>>> {
            self.0.build(&harness.table, &harness.resources, cancel)
        }
    }

    /// Builds runs of `fps` (with optional per-entry `validity`) through
    /// the production two-traversal build, charging through `reserve`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires.
    pub fn build_runs(
        fps: &[[u64; 2]],
        validity: Option<Vec<bool>>,
        cancel: &CancellationToken,
        reserve: impl FnMut(usize) -> Option<MetadataReservation>,
    ) -> DataFusionResult<Option<FingerprintRuns>> {
        build_runs_visiting(fps, validity, cancel, reserve, || {})
    }

    /// [`build_runs`], calling `visit` once for every dictionary entry the
    /// build's traversals read.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] when `cancel` fires.
    pub fn build_runs_visiting(
        fps: &[[u64; 2]],
        validity: Option<Vec<bool>>,
        cancel: &CancellationToken,
        mut reserve: impl FnMut(usize) -> Option<MetadataReservation>,
        visit: impl FnMut(),
    ) -> DataFusionResult<Option<FingerprintRuns>> {
        let table = DictFingerprintTable {
            fingerprints: fps.into(),
            validity: validity.map(|v| v.into_iter().collect()),
        };
        let reserve = |bytes| reserve(bytes).map(CeilingCharge::detached);
        FingerprintRuns::build_visiting(&table, cancel, reserve, visit)
    }

    impl RunsHarness {
        /// Admits a dictionary of `fps` (all valid) into a fresh store.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::Internal`] when admission is refused.
        pub fn new(fps: &[[u64; 2]]) -> DataFusionResult<Self> {
            use vortex::array::IntoArray as _;

            let resources = crate::resources::OracleResources::for_test().metadata();
            let store = FrontCodedFingerprintsStore::new();
            let table = DictFingerprintTable {
                fingerprints: fps.into(),
                validity: None,
            };
            let raw = vortex::array::arrays::VarBinViewArray::from_iter_str(
                (0..fps.len()).map(|i| format!("v{i}")),
            )
            .into_array();
            let key = FlatDictKey {
                tenant_id: DataTenantId::new_v7(),
                object: ObjectIdentity::from_path("tenant/runs.vortex", None),
                col_id: 0,
                dict_slice_id: 0,
            };
            let entry = CachedFrontCodedFingerprintsEntry::new_for_test(table.clone(), raw)
                .resident_for_test(key, &store, &resources)
                .ok_or_else(|| DataFusionError::Internal("admission refused".to_owned()))?;
            Ok(Self {
                resources,
                store,
                entry: Some(entry),
                table,
            })
        }

        /// Returns the bytes charged to the ledger.
        pub fn used(&self) -> u64 {
            self.resources.process_memory_used_bytes()
        }

        /// Requests the dictionary's runs as a query would.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::Execution`] when `cancel` fires and
        /// [`DataFusionError::Internal`] once the entry was released.
        pub async fn runs(
            &self,
            cancel: &CancellationToken,
        ) -> DataFusionResult<Option<Arc<FingerprintRuns>>> {
            let entry = self
                .entry
                .as_ref()
                .ok_or_else(|| DataFusionError::Internal("released".to_owned()))?;
            entry.resident_fingerprint_runs(cancel).await
        }

        /// Elects a leader for the runs, or `None` when the caller would hit
        /// resident runs, wait on a flight, or be refused.
        pub fn lead(&self) -> Option<HeldLeader> {
            let resident = self.entry.as_ref()?.resident.as_ref()?;
            match lock_fingerprint_store(&self.store.state).elect_runs(
                resident,
                &self.store.state,
                &mut None,
            ) {
                RunsRole::Lead(leader) => Some(HeldLeader(leader)),
                _ => None,
            }
        }

        /// Returns `(leaders elected, flights registered, runs resident,
        /// table resident)`.
        pub fn census(&self) -> (u64, usize, bool, bool) {
            let state = lock_fingerprint_store(&self.store.state);
            let has = |kind| state.entries.keys().any(|(_, k)| *k == kind);
            (
                state.next_flight,
                state.flights.len(),
                has(FingerprintSlotKind::Runs),
                has(FingerprintSlotKind::Fp128),
            )
        }

        /// Unlinks the least-recently-used unpinned slot and returns whether
        /// it held runs, or `None` when every slot is pinned.
        pub fn evict_unpinned(&self) -> Option<bool> {
            let victim = lock_fingerprint_store(&self.store.state).unlink_lru(true)?;
            Some(matches!(victim, ResidentFingerprintValue::Runs(_)))
        }

        /// Drops the held entry, unpinning the table slot.
        pub fn release_entry(&mut self) {
            self.entry = None;
        }

        /// Retires the store's current generation.
        pub fn clear(&self) {
            self.store.clear();
        }

        /// Reserves all of the ledger's free room except `room` bytes and
        /// returns the holds.
        ///
        /// # Errors
        ///
        /// Returns [`DataFusionError::Internal`] when `room` is not free.
        pub fn fill_ledger(
            &self,
            room: usize,
        ) -> DataFusionResult<Vec<MetadataReservation>> {
            let spare = self
                .resources
                .try_reserve_metadata(room)
                .map_err(|e| DataFusionError::Internal(format!("spare refused: {e}")))?;
            let (mut holds, mut chunk) = (Vec::new(), 1_usize << 40);
            while chunk > 0 {
                match self.resources.try_reserve_metadata(chunk) {
                    Ok(hold) => holds.push(hold),
                    Err(_) => chunk /= 2,
                }
            }
            drop(spare);
            Ok(holds)
        }
    }
}
