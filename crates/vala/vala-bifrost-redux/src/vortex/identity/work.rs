//! Caller-owned work limits, shared memory reservations, interruption checks,
//! and operation-local probes for exact identifier indexes.
//!
//! [`IdentityWork`] wraps [`crate::vortex::text::TextWork`] so every memory
//! reservation, `Drop` release, and moving-reallocation peak check shares the
//! single existing Vortex text reservation owner while adding pre-growth
//! cancellation checks, [`IdentityError`] mapping, and identifier-specific
//! [`IdentityObservations`].

use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Instant;

use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use super::error::IdentityError;
use crate::vortex::text::{
    Charge, ChargeKind, Charged as TextCharged, Observations, SearchError, TextWork,
};

/// One metered work dimension and its maximum units between checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkUnit {
    /// Batch or posting row coordinates examined.
    Rows,
    /// Distinct dictionary keys or repeated-link elements examined.
    Keys,
}

impl WorkUnit {
    /// Every metered dimension in slot order.
    #[cfg(test)]
    pub(super) const ALL: [Self; 2] = [Self::Rows, Self::Keys];

    /// Returns the maximum units processed between two interruption checks.
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Self::Rows => 8_192,
            Self::Keys => 1_024,
        }
    }

    /// Returns the dimension's slot in per-dimension arrays.
    const fn index(self) -> usize {
        match self {
            Self::Rows => 0,
            Self::Keys => 1,
        }
    }
}

/// Maps a [`SearchError`] from the shared [`TextWork`] owner into [`IdentityError`].
fn map_search_error(error: SearchError) -> IdentityError {
    match error {
        SearchError::Resource { detail } => IdentityError::Resource { detail },
        SearchError::Cancelled { detail } => IdentityError::Cancelled { detail },
        SearchError::Deadline { detail } => IdentityError::Deadline { detail },
        SearchError::Invalid { detail }
        | SearchError::Corrupt { detail }
        | SearchError::Profile { detail } => IdentityError::Invalid { detail },
    }
}

/// Reservation-only byte admission held against [`IdentityWork`] without
/// allocating an extra backing vector, releasing its reservation on drop.
#[derive(Debug)]
pub(super) struct IdentityCharge {
    /// Underlying shared pool and grant reservation.
    inner: Charge,
}

/// A vector whose every capacity change is checked for cancellation and
/// admitted through [`TextCharged`] before growth.
///
/// When `active_len` is `Some(n)` after an in-place deduplication, only
/// `&inner[..n]` is exposed while the underlying reservation continues covering
/// the full buffer capacity until dropped.
#[derive(Debug)]
pub struct Charged<T> {
    /// Shared reservation-backed buffer from `vortex::text`.
    inner: TextCharged<T>,
    /// Optional shrunk logical length after in-place deduplication.
    active_len: Option<usize>,
}

impl<T> Charged<T> {
    /// Creates an empty buffer with no reserved bytes.
    #[must_use]
    pub(in crate::vortex) fn new(work: &IdentityWork, kind: ChargeKind) -> Self {
        Self {
            inner: TextCharged::new(&work.inner, kind),
            active_len: None,
        }
    }

    /// Creates a buffer with room for exactly `capacity` elements after
    /// checking cancellation and deadline.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`], [`IdentityError::Deadline`], or
    /// [`IdentityError::Resource`] when interrupted or refused before growth;
    /// nothing is allocated in that case.
    pub(in crate::vortex) fn with_capacity(
        capacity: usize,
        work: &mut IdentityWork,
        kind: ChargeKind,
    ) -> Result<Self, IdentityError> {
        if capacity > 0 {
            work.check_for_growth()?;
        }
        let inner = TextCharged::with_capacity(capacity, &mut work.inner, kind)
            .map_err(map_search_error)?;
        Ok(Self {
            inner,
            active_len: None,
        })
    }

