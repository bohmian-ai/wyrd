//! Caller-granted history working memory, its capacity observer and its test seams.
//!
//! Every byte history coding allocates is charged to a DataFusion [`MemoryReservation`] before
//! the allocation happens. The optional working set of a region under construction, its scratch,
//! and every read or decode buffer spend the caller's finite working grant. A sealed region is
//! encoded output: sealing admits its exact content against the caller's separate finite output
//! budget and shrinks every buffer to its length, so a fresh region can reuse the whole working
//! grant, staging abandoned by a rolled-back history is freed rather than retained, and the
//! retained bytes stay attributed until the region drops.
//!
//! [`TrackedVec`] is the only growable buffer in this module tree. It charges before it grows and
//! reports every observed capacity change to its [`Charge`], which compares the buffer's actual
//! capacity against the live reservation independently of whether the admission call succeeded.

use std::mem::size_of;
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};

use datafusion::execution::memory_pool::{
    GreedyMemoryPool, MemoryConsumer, MemoryPool, MemoryReservation, TrackConsumersPool,
};
use tokio_util::sync::CancellationToken;

use super::HistoryError;

/// Consumer-name prefix of every optional region charge, so bytes can be attributed per region.
const REGION_CONSUMER: &str = "history region ";

/// The caller grant: a greedy pool at the grant size that also tracks each consumer.
type GrantPool = TrackConsumersPool<GreedyMemoryPool>;

/// Output budget of [`HistoryWork::observed`], large enough for every test batch.
#[cfg(test)]
pub(super) const OBSERVED_OUTPUT_BYTES: usize = 64 << 20;

/// One caller's history work: its byte grants, cancellation and probe.
///
/// A work is scoped to one tenant and file by its caller. Encode spends the working grant
/// optionally and falls back to canonical values on refusal; occurrence reads and decode spend it
/// as required work and fail with [`HistoryError::Resource`] on refusal. Encoded output — sealed
/// regions and their directory — is retained against the separate finite output budget; a region
/// the budget cannot retain is discarded and its rows keep their canonical form. Every charge is
/// released when its owner drops, so [`Self::held_bytes`] returns to zero once every region and
/// lent fallback text is gone.
#[derive(Debug)]
pub struct HistoryWork {
    /// The caller's grant, the hard ceiling for every optional and required working byte.
    grant: Arc<GrantPool>,
    /// The caller's output budget, the hard ceiling for every retained encoded byte.
    output: Arc<GreedyMemoryPool>,
    /// Shared observation record when the work is observed.
    probe: Option<Arc<Mutex<Observations>>>,
    /// Caller cancellation, polled once per processed part and at the start of every row.
    cancel: CancellationToken,
    /// Test perturbations at the production seams.
    hooks: Hooks,
    /// Decoded fallback text the last occurrence read lent to its items.
    ///
    /// Items borrow it for the read's lifetime, so it outlives the iterator: it stays charged and
    /// counted in [`Self::held_bytes`] until the next [`HistoryRegion::encode`],
    /// [`HistoryRegion::decode`] or [`HistoryRegion::occurrences`] call on this work, or until
    /// the work drops.
    ///
    /// [`HistoryRegion::encode`]: super::HistoryRegion::encode
    /// [`HistoryRegion::decode`]: super::HistoryRegion::decode
    /// [`HistoryRegion::occurrences`]: super::HistoryRegion::occurrences
    escapes: Option<(Charge, TrackedVec<u8>)>,
}

impl HistoryWork {
    /// A work whose working bytes never exceed `grant_bytes` and whose retained encoded output
    /// never exceeds `output_bytes`.
    ///
    /// `cancel` stops any call on this work at its next part or row once it fires.
    #[must_use]
    pub fn new(grant_bytes: usize, output_bytes: usize, cancel: CancellationToken) -> Self {
        Self {
            grant: Arc::new(TrackConsumersPool::new(
                GreedyMemoryPool::new(grant_bytes),
                NonZeroUsize::MIN,
            )),
            output: Arc::new(GreedyMemoryPool::new(output_bytes)),
            probe: None,
            cancel,
            hooks: Hooks::default(),
            escapes: None,
        }
    }

