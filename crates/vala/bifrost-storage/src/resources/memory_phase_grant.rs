//! Phase-owned merge memory grants shared across concurrent owners.

use std::fmt::{self, Debug, Formatter};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};

use super::{
    MAX_FINITE_ADMISSION_ATTEMPTS, MAX_OWNER_REGION_BYTES, OwnerRegionShare, REGION_MIN,
    TrackedReservation, UNKNOWN_POOL_FALLBACK_GRANT_BYTES,
};

/// Caps and aligns one per-owner working-set share to [`REGION_MIN`] when
/// `>= REGION_MIN` (or 8-byte alignment below [`REGION_MIN`]) so page-rounded
/// owner regions always fit inside [`MergePhaseGrant::admitted_bytes`].
#[inline]
const fn align_owner_share(raw: usize) -> usize {
    let capped = if raw > MAX_OWNER_REGION_BYTES {
        MAX_OWNER_REGION_BYTES
    } else {
        raw
    };
    if capped >= REGION_MIN {
        capped & !(REGION_MIN - 1)
    } else {
        capped & !7
    }
}

/// Aligns an explicit finite working-set request to [`REGION_MIN`] when
/// `>= REGION_MIN` (or 8-byte alignment below [`REGION_MIN`]), rounding up
/// when `owners * rounded_up <= max_total` so explicit requests are never
/// truncated below their minimum working requirement while headroom permits.
#[inline]
const fn align_requested_owner_share(desired: usize, owners: usize, max_total: usize) -> usize {
    let raw = desired.div_ceil(owners);
    let capped = if raw > MAX_OWNER_REGION_BYTES {
        MAX_OWNER_REGION_BYTES
    } else {
        raw
    };
    let rounded_up = if capped >= REGION_MIN {
        let up = capped.saturating_add(REGION_MIN - 1) & !(REGION_MIN - 1);
        if up > MAX_OWNER_REGION_BYTES {
            MAX_OWNER_REGION_BYTES & !(REGION_MIN - 1)
        } else {
            up
        }
    } else {
        capped.saturating_add(7) & !7
    };
    if rounded_up.saturating_mul(owners) <= max_total {
        rounded_up
    } else {
        align_owner_share(max_total / owners)
    }
}

/// Phase-owned memory grant governing one merge phase across all active
/// concurrent owners (outer and nested inner parallelism).
///
/// [`MergePhaseGrant::acquire`] computes active owner concurrency once,
/// deducts retained source backing, routing descriptors, destination
/// reservations, and outstanding output ownership (`retained_bytes`), and
/// admits the phase working set once against the query [`MemoryPool`]:
///
/// - For [`MemoryLimit::Finite`], remaining headroom is reserved once up front
///   so concurrent owners share the pre-admitted working set through
///   [`Self::try_charge_within_grant`] without double-charging the pool or
///   raising exhausted headroom above zero.
/// - For [`MemoryLimit::Infinite`], per-owner shares are capped at
///   [`MAX_OWNER_REGION_BYTES`] (or `requested_working_bytes`), while actual
///   charges are tracked on the phase [`TrackedReservation`].
/// - For [`MemoryLimit::Unknown`], capacity is never treated as a free
///   multi-GiB grant; admission is bounded to `requested_working_bytes` or
///   [`UNKNOWN_POOL_FALLBACK_GRANT_BYTES`] (minus reserved and retained bytes)
///   and verified against the pool reservation.
///
/// Dropping [`MergePhaseGrant`] (on success, error, or cancellation) or
/// calling [`Self::release_grant`] releases 100% of reserved bytes back to the
/// query [`MemoryPool`].
pub struct MergePhaseGrant {
    /// Single phase-owned pool reservation released on [`Self::release_grant`]
    /// or drop.
    reservation: Mutex<TrackedReservation>,
    /// Total working-set bytes admitted for this merge phase across all
    /// [`Self::active_owners`].
    admitted_bytes: usize,
    /// 8-byte-aligned working-set bytes assigned to each active owner.
    per_owner_bytes: usize,
    /// Active owner concurrency computed once at admission (`>= 1`).
    active_owners: usize,
    /// Retained bytes deducted from pool headroom at admission.
    retained_bytes: usize,
    /// Bytes currently charged by owners against this phase grant.
    charged_bytes: AtomicUsize,
    /// Whether [`Self::admitted_bytes`] was pre-reserved up front on
    /// [`Self::reservation`] (`true` for `Finite` and `Unknown`; `false` for
    /// `Infinite`, which tracks actual usage on demand).
    pre_reserved: bool,
}