    /// Appends one element, checking interruption and reserving capacity only
    /// when existing spare capacity is exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] if called after in-place
    /// deduplication locked logical length, or [`IdentityError::Cancelled`],
    /// [`IdentityError::Deadline`], or [`IdentityError::Resource`] when growth
    /// is interrupted or refused.
    ///
    /// # Panics
    ///
    /// Panics if `work` does not own this buffer's reservation (enforced by
    /// [`crate::vortex::text::TextWork`]).
    pub fn push(&mut self, item: T, work: &mut IdentityWork) -> Result<(), IdentityError> {
        if self.active_len.is_some() {
            return Err(IdentityError::invalid(
                "cannot append to a deduplicated Charged buffer",
            ));
        }
        if self.inner.len() == self.inner.capacity() {
            work.check_for_growth()?;
        }
        self.inner
            .push(item, &mut work.inner)
            .map_err(map_search_error)
    }

    /// Sorts elements in place without changing capacity.
    pub fn sort_unstable_by(&mut self, compare: impl FnMut(&T, &T) -> std::cmp::Ordering) {
        let slice = &mut **self;
        slice.sort_unstable_by(compare);
    }

    /// Deduplicates consecutive equal elements in place by shifting unique
    /// elements to the front and locking the logical length without dropping
    /// the backing reservation.
    pub fn dedup_in_place(&mut self, mut same: impl FnMut(&T, &T) -> bool) {
        let len = self.len();
        if len <= 1 {
            return;
        }
        let mut write = 1usize;
        for read in 1..len {
            let is_dup = {
                let slice = &*self.inner;
                same(&slice[write - 1], &slice[read])
            };
            if !is_dup {
                if write != read {
                    self.inner.swap(write, read);
                }
                write += 1;
            }
        }
        self.active_len = Some(write);
    }

    /// Transfers ownership of the backing vector without copying and releases
    /// its reservation on drop.
    #[must_use]
    pub fn into_owned_vec(self) -> Vec<T> {
        let mut owned = self.inner.into_vec();
        if let Some(len) = self.active_len {
            owned.truncate(len);
        }
        owned
    }
}

impl<T: Ord> Charged<T> {
    /// Sorts and deduplicates elements in place without changing capacity.
    pub fn sort_and_dedup(&mut self) {
        let slice = &mut **self;
        slice.sort_unstable();
        self.dedup_in_place(|left, right| left == right);
    }
}

impl<T: Copy> Charged<T> {
    /// Appends a slice, checking interruption and reserving capacity only when
    /// existing spare capacity cannot hold `items`.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] if called after in-place
    /// deduplication, or [`IdentityError::Cancelled`],
    /// [`IdentityError::Deadline`], or [`IdentityError::Resource`] when growth
    /// is interrupted or refused.
    ///
    /// # Panics
    ///
    /// Panics if `work` does not own this buffer's reservation (enforced by
    /// [`crate::vortex::text::TextWork`]).
    pub fn extend_from_slice(
        &mut self,
        items: &[T],
        work: &mut IdentityWork,
    ) -> Result<(), IdentityError> {
        if self.active_len.is_some() {
            return Err(IdentityError::invalid(
                "cannot extend a deduplicated Charged buffer",
            ));
        }
        if self
            .inner
            .len()
            .checked_add(items.len())
            .is_none_or(|needed| needed > self.inner.capacity())
        {
            work.check_for_growth()?;
        }
        self.inner
            .extend_from_slice(items, &mut work.inner)
            .map_err(map_search_error)
    }

    /// Appends `count` copies of `value`, checking interruption and reserving
    /// capacity only when existing spare capacity cannot hold `count` items.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Invalid`] if called after in-place
    /// deduplication, or [`IdentityError::Cancelled`],
    /// [`IdentityError::Deadline`], or [`IdentityError::Resource`] when growth
    /// is interrupted or refused.
    ///
    /// # Panics
    ///
    /// Panics if `work` does not own this buffer's reservation (enforced by
    /// [`crate::vortex::text::TextWork`]).
    pub fn extend_filled(
        &mut self,
        count: usize,
        value: T,
        work: &mut IdentityWork,
    ) -> Result<(), IdentityError> {
        if self.active_len.is_some() {
            return Err(IdentityError::invalid(
                "cannot extend a deduplicated Charged buffer",
            ));
        }
        if self
            .inner
            .len()
            .checked_add(count)
            .is_none_or(|needed| needed > self.inner.capacity())
        {
            work.check_for_growth()?;
        }
        self.inner
            .extend_filled(count, value, &mut work.inner)
            .map_err(map_search_error)
    }
}