    /// A work under `grant_bytes` that records [`Observations`] at its real seams.
    #[cfg(test)]
    pub fn observed(grant_bytes: usize) -> Self {
        Self::observed_with(grant_bytes, OBSERVED_OUTPUT_BYTES, CancellationToken::new())
    }

    /// An observed work with an explicit output budget and cancellation token.
    #[cfg(test)]
    pub fn observed_with(
        grant_bytes: usize,
        output_bytes: usize,
        cancel: CancellationToken,
    ) -> Self {
        let mut work = Self::new(grant_bytes, output_bytes, cancel);
        work.probe = Some(Arc::new(Mutex::new(Observations::default())));
        work
    }

    /// Bytes currently charged by this work: live working charges plus retained output.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.grant.reserved() + self.output.reserved()
    }

    /// Bytes of encoded output currently retained against the output budget.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.output.reserved()
    }

    /// A snapshot of the observations, or `None` when the work is not observed.
    #[must_use]
    pub fn observations(&self) -> Option<Observations> {
        self.probe
            .as_ref()
            .and_then(|probe| probe.lock().ok().map(|observed| observed.clone()))
    }

    /// Clear every observation sample while keeping every live charge.
    ///
    /// The working and retained peaks restart at the bytes each budget currently holds.
    pub fn reset_observations(&mut self) {
        let (held, retained) = (self.grant.reserved(), self.output.reserved());
        self.record(|observed| {
            *observed = Observations {
                peak_bytes: held,
                peak_retained_bytes: retained,
                ..Observations::default()
            };
        });
    }

    /// A new charge against the caller grant, named for attribution.
    pub(super) fn charge(&self, name: &str) -> Charge {
        self.charge_in(&(Arc::clone(&self.grant) as Arc<dyn MemoryPool>), name)
    }

    /// A new optional charge for the region at `region`, attributed to that region.
    pub(super) fn region_charge(&self, region: usize) -> Charge {
        self.charge(&format!("{REGION_CONSUMER}{region}"))
    }

    /// A charge against the output budget for encoded output that has left the working set.
    pub(super) fn output_charge(&self, name: &str) -> Charge {
        self.charge_in(&(Arc::clone(&self.output) as Arc<dyn MemoryPool>), name)
    }

    /// Register a charge named `name` in `pool`, sampling both budgets for their peaks.
    fn charge_in(&self, pool: &Arc<dyn MemoryPool>, name: &str) -> Charge {
        Charge {
            reservation: MemoryConsumer::new(name).register(pool),
            covered: 0,
            denied: false,
            refuse_next: false,
            grant: Arc::clone(&self.grant),
            output: Arc::clone(&self.output),
            probe: self.probe.clone(),
        }
    }

    /// Apply `update` to the observations when the work is observed.
    pub(super) fn record(&self, update: impl FnOnce(&mut Observations)) {
        record(self.probe.as_ref(), update);
    }

    /// Whether every content hash must collide, forcing byte comparison on every lookup.
    pub(super) fn collide(&self) -> bool {
        self.hooks.collide
    }

    /// Whether the final reservation for `row` must be refused, consuming the perturbation.
    pub(super) fn take_final_refusal(&mut self, row: usize) -> bool {
        if self.hooks.refuse_final == Some(row) {
            self.hooks.refuse_final = None;
            return true;
        }
        false
    }

    /// Stop when cancellation has fired, before the canonical row `row` of an occurrence read.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] naming `parts` once the caller's token has fired.
    pub(super) fn before_canonical_row(
        &self,
        row: usize,
        parts: usize,
    ) -> Result<(), HistoryError> {
        if self.hooks.cancel_at_canonical_row == Some(row) {
            self.cancel.cancel();
        }
        self.check_cancelled(parts)
    }

    /// Account one processed part and stop when cancellation has fired.
    ///
    /// `parts` counts the parts this encode has processed, this one included, whether or not the
    /// part was admitted.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller's token has fired.
    pub(super) fn after_part(&mut self, parts: usize) -> Result<(), HistoryError> {
        self.record(|observed| observed.parts_processed += 1);
        if self.hooks.cancel_after_first_part && parts == 1 {
            self.hooks.cancel_after_first_part = false;
            self.cancel.cancel();
            self.record(|observed| observed.parts_at_injection = Some(observed.parts_processed));
        }
        self.check_cancelled(parts)
    }

    /// Stop when cancellation has fired, before sealing a region.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] naming `parts` once the caller's token has fired.
    pub(super) fn before_region_seal(&mut self, parts: usize) -> Result<(), HistoryError> {
        if self.hooks.cancel_stage == Some(CancelStage::Seal) {
            self.hooks.cancel_stage = None;
            self.cancel.cancel();
        }
        self.check_cancelled(parts)
    }

    /// Stop when cancellation has fired, before measuring canonical archive rows.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] naming `parts` once the caller's token has fired.
    pub(super) fn before_canonical_measure(&mut self, parts: usize) -> Result<(), HistoryError> {
        if self.hooks.cancel_stage == Some(CancelStage::CanonicalMeasure) {
            self.hooks.cancel_stage = None;
            self.cancel.cancel();
        }
        self.check_cancelled(parts)
    }

    /// Stop when cancellation has fired, before assembling the final encoded archive buffer.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] naming `parts` once the caller's token has fired.
    pub(super) fn before_archive_assembly(&mut self, parts: usize) -> Result<(), HistoryError> {
        if self.hooks.cancel_stage == Some(CancelStage::ArchiveAssembly) {
            self.hooks.cancel_stage = None;
            self.cancel.cancel();
        }
        self.check_cancelled(parts)
    }

    /// Stop when cancellation has fired.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] naming `parts` once the caller's token has fired.
    pub(super) fn check_cancelled(&self, parts: usize) -> Result<(), HistoryError> {
        if self.cancel.is_cancelled() {
            return Err(HistoryError::Cancelled { parts });
        }
        Ok(())
    }

    /// Release decoded fallback text lent by a previous occurrence read.
    ///
    /// Every exclusive use of the work calls this first, which is what bounds the text's life.
    pub(super) fn release_escapes(&mut self) {
        self.escapes = None;
    }

    /// A fresh buffer and charge for decoded fallback text, releasing any earlier one first.
    pub(super) fn begin_escapes(&mut self) -> (Charge, TrackedVec<u8>) {
        self.release_escapes();
        (self.charge("history fallback text"), TrackedVec::new())
    }

    /// Keep `escapes` charged here while occurrence items borrow it, until the next exclusive use
    /// of the work or its drop.
    pub(super) fn lend_escapes(&mut self, escapes: (Charge, TrackedVec<u8>)) {
        self.escapes = Some(escapes);
    }

    /// The decoded fallback text lent to the current occurrence items.
    pub(super) fn escaped_text(&self) -> &[u8] {
        self.escapes.as_ref().map_or(&[], |(_, text)| text)
    }

    /// Make every content hash equal so interning must compare bytes.
    #[cfg(test)]
    pub fn force_hash_collisions_for_test(&mut self) {
        self.hooks.collide = true;
    }

    /// Refuse the first real admission of the final reservation of `row` once, after staging.
    ///
    /// A final reservation that needs no growth admits nothing and is not refused.
    #[cfg(test)]
    pub fn refuse_finalization_for_test(&mut self, row: usize) {
        self.hooks.refuse_final = Some(row);
    }

    /// Fire the cancellation token right after the first processed part of the next encode.
    #[cfg(test)]
    pub fn cancel_after_first_part_for_test(&mut self) {
        self.hooks.cancel_after_first_part = true;
    }

    /// Fire the cancellation token just before the canonical row `row` of the next occurrence read.
    #[cfg(test)]
    pub fn cancel_at_canonical_row_for_test(&mut self, row: usize) {
        self.hooks.cancel_at_canonical_row = Some(row);
    }

    /// Fire the cancellation token just before sealing a completed region.
    #[cfg(test)]
    pub fn cancel_on_seal_for_test(&mut self) {
        self.hooks.cancel_stage = Some(CancelStage::Seal);
    }

    /// Fire the cancellation token just before measuring canonical archive rows.
    #[cfg(test)]
    pub fn cancel_on_canonical_measure_for_test(&mut self) {
        self.hooks.cancel_stage = Some(CancelStage::CanonicalMeasure);
    }

    /// Fire the cancellation token just before assembling the final archive buffer.
    #[cfg(test)]
    pub fn cancel_on_archive_assembly_for_test(&mut self) {
        self.hooks.cancel_stage = Some(CancelStage::ArchiveAssembly);
    }

    /// Grow one buffer without any admission, through the same capacity observer.
    #[cfg(test)]
    pub fn exercise_uncharged_growth_for_test(&mut self) {
        let mut charge = self.charge("history uncharged control");
        let mut buffer = TrackedVec::<u8>::new();
        buffer.grow_uncharged_for_test(&mut charge, 64);
        drop(buffer);
    }

    /// Hold `bytes` of the grant as a competing claim until the returned reservation drops.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Resource`] when the grant cannot cover `bytes`.
    #[cfg(test)]
    pub fn reserve_for_test(&mut self, bytes: usize) -> Result<MemoryReservation, HistoryError> {
        let reservation = MemoryConsumer::new("history competing claim")
            .register(&(Arc::clone(&self.grant) as Arc<dyn MemoryPool>));
        reservation
            .try_grow(bytes)
            .map_err(|_| HistoryError::Resource { requested: bytes })?;
        Ok(reservation)
    }

    /// The working grant pool, so a test can observe it after the work drops.
    #[cfg(test)]
    pub fn grant_for_test(&self) -> Arc<dyn MemoryPool> {
        Arc::clone(&self.grant) as Arc<dyn MemoryPool>
    }

    /// Optional bytes the grant currently attributes to `region`.
    #[cfg(test)]
    pub fn optional_bytes_for_region(&self, region: usize) -> usize {
        let name = format!("{REGION_CONSUMER}{region}");
        self.grant
            .metrics()
            .iter()
            .filter(|consumer| consumer.name == name)
            .map(|consumer| consumer.reserved)
            .sum()
    }
}