impl Debug for MergePhaseGrant {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("MergePhaseGrant")
            .field("admitted_bytes", &self.admitted_bytes)
            .field("per_owner_bytes", &self.per_owner_bytes)
            .field("active_owners", &self.active_owners)
            .field("retained_bytes", &self.retained_bytes)
            .field("charged_bytes", &self.charged_bytes())
            .field("reserved_bytes", &self.reserved_bytes())
            .field("pre_reserved", &self.pre_reserved)
            .finish_non_exhaustive()
    }
}

impl MergePhaseGrant {
    /// Constructs a [`MergePhaseGrant`] from an admitted reservation and
    /// validated working-set dimensions.
    fn from_admitted(
        reservation: TrackedReservation,
        admitted_bytes: usize,
        per_owner_bytes: usize,
        active_owners: usize,
        retained_bytes: usize,
        pre_reserved: bool,
    ) -> Self {
        Self {
            reservation: Mutex::new(reservation),
            admitted_bytes,
            per_owner_bytes,
            active_owners,
            retained_bytes,
            charged_bytes: AtomicUsize::new(0),
            pre_reserved,
        }
    }

    /// Acquires and pre-admits a stable [`MergePhaseGrant`] for one merge
    /// phase against `pool`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` rejects the
    /// reservation.
    pub fn acquire(
        pool: &Arc<dyn MemoryPool>,
        name: impl Into<String>,
        active_owners: usize,
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
    ) -> DataFusionResult<Self> {
        Self::acquire_with_floor(
            pool,
            name,
            active_owners,
            retained_bytes,
            requested_working_bytes,
            0,
        )
    }

    /// Acquires and pre-admits a [`MergePhaseGrant`] enforcing an optional
    /// minimum `floor_bytes`.
    ///
    /// Always deducts `retained_bytes` before probing or admitting working
    /// bytes on a finite pool so retained allocations are never starved.
    /// Aligns per-owner shares to [`REGION_MIN`] when `>= REGION_MIN` so
    /// page-rounded owner regions always fit inside [`Self::admitted_bytes`].
    /// When `floor_bytes > 0`, halves an oversized request down to
    /// `floor_bytes` to fit available headroom and refuses with
    /// [`DataFusionError::ResourcesExhausted`] if headroom falls below
    /// `floor_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` rejects the
    /// reservation or available headroom is below `floor_bytes`.
    pub fn acquire_with_floor(
        pool: &Arc<dyn MemoryPool>,
        name: impl Into<String>,
        active_owners: usize,
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
        floor_bytes: usize,
    ) -> DataFusionResult<Self> {
        let owners = active_owners.max(1);
        let max_phase_bytes = owners.saturating_mul(MAX_OWNER_REGION_BYTES);
        match pool.memory_limit() {
            MemoryLimit::Finite(limit) => Self::acquire_finite(
                pool,
                name,
                (limit, owners, max_phase_bytes),
                retained_bytes,
                requested_working_bytes,
                floor_bytes,
            ),
            MemoryLimit::Infinite => Ok(Self::acquire_infinite(
                TrackedReservation::new(name, pool),
                owners,
                max_phase_bytes,
                retained_bytes,
                requested_working_bytes,
            )),
            MemoryLimit::Unknown => Self::acquire_unknown(
                pool,
                TrackedReservation::new(name, pool),
                owners,
                max_phase_bytes,
                retained_bytes,
                requested_working_bytes,
            ),
        }
    }