impl<T> Deref for Charged<T> {
    type Target = [T];

    /// Borrows the active elements as an immutable slice.
    fn deref(&self) -> &[T] {
        match self.active_len {
            Some(len) => &self.inner[..len],
            None => &self.inner,
        }
    }
}

impl<T> DerefMut for Charged<T> {
    /// Borrows the active elements mutably; length and capacity cannot change.
    fn deref_mut(&mut self) -> &mut [T] {
        match self.active_len {
            Some(len) => &mut self.inner[..len],
            None => &mut self.inner,
        }
    }
}

/// Operation-local counters recorded only when diagnostics are enabled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentityObservations {
    /// Buffer capacity increases observed on the shared pool owner.
    pub growths: usize,
    /// Capacity increases not covered by a live reservation.
    pub unadmitted_growths: usize,
    /// Capacity increases observed after a refused reservation.
    pub refused_growths: usize,
    /// Successful reservation growths.
    pub admissions: usize,
    /// Refused reservation growths, including output refusals.
    pub refusals: usize,
    /// Refused output reservations.
    pub output_refusals: usize,
    /// Highest held bytes sampled after an admission, starting at reset.
    pub peak_bytes: usize,
    /// Bloom pruning checks performed against an optional Bloom range.
    pub bloom_probes: usize,
    /// Lookups pruned by a Bloom filter before reading directory or row ranges.
    pub bloom_pruned: usize,
    /// Bloom filter pages lazily checksummed and probed.
    pub bloom_pages_validated: usize,
    /// Key-directory pages lazily checksummed and probed.
    pub directory_pages_read: usize,
    /// Total index bytes read or checksummed during open or lookup operations.
    pub bytes_touched: usize,
    /// Exact directory or row-coordinate range reads performed.
    pub lookup_range_reads: usize,
    /// Full binary or UTF-8 key equality comparisons performed.
    pub full_key_comparisons: usize,
    /// Exact input batch scans performed when index coverage was absent.
    pub exact_fallback_scans: usize,
    /// Message-body Variant values decoded during full-detail selection.
    pub body_decodes: usize,
    /// Cancellation and deadline checks executed.
    pub polls: usize,
    /// Metered work chunks recorded.
    pub chunks: usize,
    /// Completed work units per [`WorkUnit`].
    completed: [usize; 2],
    /// Closed per-dimension intervals between checks when interval recording is enabled.
    #[cfg(test)]
    intervals: Option<[Vec<usize>; 2]>,
    /// Open work units since the latest check.
    #[cfg(test)]
    open: [usize; 2],
}

impl IdentityObservations {
    /// Builds an observation snapshot merging shared [`TextWork`] reservation
    /// metrics with identity-specific counters.
    #[must_use]
    pub fn snapshot(&self, text_obs: Option<&Observations>) -> Self {
        let mut out = self.clone();
        if let Some(obs) = text_obs {
            out.growths = obs.growths;
            out.unadmitted_growths = obs.unadmitted_growths;
            out.refused_growths = obs.refused_growths;
            out.admissions = obs.admissions;
            out.refusals = obs.refusals;
            out.output_refusals = obs.output_refusals;
            out.peak_bytes = obs.peak_bytes;
        }
        out
    }

    /// Returns the units of `unit` completed since reset.
    #[must_use]
    pub const fn completed_units(&self, unit: WorkUnit) -> usize {
        self.completed[unit.index()]
    }

    /// Returns closed intervals between checks plus the open interval at exit.
    #[cfg(test)]
    #[must_use]
    pub fn intervals_including_exit(&self, unit: WorkUnit) -> Vec<usize> {
        let slot = unit.index();
        let mut intervals = self
            .intervals
            .as_ref()
            .map_or_else(Vec::new, |history| history[slot].clone());
        intervals.push(self.open[slot]);
        intervals
    }

    /// Adds `amount` to `counter` and notifies any active test diagnostic observer.
    fn add(counter: &mut usize, amount: usize) {
        #[cfg(test)]
        note_identity_update();
        *counter = counter.saturating_add(amount);
    }