/// Encode/archive pipeline stage where test cancellation should fire once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelStage {
    /// Before sealing a completed region.
    Seal,
    /// Before measuring uncommitted canonical archive rows.
    CanonicalMeasure,
    /// Before assembling the final encoded archive buffer.
    ArchiveAssembly,
}

/// Test perturbations applied at the production seams; all off by default.
#[derive(Debug, Default)]
struct Hooks {
    /// Every content hash is zero.
    collide: bool,
    /// The row whose final reservation is refused once.
    refuse_final: Option<usize>,
    /// Fire cancellation after the first processed part.
    cancel_after_first_part: bool,
    /// Fire cancellation before this canonical row of an occurrence read.
    cancel_at_canonical_row: Option<usize>,
    /// Fire cancellation at an encode/archive lifecycle stage.
    cancel_stage: Option<CancelStage>,
}

/// Apply `update` to `probe` when present; a poisoned probe records nothing.
fn record(probe: Option<&Arc<Mutex<Observations>>>, update: impl FnOnce(&mut Observations)) {
    if let Some(mut observed) = probe.and_then(|probe| probe.lock().ok()) {
        update(&mut observed);
    }
}

/// What an observed work saw at its real seams since the last reset.
#[derive(Clone, Debug, Default)]
pub struct Observations {
    /// Exact byte comparisons made after a hash match while interning.
    pub byte_comparisons: usize,
    /// Highest working grant occupancy sampled after an admission.
    pub peak_bytes: usize,
    /// Highest retained output occupancy sampled after an admission.
    pub peak_retained_bytes: usize,
    /// Successful admissions against any charge.
    pub admissions: usize,
    /// Refused admissions, including an injected final refusal and output refusals.
    pub refusals: usize,
    /// Observed buffer capacity increases.
    pub growths: usize,
    /// Capacity increases not covered by the live charge of their buffer.
    pub unadmitted_growths: usize,
    /// Capacity increases observed while the last admission of their charge was refused.
    pub refused_growths: usize,
    /// Largest number of retries of any one history.
    pub max_retries: usize,
    /// Parts processed by encoding, counted inside the part loop.
    pub parts_processed: usize,
    /// Parts processed when the cancellation perturbation fired.
    pub parts_at_injection: Option<usize>,
    /// Region decisions in the order they happened.
    events: Vec<Event>,
}