    /// Acquires a pre-reserved grant from a finite [`MemoryPool`], probing for
    /// parked depot reclaim when `requested_working_bytes` exceeds immediate
    /// headroom and retrying up to [`MAX_FINITE_ADMISSION_ATTEMPTS`] on sibling
    /// contention.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when available headroom
    /// is below `floor_bytes` or the pool rejects the reservation after retries.
    fn acquire_finite(
        pool: &Arc<dyn MemoryPool>,
        name: impl Into<String>,
        (limit, owners, max_phase_bytes): (usize, usize, usize),
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
        floor_bytes: usize,
    ) -> DataFusionResult<Self> {
        let raw_avail = limit.saturating_sub(retained_bytes);
        if floor_bytes > 0 && raw_avail.saturating_sub(pool.reserved()) < floor_bytes {
            return Err(DataFusionError::ResourcesExhausted(String::new()));
        }
        let mut reservation = TrackedReservation::new(name, pool);
        let mut attempts = 0usize;
        loop {
            let headroom = raw_avail.saturating_sub(pool.reserved());
            if let Some((req_admitted, req_per_owner)) = Self::try_probe_finite_request(
                &mut reservation,
                requested_working_bytes,
                (headroom, raw_avail, owners, max_phase_bytes, retained_bytes),
            )? {
                return Ok(Self::from_admitted(
                    reservation,
                    req_admitted,
                    req_per_owner,
                    owners,
                    retained_bytes,
                    true,
                ));
            }
            let headroom = raw_avail.saturating_sub(pool.reserved());
            let desired = Self::fit_finite_desired(
                headroom,
                raw_avail,
                max_phase_bytes,
                requested_working_bytes,
                floor_bytes,
            )?;
            let mut per_owner_bytes = align_owner_share(desired / owners);
            if floor_bytes > 0 && per_owner_bytes.saturating_mul(owners) < floor_bytes {
                per_owner_bytes = align_requested_owner_share(
                    floor_bytes.max(desired),
                    owners,
                    headroom.min(max_phase_bytes),
                );
            }
            let admitted_bytes = per_owner_bytes.saturating_mul(owners);
            if admitted_bytes == 0 {
                if floor_bytes > 0 {
                    return Err(DataFusionError::ResourcesExhausted(String::new()));
                }
                return Ok(Self::from_admitted(
                    reservation,
                    0,
                    0,
                    owners,
                    retained_bytes,
                    true,
                ));
            }
            match reservation.try_grow_to(admitted_bytes) {
                Ok(()) => {
                    return Ok(Self::from_admitted(
                        reservation,
                        admitted_bytes,
                        per_owner_bytes,
                        owners,
                        retained_bytes,
                        true,
                    ));
                }
                Err(DataFusionError::ResourcesExhausted(_))
                    if attempts + 1 < MAX_FINITE_ADMISSION_ATTEMPTS =>
                {
                    attempts += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Probes a finite pool for `req_admitted + retained_bytes` when the caller
    /// requested more working bytes than immediate headroom so parked depot
    /// buffers can be reclaimed without ever starving `retained_bytes`.
    ///
    /// # Errors
    ///
    /// Propagates any error from syncing the probed reservation back to
    /// `req_admitted`.
    fn try_probe_finite_request(
        reservation: &mut TrackedReservation,
        requested_working_bytes: Option<usize>,
        (headroom, raw_avail, owners, max_phase_bytes, retained_bytes): (
            usize,
            usize,
            usize,
            usize,
            usize,
        ),
    ) -> DataFusionResult<Option<(usize, usize)>> {
        let Some(req) = requested_working_bytes else {
            return Ok(None);
        };
        let req_capped = req.min(max_phase_bytes).min(raw_avail);
        let req_per_owner = align_owner_share(req_capped / owners);
        let req_admitted = req_per_owner.saturating_mul(owners);
        if req_admitted > headroom
            && req_admitted > 0
            && let Some(probe_total) = req_admitted.checked_add(retained_bytes)
            && reservation.try_grow_to(probe_total).is_ok()
        {
            if retained_bytes > 0 {
                reservation.sync_exact(req_admitted)?;
            }
            return Ok(Some((req_admitted, req_per_owner)));
        }
        Ok(None)
    }

    /// Fits the desired finite working-set bytes to `headroom`, halving down to
    /// `floor_bytes` when a floor is enforced.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `floor_bytes > 0` and
    /// available headroom cannot satisfy `floor_bytes`.
    fn fit_finite_desired(
        headroom: usize,
        raw_avail: usize,
        max_phase_bytes: usize,
        requested_working_bytes: Option<usize>,
        floor_bytes: usize,
    ) -> DataFusionResult<usize> {
        if floor_bytes == 0 {
            return Ok(requested_working_bytes
                .map_or(headroom, |req| req.min(headroom))
                .min(max_phase_bytes));
        }
        if headroom < floor_bytes {
            return Err(DataFusionError::ResourcesExhausted(String::new()));
        }
        let mut target =
            requested_working_bytes.map_or(headroom, |req| req.min(max_phase_bytes).min(raw_avail));
        while target > headroom && target / 2 >= floor_bytes {
            target /= 2;
        }
        let fitted = target.min(headroom);
        if fitted < floor_bytes {
            return Err(DataFusionError::ResourcesExhausted(String::new()));
        }
        Ok(fitted)
    }

    /// Builds an on-demand grant for an [`MemoryLimit::Infinite`] pool, capping
    /// each owner at [`MAX_OWNER_REGION_BYTES`].
    fn acquire_infinite(
        reservation: TrackedReservation,
        owners: usize,
        max_phase_bytes: usize,
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
    ) -> Self {
        let per_owner_bytes = match requested_working_bytes {
            Some(req) => (req.min(max_phase_bytes) / owners).min(MAX_OWNER_REGION_BYTES) & !7,
            None => MAX_OWNER_REGION_BYTES,
        };
        let admitted_bytes = per_owner_bytes.saturating_mul(owners);
        Self::from_admitted(
            reservation,
            admitted_bytes,
            per_owner_bytes,
            owners,
            retained_bytes,
            false,
        )
    }

    /// Acquires a bounded pre-reserved grant from a [`MemoryLimit::Unknown`]
    /// pool, halving per-owner shares on pool exhaustion until admitted or
    /// zero.
    ///
    /// # Errors
    ///
    /// Propagates non-exhaustion pool errors returned by
    /// [`TrackedReservation::try_grow_to`].
    fn acquire_unknown(
        pool: &Arc<dyn MemoryPool>,
        mut reservation: TrackedReservation,
        owners: usize,
        max_phase_bytes: usize,
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
    ) -> DataFusionResult<Self> {
        let desired = match requested_working_bytes {
            Some(req) => req.min(max_phase_bytes),
            None => UNKNOWN_POOL_FALLBACK_GRANT_BYTES
                .saturating_sub(pool.reserved())
                .saturating_sub(retained_bytes)
                .min(max_phase_bytes),
        };
        let mut per_owner_bytes = (desired / owners).min(MAX_OWNER_REGION_BYTES) & !7;
        loop {
            let admitted_bytes = per_owner_bytes.saturating_mul(owners);
            if admitted_bytes == 0 {
                return Ok(Self::from_admitted(
                    reservation,
                    0,
                    0,
                    owners,
                    retained_bytes,
                    true,
                ));
            }
            match reservation.try_grow_to(admitted_bytes) {
                Ok(()) => {
                    return Ok(Self::from_admitted(
                        reservation,
                        admitted_bytes,
                        per_owner_bytes,
                        owners,
                        retained_bytes,
                        true,
                    ));
                }
                Err(DataFusionError::ResourcesExhausted(_)) => {
                    per_owner_bytes = (per_owner_bytes / 2) & !7;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Returns the immutable per-owner working-set share derived from this
    /// phase grant.
    #[inline]
    #[must_use]
    pub const fn owner_share(&self) -> OwnerRegionShare {
        OwnerRegionShare {
            bytes: self.per_owner_bytes,
            owner_count: self.active_owners,
        }
    }

    /// Returns the total admitted working-set bytes across all active owners.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn admitted_bytes(&self) -> usize {
        self.admitted_bytes
    }

    /// Returns the active owner concurrency computed once at admission.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn active_owners(&self) -> usize {
        self.active_owners
    }

    /// Returns the retained bytes deducted from headroom at admission.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Returns the working-set bytes currently charged against this grant.
    #[inline]
    #[must_use]
    pub fn charged_bytes(&self) -> usize {
        self.charged_bytes.load(AtomicOrdering::Acquire)
    }

    /// Returns the bytes currently reserved against the underlying
    /// [`MemoryPool`] by this grant's [`TrackedReservation`].
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.reservation
            .lock()
            .map_or(0, |guard| guard.reserved_bytes())
    }

    /// Returns unspent pre-reserved headroom still available inside this phase
    /// grant (`reserved_bytes.saturating_sub(charged_bytes)`).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn unspent_bytes(&self) -> usize {
        self.reserved_bytes().saturating_sub(self.charged_bytes())
    }

    /// Charges `bytes` of working-set usage against this phase grant without
    /// double-charging the underlying [`MemoryPool`].
    ///
    /// For pre-reserved grants ([`MemoryLimit::Finite`] and
    /// [`MemoryLimit::Unknown`]), bytes within [`Self::admitted_bytes`] are
    /// accounted atomically with zero additional pool calls. For
    /// [`MemoryLimit::Infinite`] grants, actual usage is tracked on the phase
    /// [`TrackedReservation`] up to [`Self::admitted_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if charging `bytes`
    /// would exceed [`Self::admitted_bytes`], or
    /// [`DataFusionError::Execution`] if the internal reservation mutex is
    /// poisoned on an unbounded-pool grant.
    pub fn try_charge_within_grant(&self, bytes: usize) -> DataFusionResult<()> {
        if bytes == 0 {
            return Ok(());
        }
        if self.pre_reserved {
            let mut current = self.charged_bytes.load(AtomicOrdering::Acquire);
            loop {
                let next = current
                    .checked_add(bytes)
                    .filter(|&total| total <= self.admitted_bytes)
                    .ok_or_else(|| {
                        DataFusionError::ResourcesExhausted(format!(
                            "merge phase grant exhausted: requested {bytes} bytes with {current} charged of {} admitted",
                            self.admitted_bytes
                        ))
                    })?;
                match self.charged_bytes.compare_exchange_weak(
                    current,
                    next,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => return Ok(()),
                    Err(observed) => current = observed,
                }
            }
        }

        let mut guard = self.reservation.lock().map_err(|_| {
            DataFusionError::Execution("merge phase grant reservation lock poisoned".to_string())
        })?;
        let current = self.charged_bytes.load(AtomicOrdering::Acquire);
        let next = current
            .checked_add(bytes)
            .filter(|&total| total <= self.admitted_bytes)
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "merge phase grant exhausted: requested {bytes} bytes with {current} charged of {} admitted",
                    self.admitted_bytes
                ))
            })?;
        guard.sync_exact(next)?;
        self.charged_bytes.store(next, AtomicOrdering::Release);
        Ok(())
    }