    /// Records one metered chunk of `units` in `unit`.
    fn worked(&mut self, unit: WorkUnit, units: usize) {
        let slot = unit.index();
        Self::add(&mut self.chunks, 1);
        Self::add(&mut self.completed[slot], units);
        #[cfg(test)]
        Self::add(&mut self.open[slot], units);
    }

    /// Records one cancellation/deadline check and closes active intervals.
    fn polled(&mut self) {
        Self::add(&mut self.polls, 1);
        #[cfg(test)]
        for unit in WorkUnit::ALL {
            let slot = unit.index();
            let closed = std::mem::take(&mut self.open[slot]);
            if let Some(history) = self.intervals.as_mut() {
                #[cfg(test)]
                note_identity_update();
                history[slot].push(closed);
            }
        }
    }

    /// Enables per-interval recording.
    #[cfg(test)]
    fn record_intervals(&mut self) {
        self.intervals.get_or_insert_with(Default::default);
    }
}

/// Independent `#[cfg(test)]` raw coordinate and repeated-element interval
/// trace recorded directly at read sites and closed at real `cancel.is_cancelled()`
/// polls without reading [`IdentityObservations`] or `IdentityWork::advance`.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct RawWorkIntervals {
    /// Raw coordinate reads closed at each poll, including the open tail at exit.
    pub(crate) coordinate_intervals: Vec<usize>,
    /// Raw repeated-element reads closed at each poll, including the open tail at exit.
    pub(crate) repeated_intervals: Vec<usize>,
    /// Total raw coordinate reads observed.
    pub(crate) total_coordinates: usize,
    /// Total raw repeated-element reads observed.
    pub(crate) total_repeated_elements: usize,
}

/// Thread-local accumulator tracking open raw coordinate/repeated-element intervals.
#[cfg(test)]
#[derive(Debug, Default)]
struct RawWorkTrace {
    /// Coordinate reads since the previous poll.
    coord_open: usize,
    /// Repeated-element reads since the previous poll.
    repeated_open: usize,
    /// Closed interval history and totals.
    out: RawWorkIntervals,
}

#[cfg(test)]
thread_local! {
    /// Active raw coordinate and repeated-element observation scope on this thread.
    static RAW_WORK_TRACE: std::cell::RefCell<Option<RawWorkTrace>> =
        const { std::cell::RefCell::new(None) };
}

/// Records one raw decoded coordinate read independently of work accounting.
#[cfg(test)]
pub(super) fn record_raw_coordinate_read() {
    RAW_WORK_TRACE.with(|cell| {
        if let Some(trace) = cell.borrow_mut().as_mut() {
            trace.coord_open += 1;
            trace.out.total_coordinates += 1;
        }
    });
}

/// Records one raw repeated-element read independently of work accounting.
#[cfg(test)]
pub(super) fn record_raw_repeated_read() {
    RAW_WORK_TRACE.with(|cell| {
        if let Some(trace) = cell.borrow_mut().as_mut() {
            trace.repeated_open += 1;
            trace.out.total_repeated_elements += 1;
        }
    });
}

/// Flushes open raw coordinate/element intervals at one real poll site.
#[cfg(test)]
fn flush_raw_work_intervals_at_poll() {
    RAW_WORK_TRACE.with(|cell| {
        if let Some(trace) = cell.borrow_mut().as_mut() {
            let coords = std::mem::take(&mut trace.coord_open);
            let repeated = std::mem::take(&mut trace.repeated_open);
            trace.out.coordinate_intervals.push(coords);
            trace.out.repeated_intervals.push(repeated);
        }
    });
}

/// Returns total raw coordinates observed in the active raw trace, or `0`.
#[cfg(test)]
fn current_raw_coordinate_count() -> usize {
    RAW_WORK_TRACE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or(0, |t| t.out.total_coordinates)
    })
}

/// Runs `operation` while collecting independent raw coordinate and repeated-element
/// intervals closed at every real cancellation/deadline poll, including the final
/// open interval at exit.
#[cfg(test)]
pub(crate) fn observe_raw_work_intervals_for_test<R>(
    operation: impl FnOnce() -> R,
) -> (R, RawWorkIntervals) {
    let previous = RAW_WORK_TRACE.with(|cell| cell.replace(Some(RawWorkTrace::default())));
    let result = operation();
    let mut trace = RAW_WORK_TRACE
        .with(|cell| cell.replace(previous))
        .unwrap_or_default();
    trace.out.coordinate_intervals.push(trace.coord_open);
    trace.out.repeated_intervals.push(trace.repeated_open);
    (result, trace.out)
}