/// One region decision made while encoding a history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Event {
    /// The history of `row` did not fit in the non-empty `region`, which was then sealed.
    Overflow {
        /// Input row.
        row: usize,
        /// Region the history overflowed.
        region: usize,
    },
    /// The history of `row` was retried in `region` holding `committed` histories.
    Retry {
        /// Input row.
        row: usize,
        /// Region of the retry.
        region: usize,
        /// Histories already committed in that region when the retry began.
        committed: usize,
    },
    /// The final reservation of `row` was refused inside finalization after `staged` parts.
    FinalRefusal {
        /// Input row.
        row: usize,
        /// Parts the attempt had staged.
        staged: usize,
    },
}

impl Observations {
    /// Record one region decision.
    pub(super) fn push(&mut self, event: Event) {
        if let Event::Retry { row, .. } = event {
            let retries = 1 + self.retries_for_row(row);
            self.max_retries = self.max_retries.max(retries);
        }
        self.events.push(event);
    }

    /// Retries of the history of `row`.
    #[must_use]
    pub fn retries_for_row(&self, row: usize) -> usize {
        self.events
            .iter()
            .filter(|event| matches!(event, Event::Retry { row: r, .. } if *r == row))
            .count()
    }

    /// Whether the history of `row` overflowed `region`.
    #[must_use]
    pub fn overflowed_in(&self, row: usize, region: usize) -> bool {
        self.events.contains(&Event::Overflow { row, region })
    }