    /// Releases `bytes` of previously charged working-set usage back into this
    /// phase grant for reuse by sibling or subsequent owners in the same
    /// phase.
    ///
    /// For pre-reserved grants, the underlying pool reservation remains held
    /// until [`Self::release_grant`] or drop. For [`MemoryLimit::Infinite`]
    /// grants, the phase [`TrackedReservation`] is shrunk to match remaining
    /// charged bytes.
    pub fn release_within_grant(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if self.pre_reserved {
            let _ = self.charged_bytes.try_update(
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
                |current| Some(current.saturating_sub(bytes)),
            );
            return;
        }
        if let Ok(mut guard) = self.reservation.lock() {
            let current = self.charged_bytes.load(AtomicOrdering::Acquire);
            let next = current.saturating_sub(bytes);
            let _ = guard.sync_exact(next);
            self.charged_bytes.store(next, AtomicOrdering::Release);
        }
    }

    /// Explicitly releases 100% of this phase grant's reserved bytes back to
    /// the query [`MemoryPool`] and zeroes its admitted and charged counters.
    ///
    /// Dropping [`MergePhaseGrant`] also releases 100% of reserved bytes
    /// automatically on success, error, or cancellation.
    #[cfg(test)]
    pub(crate) fn release_grant(&mut self) {
        self.admitted_bytes = 0;
        self.per_owner_bytes = 0;
        self.charged_bytes.store(0, AtomicOrdering::Release);
        let reservation = self
            .reservation
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = reservation.sync_exact(0);
    }
}