/// Identity-specific diagnostic counter operations observed on the current
/// thread during test execution.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct IdentityDiagnosticOps {
    /// Identity counter updates observed through [`IdentityObservations`].
    pub(crate) updates: usize,
}

#[cfg(test)]
thread_local! {
    /// Active identity-specific diagnostic counter scope on this thread.
    static IDENTITY_DIAGNOSTIC_OPS: std::cell::Cell<Option<IdentityDiagnosticOps>> =
        const { std::cell::Cell::new(None) };
}

/// Records one identity-specific diagnostic counter update when an observation scope is active.
#[cfg(test)]
fn note_identity_update() {
    IDENTITY_DIAGNOSTIC_OPS.with(|cell| {
        if let Some(mut ops) = cell.get() {
            ops.updates += 1;
            cell.set(Some(ops));
        }
    });
}

/// Runs `operation` while counting identity-specific diagnostic counter
/// updates on the current thread.
#[cfg(test)]
pub(crate) fn observe_identity_diagnostics_for_test<R>(
    operation: impl FnOnce() -> R,
) -> (R, IdentityDiagnosticOps) {
    let previous =
        IDENTITY_DIAGNOSTIC_OPS.with(|cell| cell.replace(Some(IdentityDiagnosticOps::default())));
    let result = operation();
    let ops = IDENTITY_DIAGNOSTIC_OPS
        .with(|cell| cell.replace(previous))
        .unwrap_or_default();
    (result, ops)
}

/// Test-only fault injection armed at real work and reservation seams without
/// shortening normal `WorkUnit` chunk intervals.
#[cfg(test)]
#[derive(Debug, Default)]
struct Faults {
    /// Offset added to the monotonic clock reading.
    skew: std::time::Duration,
    /// Cancel token just before the next buffer growth reservation.
    cancel_before_growth: bool,
    /// Refuse the next reservation of this kind on the shared work context.
    refuse_scratch: bool,
    /// Trigger cancellation once poll count reaches this 1-based threshold.
    cancel_at_poll: Option<usize>,
    /// Trigger cancellation once observed raw decoded coordinates reach this threshold.
    cancel_after_raw_coords: Option<usize>,
    /// Advance clock past deadline once observed raw decoded coordinates reach this threshold.
    expire_after_raw_coords: Option<usize>,
    /// Internal poll counter active even when observations are disabled.
    poll_count: usize,
}

/// One operation's finite memory grant, work meter, interruption state, and probe.
///
/// Wraps [`TextWork`] as the single owner of memory reservations, `Drop`
/// cleanup, and moving-reallocation peak tracking.
#[derive(Debug)]
pub struct IdentityWork {
    /// Shared reservation and pool owner.
    inner: TextWork,
    /// Caller-owned cancellation token.
    cancel: CancellationToken,
    /// Caller-owned monotonic deadline.
    deadline: Instant,
    /// Units per dimension since the previous check.
    since_check: [usize; 2],
    /// Cumulative CRC32C payload bytes hashed since the previous check.
    crc_bytes_since_check: usize,
    /// Optional operation-local identifier counters; `None` performs zero diagnostic work.
    probe: Option<Box<IdentityObservations>>,
    /// Test-armed faults on real work and reservation seams.
    #[cfg(test)]
    faults: Faults,
}

impl IdentityWork {
    /// Binds a finite `grant_bytes` ceiling on `pool` to `cancel` and `deadline`.
    ///
    /// Diagnostics start disabled.
    #[must_use]
    pub fn new(
        pool: Arc<dyn MemoryPool>,
        grant_bytes: usize,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Self {
        Self {
            inner: TextWork::new(pool, grant_bytes, cancel.clone(), deadline),
            cancel,
            deadline,
            since_check: [0; 2],
            crc_bytes_since_check: 0,
            probe: None,
            #[cfg(test)]
            faults: Faults::default(),
        }
    }

    /// Enables operation-local observations on both this work and the wrapped
    /// [`TextWork`] from this point on.
    #[must_use]
    pub fn with_observations(mut self) -> Self {
        self.inner = self.inner.with_observations();
        self.probe = Some(Box::new(IdentityObservations::default()));
        self
    }

    /// Returns the caller's finite byte grant.
    #[must_use]
    pub const fn grant_bytes(&self) -> usize {
        self.inner.grant_bytes()
    }

    /// Returns the live bytes currently reserved by this work context.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.inner.held_bytes()
    }