    /// Region of the last retry of `row`.
    #[must_use]
    pub fn retry_region(&self, row: usize) -> Option<usize> {
        self.events.iter().rev().find_map(|event| match event {
            Event::Retry { row: r, region, .. } if *r == row => Some(*region),
            _ => None,
        })
    }

    /// Histories committed in the retry region of `row` when its last retry began, or zero.
    #[must_use]
    pub fn histories_before_retry(&self, row: usize) -> usize {
        self.events
            .iter()
            .rev()
            .find_map(|event| match event {
                Event::Retry {
                    row: r, committed, ..
                } if *r == row => Some(*committed),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Parts staged before the last refused final reservation of `row`, or zero.
    #[must_use]
    pub fn staged_parts_before_final_refusal(&self, row: usize) -> usize {
        self.events
            .iter()
            .rev()
            .find_map(|event| match event {
                Event::FinalRefusal { row: r, staged } if *r == row => Some(*staged),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Refused final reservations of `row`.
    #[must_use]
    pub fn finalization_refusals_for_row(&self, row: usize) -> usize {
        self.events
            .iter()
            .filter(|event| matches!(event, Event::FinalRefusal { row: r, .. } if *r == row))
            .count()
    }
}

/// A refused admission of `requested` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Refused {
    /// Bytes the refused admission asked for.
    pub(super) requested: usize,
}

impl From<Refused> for HistoryError {
    /// A refused required admission is a resource failure.
    fn from(refused: Refused) -> Self {
        Self::Resource {
            requested: refused.requested,
        }
    }
}

/// One owner's live reservation and the capacity it must cover.
///
/// Buffers grown through [`TrackedVec`] report each capacity change here. `covered` is the sum of
/// their observed capacities; a change that leaves it above the reservation is an unadmitted
/// growth, whatever the admission calls returned.
#[derive(Debug)]
pub(super) struct Charge {
    /// The reservation, released when the charge drops.
    reservation: MemoryReservation,
    /// Observed capacity bytes of every live buffer bound to this charge.
    covered: usize,
    /// Whether the last admission was refused.
    denied: bool,
    /// Whether the next admission is refused whatever the pool holds: the test perturbation of
    /// the final reservation.
    refuse_next: bool,
    /// The working grant, sampled for the working peak after each admission.
    grant: Arc<GrantPool>,
    /// The output budget, sampled for the retained peak after each admission.
    output: Arc<GreedyMemoryPool>,
    /// Observation record of the owning work.
    probe: Option<Arc<Mutex<Observations>>>,
}

impl Charge {
    /// Reserve `bytes` more before allocating them.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the pool cannot cover `bytes` or a refusal is armed; nothing is
    /// reserved.
    pub(super) fn admit(&mut self, bytes: usize) -> Result<(), Refused> {
        if std::mem::take(&mut self.refuse_next) || self.reservation.try_grow(bytes).is_err() {
            return Err(self.refuse(bytes));
        }
        self.denied = false;
        let (held, retained) = (self.grant.reserved(), self.output.reserved());
        self.record(|observed| {
            observed.admissions += 1;
            observed.peak_bytes = observed.peak_bytes.max(held);
            observed.peak_retained_bytes = observed.peak_retained_bytes.max(retained);
        });
        Ok(())
    }

    /// Arm or disarm the refusal of the next admission.
    pub(super) const fn refuse_next(&mut self, armed: bool) {
        self.refuse_next = armed;
    }

    /// Refuse an admission of `bytes` at this seam.
    fn refuse(&mut self, bytes: usize) -> Refused {
        self.denied = true;
        self.record(|observed| observed.refusals += 1);
        Refused { requested: bytes }
    }

    /// Return `bytes` that are no longer allocated.
    fn release(&mut self, bytes: usize) {
        self.reservation.shrink(bytes.min(self.reservation.size()));
    }

    /// Record one observed capacity change of a bound buffer from `before` to `after` bytes.
    fn observe(&mut self, before: usize, after: usize) {
        if after <= before {
            self.covered = self.covered.saturating_sub(before - after);
            return;
        }
        self.covered += after - before;
        let unadmitted = self.covered > self.reservation.size();
        let denied = self.denied;
        self.record(|observed| {
            observed.growths += 1;
            observed.unadmitted_growths += usize::from(unadmitted);
            observed.refused_growths += usize::from(denied);
        });
    }

    /// Apply `update` to the owning work's observations.
    pub(super) fn record(&self, update: impl FnOnce(&mut Observations)) {
        record(self.probe.as_ref(), update);
    }
}

/// A growable buffer that charges before every capacity increase.
///
/// Reallocation briefly holds the old and the new buffer, so growth admits the whole new capacity
/// while the old one is still charged and returns the old bytes once the copy completes. Read
/// access goes through the slice it derefs to, which cannot change capacity.
#[derive(Debug)]
pub(super) struct TrackedVec<T> {
    /// The storage; its capacity is always covered by the bound charge.
    items: Vec<T>,
}

impl<T> Default for TrackedVec<T> {
    /// An empty buffer with no allocation.
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Deref for TrackedVec<T> {
    type Target = [T];

    /// The initialized elements.
    fn deref(&self) -> &[T] {
        &self.items
    }
}

impl<T> DerefMut for TrackedVec<T> {
    /// The initialized elements, writable in place.
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.items
    }
}

impl<T> TrackedVec<T> {
    /// An empty buffer with no allocation.
    pub(super) const fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// Allocated bytes.
    fn bytes(&self) -> usize {
        self.items.capacity() * size_of::<T>()
    }

    /// Make room for `additional` more elements, at least doubling capacity when it grows.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the growth cannot be admitted; the buffer is unchanged.
    pub(super) fn reserve(
        &mut self,
        charge: &mut Charge,
        additional: usize,
    ) -> Result<(), Refused> {
        let needed = self.items.len().checked_add(additional).ok_or(Refused {
            requested: usize::MAX,
        })?;
        if needed <= self.items.capacity() {
            return Ok(());
        }
        self.grow_to(charge, needed.max(self.items.capacity().saturating_mul(2)))
    }

    /// Make room for exactly `total` elements in all, without slack.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the growth cannot be admitted; the buffer is unchanged.
    pub(super) fn reserve_total(
        &mut self,
        charge: &mut Charge,
        total: usize,
    ) -> Result<(), Refused> {
        if total <= self.items.capacity() {
            return Ok(());
        }
        self.grow_to(charge, total)
    }

    /// Grow to exactly `capacity` elements, admitting the new buffer before allocating it.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the new buffer cannot be admitted.
    fn grow_to(&mut self, charge: &mut Charge, capacity: usize) -> Result<(), Refused> {
        let bytes = capacity.checked_mul(size_of::<T>()).ok_or(Refused {
            requested: usize::MAX,
        })?;
        charge.admit(bytes)?;
        let before = self.bytes();
        self.items.reserve_exact(capacity - self.items.len());
        charge.observe(before, self.bytes());
        charge.release(before);
        Ok(())
    }

    /// Append `item`.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the growth cannot be admitted.
    pub(super) fn push(&mut self, charge: &mut Charge, item: T) -> Result<(), Refused> {
        self.reserve(charge, 1)?;
        self.within(charge, |items| items.push(item));
        Ok(())
    }

    /// Append within the reserved capacity, observing any capacity change it still makes.
    fn within<R>(&mut self, charge: &mut Charge, change: impl FnOnce(&mut Vec<T>) -> R) -> R {
        let before = self.bytes();
        let result = change(&mut self.items);
        let after = self.bytes();
        if after != before {
            charge.observe(before, after);
        }
        result
    }

    /// Keep the first `len` elements; capacity is unchanged.
    pub(super) fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }

    /// Remove every element; capacity is unchanged.
    pub(super) fn clear(&mut self) {
        self.items.clear();
    }

    /// Free the buffer and return its bytes to `charge`.
    pub(super) fn release(self, charge: &mut Charge) {
        let bytes = self.bytes();
        drop(self.items);
        charge.observe(bytes, 0);
        charge.release(bytes);
    }

    /// Shrink to exactly the elements held, moving the buffer from `from` to `to`.
    ///
    /// `to` must already have admitted the exact bytes, so the shrunk copy is covered while the
    /// old buffer is still charged to `from`; the old bytes return to `from` once it is gone.
    pub(super) fn compact(&mut self, from: &mut Charge, to: &mut Charge) {
        let before = self.bytes();
        self.items.shrink_to_fit();
        to.observe(0, self.bytes());
        from.observe(before, 0);
        from.release(before);
    }

    /// Bytes of exactly the elements held.
    pub(super) fn exact_bytes(&self) -> usize {
        self.items.len() * size_of::<T>()
    }

    /// Hand the storage to a caller-owned output.
    ///
    /// The output still holds the allocation, so its bytes stay charged and covered by the bound
    /// charge until that charge drops.
    pub(super) fn into_output(self) -> Vec<T> {
        self.items
    }

    /// Append every item of `items`, which yields at most `bound` elements.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when room for `bound` elements cannot be admitted.
    pub(super) fn extend_bounded(
        &mut self,
        charge: &mut Charge,
        bound: usize,
        items: impl Iterator<Item = T>,
    ) -> Result<(), Refused> {
        self.reserve(charge, bound)?;
        self.within(charge, |vec| vec.extend(items.take(bound)));
        Ok(())
    }

    /// Grow by `additional` elements with no admission, reporting the change to `charge`.
    #[cfg(test)]
    pub(super) fn grow_uncharged_for_test(&mut self, charge: &mut Charge, additional: usize) {
        let before = self.bytes();
        self.items.reserve_exact(additional);
        charge.observe(before, self.bytes());
    }
}

impl<T: Copy> TrackedVec<T> {
    /// Append every element of `items`.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the growth cannot be admitted.
    pub(super) fn extend_from_slice(
        &mut self,
        charge: &mut Charge,
        items: &[T],
    ) -> Result<(), Refused> {
        self.reserve(charge, items.len())?;
        self.within(charge, |vec| vec.extend_from_slice(items));
        Ok(())
    }

    /// Append `count` copies of `value`.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] when the growth cannot be admitted.
    pub(super) fn extend_filled(
        &mut self,
        charge: &mut Charge,
        count: usize,
        value: T,
    ) -> Result<(), Refused> {
        self.reserve(charge, count)?;
        let len = self.items.len() + count;
        self.within(charge, |vec| vec.resize(len, value));
        Ok(())
    }
}