    /// Returns a merged snapshot of observations, or `None` when diagnostics
    /// are disabled.
    #[must_use]
    pub fn observations(&self) -> Option<IdentityObservations> {
        self.probe
            .as_deref()
            .map(|probe| probe.snapshot(self.inner.observations()))
    }

    /// Clears observed counters while preserving live reservations.
    pub fn reset_observations(&mut self) {
        self.inner.reset_observations();
        if let Some(probe) = self.probe.as_deref_mut() {
            #[cfg(test)]
            let intervals = probe.intervals.as_ref().map(|_| Default::default());
            *probe = IdentityObservations::default();
            #[cfg(test)]
            {
                probe.intervals = intervals;
            }
        }
    }

    /// Records `amount` to the counter selected by `field`; does nothing when
    /// diagnostics are disabled.
    pub fn record(&mut self, field: fn(&mut IdentityObservations) -> &mut usize, amount: usize) {
        if let Some(probe) = self.probe.as_deref_mut() {
            IdentityObservations::add(field(probe), amount);
        }
    }

    /// Admits `bytes` as a reservation-only [`IdentityCharge`] without
    /// allocating an extra backing vector.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`], [`IdentityError::Deadline`], or
    /// [`IdentityError::Resource`] when interrupted or refused.
    pub(super) fn reserve_bytes(
        &mut self,
        bytes: usize,
        kind: ChargeKind,
    ) -> Result<IdentityCharge, IdentityError> {
        if bytes > 0 {
            self.check_for_growth()?;
        }
        let inner = self
            .inner
            .reserve_bytes(bytes, kind)
            .map_err(map_search_error)?;
        Ok(IdentityCharge { inner })
    }

    /// Grows an existing [`IdentityCharge`] by `bytes` without allocating a
    /// backing vector.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`], [`IdentityError::Deadline`], or
    /// [`IdentityError::Resource`] when interrupted or refused.
    ///
    /// # Panics
    ///
    /// Panics if `charge` was created by a different [`IdentityWork`]
    /// (enforced by [`crate::vortex::text::TextWork`]).
    pub(super) fn grow_charge(
        &mut self,
        charge: &mut IdentityCharge,
        bytes: usize,
    ) -> Result<(), IdentityError> {
        if bytes == 0 {
            return Ok(());
        }
        self.check_for_growth()?;
        self.inner
            .grow(&mut charge.inner, bytes)
            .map_err(map_search_error)
    }

    /// Checks pre-growth cancellation, deadline, and test-armed scratch refusal
    /// before delegating buffer growth to [`TextCharged`].
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`], [`IdentityError::Deadline`], or
    /// [`IdentityError::Resource`] before modifying any buffer.
    fn check_for_growth(&mut self) -> Result<(), IdentityError> {
        #[cfg(test)]
        {
            if std::mem::take(&mut self.faults.cancel_before_growth) {
                self.cancel.cancel();
            }
            if std::mem::take(&mut self.faults.refuse_scratch) {
                return Err(IdentityError::Resource {
                    detail: "vortex_identity_scratch: the scratch reservation was denied"
                        .to_owned(),
                });
            }
        }
        self.check()
    }

    /// Returns how many more units of `unit` may run before the next check.
    #[must_use]
    pub fn room(&self, unit: WorkUnit) -> usize {
        unit.limit().saturating_sub(self.since_check[unit.index()])
    }

    /// Records `units` of completed work and checks interruption at the limit.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`] or [`IdentityError::Deadline`] when
    /// observed at the bound check.
    pub fn advance(&mut self, unit: WorkUnit, units: usize) -> Result<(), IdentityError> {
        if units == 0 {
            return Ok(());
        }
        let slot = &mut self.since_check[unit.index()];
        *slot = slot.saturating_add(units);
        let reached = *slot >= unit.limit();
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.worked(unit, units);
        }
        if reached {
            self.check()?;
        }
        Ok(())
    }

    /// Reserves up to `4 KiB` within the cumulative `64 KiB` (`65_536`-byte)
    /// input/CRC budget before calling [`Self::check`].
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`] or [`IdentityError::Deadline`] if
    /// an interruption check fires.
    fn input_room(&mut self, min_bytes: usize) -> Result<usize, IdentityError> {
        const INPUT_CHUNK_BYTES: usize = 4_096;
        const INPUT_CHECK_LIMIT: usize = 65_536;
        let mut room = INPUT_CHECK_LIMIT.saturating_sub(self.crc_bytes_since_check);
        if room < min_bytes {
            self.check()?;
            room = INPUT_CHECK_LIMIT;
        }
        Ok(room.min(INPUT_CHUNK_BYTES))
    }

    /// Appends `payload` into `crc` in bounded `<= 4 KiB` chunks while tracking
    /// cumulative CRC input bytes across calls on [`IdentityWork`] and polling
    /// cancellation/deadline at the `64 KiB` (`65_536`-byte) boundary.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`] or [`IdentityError::Deadline`] when
    /// observed during bounded CRC hashing.
    pub(super) fn hash_crc32c_chunked(
        &mut self,
        mut crc: u32,
        payload: &[u8],
    ) -> Result<u32, IdentityError> {
        let mut offset = 0usize;
        while offset < payload.len() {
            let room = self.input_room(1)?;
            let chunk = room.min(payload.len() - offset);
            crc = crc32c::crc32c_append(crc, &payload[offset..offset + chunk]);
            offset += chunk;
            self.crc_bytes_since_check += chunk;
        }
        Ok(crc)
    }

    /// Validates `bytes` as UTF-8 in `<= 4 KiB` chunks while accumulating input
    /// bytes against the `64 KiB` (`65_536`-byte) check interval on [`IdentityWork`].
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Corrupt`] (when `corrupt` is true) or
    /// [`IdentityError::Invalid`] (when false) on invalid UTF-8, and propagates
    /// [`IdentityError::Cancelled`] or [`IdentityError::Deadline`] across chunks.
    pub(super) fn validate_utf8_chunked(
        &mut self,
        bytes: &[u8],
        corrupt: bool,
    ) -> Result<(), IdentityError> {
        let bad_utf8 = || {
            if corrupt {
                IdentityError::corrupt("directory key is not valid UTF-8")
            } else {
                IdentityError::invalid("UTF-8 key is not valid UTF-8")
            }
        };
        let mut at = 0usize;
        while at < bytes.len() {
            let room = self.input_room(4)?;
            let end = (at + room).min(bytes.len());
            let len = match std::str::from_utf8(&bytes[at..end]) {
                Ok(valid) => valid.len(),
                Err(err) if err.valid_up_to() > 0 => err.valid_up_to(),
                Err(err) if err.error_len().is_none() && end < bytes.len() => {
                    let scalar_end = (at + 4).min(bytes.len());
                    match std::str::from_utf8(&bytes[at..scalar_end]) {
                        Ok(valid) => valid.len(),
                        Err(e2) if e2.valid_up_to() > 0 => e2.valid_up_to(),
                        Err(_) => return Err(bad_utf8()),
                    }
                }
                Err(_) => return Err(bad_utf8()),
            };
            self.crc_bytes_since_check += len;
            at += len;
        }
        Ok(())
    }

    /// Checks cancellation and deadline immediately and resets interval counters.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Cancelled`] when cancelled, then
    /// [`IdentityError::Deadline`] when the deadline has passed.
    pub fn check(&mut self) -> Result<(), IdentityError> {
        self.since_check = [0; 2];
        self.crc_bytes_since_check = 0;
        #[cfg(test)]
        {
            self.faults.poll_count = self.faults.poll_count.saturating_add(1);
            if self.faults.cancel_at_poll == Some(self.faults.poll_count) {
                self.faults.cancel_at_poll = None;
                self.cancel.cancel();
            }
            let raw_coords = current_raw_coordinate_count();
            if self
                .faults
                .cancel_after_raw_coords
                .is_some_and(|threshold| raw_coords >= threshold)
            {
                self.faults.cancel_after_raw_coords = None;
                self.cancel.cancel();
            }
            if self
                .faults
                .expire_after_raw_coords
                .is_some_and(|threshold| raw_coords >= threshold)
            {
                self.faults.expire_after_raw_coords = None;
                self.faults.skew = self.deadline.saturating_duration_since(Instant::now())
                    + std::time::Duration::from_nanos(1);
            }
        }
        let cancelled = self.cancel.is_cancelled();
        #[cfg(test)]
        flush_raw_work_intervals_at_poll();
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.polled();
        }
        if cancelled {
            return Err(IdentityError::Cancelled {
                detail: "observed at identity work check".to_owned(),
            });
        }
        if self.now() >= self.deadline {
            return Err(IdentityError::Deadline {
                detail: "observed at identity work check".to_owned(),
            });
        }
        Ok(())
    }

    /// Reads the monotonic clock the deadline is compared against.
    #[cfg(not(test))]
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Reads the monotonic clock plus any test-armed skew.
    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + self.faults.skew
    }
}

/// Test constructors and fault injection on real reservation and work seams.
#[cfg(test)]
impl IdentityWork {
    /// Deadline distance for test operations; tests expire it via clock skew.
    pub(crate) const TEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3600);

    /// Builds a work context over a fresh bounded test pool without diagnostics.
    #[must_use]
    pub(crate) fn bounded(grant_bytes: usize) -> Self {
        Self::new(
            crate::resources::bounded_memory_pool(grant_bytes),
            grant_bytes,
            CancellationToken::new(),
            Instant::now() + Self::TEST_DEADLINE,
        )
    }

    /// Builds a work context over a fresh bounded test pool with diagnostics enabled.
    #[must_use]
    pub(crate) fn observed(grant_bytes: usize) -> Self {
        Self::bounded(grant_bytes).with_observations()
    }

    /// Enables interval history recording on diagnostics for work-delta assertions.
    pub(crate) fn record_intervals_for_test(&mut self) {
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.record_intervals();
        }
    }

    /// Returns bytes currently held by scratch reservations on the shared owner.
    #[must_use]
    pub(crate) fn scratch_held_bytes(&self) -> usize {
        self.inner.scratch_held_bytes()
    }

    /// Returns bytes currently held by output reservations on the shared owner.
    #[must_use]
    pub(crate) fn output_held_bytes(&self) -> usize {
        self.inner.output_held_bytes()
    }

    /// Holds `bytes` of this work's grant and pool as a competing claim.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::Resource`] when the grant or pool refuses
    /// `bytes`.
    pub(crate) fn reserve_for_test(&mut self, bytes: usize) -> Result<Charged<u8>, IdentityError> {
        Charged::with_capacity(bytes, self, ChargeKind::Scratch)
    }

    /// Denies the next reservation of `kind` at its real call site before growth.
    pub(in crate::vortex) fn refuse_next_for_test(&mut self, kind: ChargeKind) {
        match kind {
            ChargeKind::Output => self.inner.refuse_next_output_reservation_for_test(),
            ChargeKind::Scratch | ChargeKind::Compile => self.faults.refuse_scratch = true,
        }
    }

    /// Cancels the real token right before the next buffer growth reservation.
    pub(crate) fn cancel_before_next_growth_for_test(&mut self) {
        self.faults.cancel_before_growth = true;
    }

    /// Cancels the real token when `poll` is reached under normal work limits.
    pub(crate) fn cancel_at_poll_for_test(&mut self, poll: usize) {
        self.faults.poll_count = 0;
        self.faults.cancel_at_poll = Some(poll);
    }

    /// Cancels the real token at the first real check once raw decoded coordinates
    /// reach `coords`.
    pub(crate) fn cancel_after_raw_coordinates_for_test(&mut self, coords: usize) {
        self.faults.cancel_after_raw_coords = Some(coords);
    }

    /// Advances the clock past the deadline at the first real check once raw
    /// decoded coordinates reach `coords`.
    pub(crate) fn expire_after_raw_coordinates_for_test(&mut self, coords: usize) {
        self.faults.expire_after_raw_coords = Some(coords);
    }
}
