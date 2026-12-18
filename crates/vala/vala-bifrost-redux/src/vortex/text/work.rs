//! Caller-owned work limits, memory reservations and interruption checks.
//!
//! [`TextWork`] binds one operation's finite memory grant to the existing
//! DataFusion memory pool the caller already owns, counts work in the REQ-012
//! dimensions, and checks cancellation and the deadline at the first bound
//! reached since the previous check. It is not a resource owner or scheduler:
//! the pool arbitrates bytes and the caller owns the token and deadline.
//!
//! Every buffer an operation grows is a [`Charged`] vector. It reserves the
//! new capacity from the grant and the pool before the vector grows, then
//! reports the vector's actual capacity to the optional observation probe so
//! an uncharged or overcharged growth is visible independently of the
//! reservation call that preceded it.

use std::mem::size_of;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use tokio_util::sync::CancellationToken;

use super::error::SearchError;
use super::probe::Observations;

/// One REQ-012 work dimension and its maximum between checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkUnit {
    /// Bytes of input consumed during analysis.
    InputBytes,
    /// Posting entries decoded.
    Postings,
    /// Dictionary terms examined during expansion.
    Terms,
    /// Candidates scored.
    Candidates,
}

impl WorkUnit {
    /// Every dimension, in probe index order.
    #[cfg(test)]
    pub(super) const ALL: [Self; 4] = [
        Self::InputBytes,
        Self::Postings,
        Self::Terms,
        Self::Candidates,
    ];

    /// Returns the approved maximum units between two checks.
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Self::InputBytes => 65_536,
            Self::Postings => 8_192,
            Self::Terms | Self::Candidates => 1_024,
        }
    }

    /// Returns the dimension's slot in per-dimension arrays.
    pub(super) const fn index(self) -> usize {
        match self {
            Self::InputBytes => 0,
            Self::Postings => 1,
            Self::Terms => 2,
            Self::Candidates => 3,
        }
    }
}

/// What a reservation pays for; output reservations can be refused on demand
/// in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::vortex) enum ChargeKind {
    /// Compiled query state retained by a bound query.
    Compile,
    /// Temporary buffers released before the operation returns.
    Scratch,
    /// Index or answer state returned to the caller.
    Output,
}

impl ChargeKind {
    /// Names the pool consumer so a refusal identifies the holder.
    const fn consumer(self) -> &'static str {
        match self {
            Self::Compile => "vortex_text_compile",
            Self::Scratch => "vortex_text_scratch",
            Self::Output => "vortex_text_output",
        }
    }

    /// Slot index in test-only per-kind held-byte counters.
    #[cfg(test)]
    const fn index(self) -> usize {
        match self {
            Self::Compile => 0,
            Self::Scratch => 1,
            Self::Output => 2,
        }
    }
}

/// One live reservation against the operation's grant and the caller's pool.
///
/// Dropping it returns its bytes to both. Moving reallocation admits the new
/// capacity while the prior reservation is still held and releases the prior
/// capacity once the copy finishes, so the live charge always covers the
/// buffer's capacity.
#[derive(Debug)]
pub(crate) struct Charge {
    /// Pool reservation; freed by its own drop.
    reservation: MemoryReservation,
    /// Operation-wide held bytes shared with [`TextWork`].
    held: Arc<AtomicUsize>,
    /// Per-kind held bytes shared with [`TextWork`] in tests.
    #[cfg(test)]
    by_kind: Arc<[AtomicUsize; 3]>,
    /// What the bytes pay for.
    kind: ChargeKind,
}

impl Charge {
    /// Returns the bytes this charge holds.
    pub(super) fn bytes(&self) -> usize {
        self.reservation.size()
    }
}

impl Drop for Charge {
    /// Returns this charge's bytes to the operation's held total; the pool
    /// reservation frees itself afterwards.
    fn drop(&mut self) {
        let size = self.reservation.size();
        #[cfg(test)]
        self.by_kind[self.kind.index()].fetch_sub(size, Ordering::AcqRel);
        self.held.fetch_sub(size, Ordering::AcqRel);
    }
}

/// A vector whose every capacity change is reserved before it happens.
#[derive(Debug)]
pub(in crate::vortex) struct Charged<T> {
    /// The buffer itself.
    items: Vec<T>,
    /// Reservation covering `items.capacity()` elements.
    charge: Charge,
}

impl<T> Charged<T> {
    /// Creates an empty buffer with no reserved bytes.
    pub(in crate::vortex) fn new(work: &TextWork, kind: ChargeKind) -> Self {
        Self {
            items: Vec::new(),
            charge: work.charge(kind),
        }
    }

    /// Creates a buffer with room for exactly `capacity` elements.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the grant or pool refuses the
    /// bytes; nothing is allocated in that case.
    pub(in crate::vortex) fn with_capacity(
        capacity: usize,
        work: &mut TextWork,
        kind: ChargeKind,
    ) -> Result<Self, SearchError> {
        let mut buffer = Self::new(work, kind);
        buffer.reserve_exact(capacity, work)?;
        Ok(buffer)
    }

    /// Ensures room for `additional` more elements, doubling capacity.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the reservation is refused or
    /// the size overflows; the buffer is unchanged in that case.
    pub(in crate::vortex) fn reserve(
        &mut self,
        additional: usize,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let needed = self
            .items
            .len()
            .checked_add(additional)
            .ok_or_else(|| SearchError::resource("buffer length overflows usize"))?;
        if needed <= self.items.capacity() {
            return Ok(());
        }
        let target = needed.max(self.items.capacity().saturating_mul(2));
        self.grow_to(target, work)
    }

    /// Ensures room for `additional` more elements without over-allocating.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the reservation is refused or
    /// the size overflows; the buffer is unchanged in that case.
    pub(super) fn reserve_exact(
        &mut self,
        additional: usize,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let needed = self
            .items
            .len()
            .checked_add(additional)
            .ok_or_else(|| SearchError::resource("buffer length overflows usize"))?;
        if needed <= self.items.capacity() {
            return Ok(());
        }
        self.grow_to(needed, work)
    }

    /// Charges the new buffer bytes on top of any live capacity so moving
    /// reallocation is covered at its peak, grows, releases the prior charge,
    /// then reports the actual capacity change to the probe.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the byte size overflows or the
    /// grant or pool refuses the growth; the buffer is unchanged in that case.
    fn grow_to(&mut self, target: usize, work: &mut TextWork) -> Result<(), SearchError> {
        let before = self.capacity_bytes();
        let previous = self.charge.bytes();
        let wanted = target
            .checked_mul(size_of::<T>())
            .ok_or_else(|| SearchError::resource("buffer bytes overflow usize"))?;
        if let Err(error) = work.grow(&mut self.charge, wanted) {
            work.observe_refused_capacity(before, self.capacity_bytes());
            return Err(error);
        }
        self.items.reserve_exact(target - self.items.len());
        work.release(&mut self.charge, previous);
        work.observe_capacity(before, self.capacity_bytes(), self.charge.bytes());
        Ok(())
    }

    /// Returns the number of elements this buffer can hold without reallocating.
    #[must_use]
    pub(in crate::vortex) fn capacity(&self) -> usize {
        self.items.capacity()
    }

    /// Transfers ownership of the backing vector without copying, releasing this
    /// buffer's reservation when the internal charge drops.
    #[must_use]
    pub(in crate::vortex) fn into_vec(self) -> Vec<T> {
        self.items
    }

    /// Returns the bytes the vector's actual capacity occupies.
    fn capacity_bytes(&self) -> usize {
        self.items.capacity().saturating_mul(size_of::<T>())
    }

    /// Appends one element, charging any growth first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when growth is refused.
    pub(in crate::vortex) fn push(
        &mut self,
        item: T,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.reserve(1, work)?;
        self.items.push(item);
        Ok(())
    }

    /// Removes every element and keeps the charged capacity.
    pub(in crate::vortex) fn clear(&mut self) {
        self.items.clear();
    }

    /// Shortens the buffer to `len` elements and keeps the charged capacity.
    pub(in crate::vortex) fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }

    /// Removes and returns the last element while preserving charged capacity.
    pub(in crate::vortex) fn pop(&mut self) -> Option<T> {
        self.items.pop()
    }
}

/// Validated UTF-8 [`String`] buffer whose every capacity increase is admitted
/// through [`TextWork`] before growth.
#[derive(Debug)]
pub(in crate::vortex) struct ChargedString {
    /// Backing validated UTF-8 buffer.
    text: String,
    /// Reservation covering `text.capacity()` bytes.
    charge: Charge,
}

impl ChargedString {
    /// Creates an empty string buffer with no reserved bytes.
    pub(in crate::vortex) fn new(work: &TextWork, kind: ChargeKind) -> Self {
        Self {
            text: String::new(),
            charge: work.charge(kind),
        }
    }

    /// Current UTF-8 byte length.
    #[must_use]
    pub(in crate::vortex) const fn len(&self) -> usize {
        self.text.len()
    }

    /// Borrows the validated UTF-8 contents in O(1) time without revalidation.
    #[must_use]
    pub(in crate::vortex) fn as_str(&self) -> &str {
        &self.text
    }

    /// Removes all contents while keeping the admitted capacity.
    pub(in crate::vortex) fn clear(&mut self) {
        self.text.clear();
    }

    /// Shortens the buffer to `len` UTF-8 bytes while keeping admitted capacity.
    ///
    /// # Panics
    ///
    /// Panics if `len` does not lie on a UTF-8 character boundary.
    pub(in crate::vortex) fn truncate(&mut self, len: usize) {
        self.text.truncate(len);
    }

    /// Ensures room for `additional` bytes, charging growth first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when reservation growth is refused or overflows `usize`.
    pub(in crate::vortex) fn reserve(
        &mut self,
        additional: usize,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let needed = self
            .text
            .len()
            .checked_add(additional)
            .ok_or_else(|| SearchError::resource("string buffer length overflows usize"))?;
        if needed <= self.text.capacity() {
            return Ok(());
        }
        let target = needed.max(self.text.capacity().saturating_mul(2));
        let before = self.text.capacity();
        let previous = self.charge.bytes();
        if let Err(error) = work.grow(&mut self.charge, target) {
            work.observe_refused_capacity(before, self.text.capacity());
            return Err(error);
        }
        self.text.reserve_exact(target - self.text.len());
        work.release(&mut self.charge, previous);
        work.observe_capacity(before, self.text.capacity(), self.charge.bytes());
        Ok(())
    }

    /// Appends a validated UTF-8 slice, charging growth first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when growth is refused.
    pub(in crate::vortex) fn push_str(
        &mut self,
        s: &str,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.reserve(s.len(), work)?;
        self.text.push_str(s);
        Ok(())
    }

    /// Appends one UTF-8 scalar `ch`, charging growth first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when growth is refused.
    pub(in crate::vortex) fn push(
        &mut self,
        ch: char,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        let mut buf = [0_u8; 4];
        self.push_str(ch.encode_utf8(&mut buf), work)
    }
}

impl<T: Copy> Charged<T> {
    /// Appends a slice, charging any growth first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when growth is refused.
    pub(in crate::vortex) fn extend_from_slice(
        &mut self,
        items: &[T],
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.reserve(items.len(), work)?;
        self.items.extend_from_slice(items);
        Ok(())
    }

    /// Appends `count` copies of `value`, charging any growth first.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when growth is refused.
    pub(in crate::vortex) fn extend_filled(
        &mut self,
        count: usize,
        value: T,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.reserve(count, work)?;
        let len = self.items.len() + count;
        self.items.resize(len, value);
        Ok(())
    }
}

impl<T> Deref for Charged<T> {
    type Target = [T];

    /// Borrows the elements.
    fn deref(&self) -> &[T] {
        &self.items
    }
}

impl<T> DerefMut for Charged<T> {
    /// Borrows the elements mutably; length and capacity cannot change.
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.items
    }
}

/// How a test interrupts an operation after its first actual unit.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
enum Interruption {
    /// Cancel the operation's real token.
    Cancel,
    /// Advance the work clock past the real deadline.
    Expire,
}

/// Faults a test arms on the real work path.
#[cfg(test)]
#[derive(Debug, Default)]
struct Faults {
    /// Offset added to the monotonic clock reading.
    skew: std::time::Duration,
    /// Interruption fired after the first unit of the named dimension.
    ///
    /// While it is armed, [`TextWork::room`] offers one unit of that
    /// dimension, so the first metered chunk is exactly one unit (one scalar
    /// for input that cannot split below a scalar).
    interruption: Option<(WorkUnit, Interruption)>,
    /// Refuse the next output reservation.
    refuse_output: bool,
}

/// One operation's memory grant, work meter, interruption state and probe.
///
/// The caller supplies the pool, a finite grant, the cancellation token and
/// the deadline. Every bind, build and evaluation borrows it mutably; values
/// those calls return hold their reservations until dropped, so
/// [`Self::held_bytes`] returns to its earlier value once they are gone.
#[derive(Debug)]
pub struct TextWork {
    /// Caller's existing memory pool.
    pool: Arc<dyn MemoryPool>,
    /// Finite caller ceiling, enforced before the pool is asked.
    grant_bytes: usize,
    /// Bytes every live charge of this operation holds.
    held: Arc<AtomicUsize>,
    /// Per-kind live held bytes in tests.
    #[cfg(test)]
    by_kind: Arc<[AtomicUsize; 3]>,
    /// Caller-owned cancellation.
    cancel: CancellationToken,
    /// Caller-owned deadline.
    deadline: Instant,
    /// Units per dimension since the previous check.
    since_check: [usize; 4],
    /// Dictionary terms buffered per expansion batch.
    expansion_terms: usize,
    /// Optional operation-local diagnostics; `None` records nothing.
    probe: Option<Box<Observations>>,
    /// Test-armed faults on the real path.
    #[cfg(test)]
    faults: Faults,
}

impl TextWork {
    /// Binds a finite grant on `pool` to `cancel` and `deadline`.
    ///
    /// Diagnostics start disabled. Expansion buffers hold one check interval
    /// of dictionary terms ([`WorkUnit::Terms`]).
    #[must_use]
    pub fn new(
        pool: Arc<dyn MemoryPool>,
        grant_bytes: usize,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Self {
        Self {
            pool,
            grant_bytes,
            held: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            by_kind: Arc::new([const { AtomicUsize::new(0) }; 3]),
            cancel,
            deadline,
            since_check: [0; 4],
            expansion_terms: WorkUnit::Terms.limit(),
            probe: None,
            #[cfg(test)]
            faults: Faults::default(),
        }
    }

    /// Enables operation-local observations from this point on.
    #[must_use]
    pub fn with_observations(mut self) -> Self {
        self.probe = Some(Box::new(Observations::starting_at(self.held_bytes())));
        self
    }

    /// Returns the caller's finite grant.
    #[must_use]
    pub const fn grant_bytes(&self) -> usize {
        self.grant_bytes
    }

    /// Returns the bytes every live value of this operation still holds.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }

    /// Returns the observations, or `None` when diagnostics are disabled.
    #[must_use]
    pub fn observations(&self) -> Option<&Observations> {
        self.probe.as_deref()
    }

    /// Clears observed samples without releasing any charge.
    pub fn reset_observations(&mut self) {
        let held = self.held_bytes();
        if let Some(probe) = self.probe.as_deref_mut() {
            *probe = Observations::starting_at(held);
        }
    }

    /// Returns the dictionary terms one expansion batch may buffer.
    pub(super) const fn expansion_terms(&self) -> usize {
        self.expansion_terms
    }

    /// Returns the probe for recording, when enabled.
    pub(super) fn probe(&mut self) -> Option<&mut Observations> {
        self.probe.as_deref_mut()
    }

    /// Adds `amount` to the counter `field` selects; does nothing when
    /// diagnostics are disabled.
    /// Adds `amount` to one probe counter when diagnostics are enabled; performs zero work when
    /// disabled.
    pub(in crate::vortex) fn record(
        &mut self,
        field: fn(&mut Observations) -> &mut usize,
        amount: usize,
    ) {
        if let Some(probe) = self.probe.as_deref_mut() {
            Observations::add(field(probe), amount);
        }
    }

    /// Registers an empty reservation for `kind` on the caller's pool.
    pub(super) fn charge(&self, kind: ChargeKind) -> Charge {
        Charge {
            reservation: MemoryConsumer::new(kind.consumer()).register(&self.pool),
            held: Arc::clone(&self.held),
            #[cfg(test)]
            by_kind: Arc::clone(&self.by_kind),
            kind,
        }
    }

    /// Reserves `bytes` directly without allocating a backing vector, returning a
    /// live [`Charge`] guard that releases the reservation on drop.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the grant or the pool refuses;
    /// nothing is held in that case.
    pub(in crate::vortex) fn reserve_bytes(
        &mut self,
        bytes: usize,
        kind: ChargeKind,
    ) -> Result<Charge, SearchError> {
        let mut charge = self.charge(kind);
        self.grow(&mut charge, bytes)?;
        Ok(charge)
    }

    /// Adds `bytes` to `charge`, checking the caller ceiling before the pool.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the grant or the pool refuses;
    /// nothing is held in that case.
    ///
    /// # Panics
    ///
    /// Panics if `charge` was created by a different [`TextWork`].
    pub(in crate::vortex) fn grow(
        &mut self,
        charge: &mut Charge,
        bytes: usize,
    ) -> Result<(), SearchError> {
        assert!(
            Arc::ptr_eq(&charge.held, &self.held),
            "cannot grow a charge under a different TextWork"
        );
        if bytes == 0 {
            return Ok(());
        }
        #[cfg(test)]
        if charge.kind == ChargeKind::Output && std::mem::take(&mut self.faults.refuse_output) {
            return Err(self.refuse(charge.kind, "the output reservation was denied".to_owned()));
        }
        let held = self.held_bytes();
        if held
            .checked_add(bytes)
            .is_none_or(|total| total > self.grant_bytes)
        {
            let detail = format!(
                "{bytes} bytes exceed the {} byte grant with {held} bytes held",
                self.grant_bytes
            );
            return Err(self.refuse(charge.kind, detail));
        }
        if let Err(error) = charge.reservation.try_grow(bytes) {
            return Err(self.refuse(charge.kind, error.to_string()));
        }
        #[cfg(test)]
        charge.by_kind[charge.kind.index()].fetch_add(bytes, Ordering::AcqRel);
        let total = self.held.fetch_add(bytes, Ordering::AcqRel) + bytes;
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.admitted(total);
        }
        Ok(())
    }

    /// Releases `bytes` from `charge` back to this operation's held total and
    /// pool reservation after a moving reallocation drops its prior buffer.
    ///
    /// # Panics
    ///
    /// Panics if `charge` was created by a different [`TextWork`].
    fn release(&mut self, charge: &mut Charge, bytes: usize) {
        assert!(
            Arc::ptr_eq(&charge.held, &self.held),
            "cannot release a charge under a different TextWork"
        );
        let released = bytes.min(charge.reservation.size());
        if released == 0 {
            return;
        }
        charge.reservation.shrink(released);
        #[cfg(test)]
        charge.by_kind[charge.kind.index()].fetch_sub(released, Ordering::AcqRel);
        self.held.fetch_sub(released, Ordering::AcqRel);
    }

    /// Records one refusal and builds its error.
    fn refuse(&mut self, kind: ChargeKind, detail: String) -> SearchError {
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.refused(kind == ChargeKind::Output);
        }
        SearchError::resource(format!("{}: {detail}", kind.consumer()))
    }

    /// Reports an actual capacity change and the live charge covering it.
    pub(super) fn observe_capacity(&mut self, before: usize, after: usize, covered: usize) {
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.capacity_changed(before, after, covered);
        }
    }

    /// Reports the capacity seen after a refused reservation.
    pub(super) fn observe_refused_capacity(&mut self, before: usize, after: usize) {
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.refused_capacity(before, after);
        }
    }

    /// Returns how many more `unit`s may run before the next check.
    pub(in crate::vortex) fn room(&self, unit: WorkUnit) -> usize {
        let room = unit.limit().saturating_sub(self.since_check[unit.index()]);
        #[cfg(test)]
        if self
            .faults
            .interruption
            .is_some_and(|(armed, _)| armed == unit)
        {
            return room.min(1);
        }
        room
    }

    /// Returns the input bytes that may run before the next check, never
    /// fewer than `scalar`, the width of the next character to consume.
    ///
    /// When the remaining room cannot hold that character, the check runs
    /// early and a full interval starts, so a window always makes progress
    /// without exceeding [`WorkUnit::InputBytes`] between checks.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] when
    /// the early check observes either.
    pub(in crate::vortex) fn input_room(&mut self, scalar: usize) -> Result<usize, SearchError> {
        let room = self.room(WorkUnit::InputBytes);
        if room >= scalar {
            return Ok(room);
        }
        #[cfg(test)]
        if self
            .faults
            .interruption
            .is_some_and(|(armed, _)| armed == WorkUnit::InputBytes)
            && WorkUnit::InputBytes
                .limit()
                .saturating_sub(self.since_check[WorkUnit::InputBytes.index()])
                >= scalar
        {
            return Ok(scalar);
        }
        self.check()?;
        Ok(self
            .room(WorkUnit::InputBytes)
            .max(scalar.min(WorkUnit::InputBytes.limit())))
    }

    /// Records `bytes` of consumed input, checking first when they would
    /// carry the interval past [`WorkUnit::InputBytes`].
    ///
    /// Work nested inside an input window meters through here too, so no
    /// combination of passes exceeds the bound between two checks.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] when
    /// the early check or the check at the bound observes either.
    pub(super) fn consume_input(&mut self, bytes: usize) -> Result<(), SearchError> {
        self.input_room(bytes)?;
        self.advance(WorkUnit::InputBytes, bytes)
    }

    /// Records `units` of completed work and checks at the dimension's bound.
    ///
    /// Callers never exceed [`Self::room`], so a check runs exactly when a
    /// dimension reaches its limit.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Cancelled`] or [`SearchError::Deadline`] when
    /// the check at the bound observes either.
    pub(in crate::vortex) fn advance(
        &mut self,
        unit: WorkUnit,
        units: usize,
    ) -> Result<(), SearchError> {
        if units == 0 {
            return Ok(());
        }
        let slot = &mut self.since_check[unit.index()];
        *slot = slot.saturating_add(units);
        let reached = *slot >= unit.limit();
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.worked(unit, units);
        }
        #[cfg(test)]
        self.fire_armed(unit);
        if reached {
            self.check()?;
        }
        Ok(())
    }

    /// Checks cancellation and the deadline and starts a new interval.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Cancelled`] when the token is cancelled, then
    /// [`SearchError::Deadline`] when the deadline has passed.
    pub(in crate::vortex) fn check(&mut self) -> Result<(), SearchError> {
        #[cfg(test)]
        super::format::flush_dictionary_key_read_interval_for_test();
        self.since_check = [0; 4];
        let cancelled = self.cancel.is_cancelled();
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.polled();
        }
        if cancelled {
            return Err(SearchError::Cancelled {
                detail: "observed at a work-limit check".to_owned(),
            });
        }
        if self.now() >= self.deadline {
            return Err(SearchError::Deadline {
                detail: "observed at a work-limit check".to_owned(),
            });
        }
        Ok(())
    }

    /// Reads the monotonic clock the deadline is compared with.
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

/// Test constructors and fault injection on the real work path.
#[cfg(test)]
impl TextWork {
    /// Deadline distance for test operations; tests expire it by skewing the
    /// clock, never by sleeping.
    const TEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3600);

    /// Returns the bytes currently held by scratch reservations of this work.
    pub(crate) fn scratch_held_bytes(&self) -> usize {
        self.by_kind[ChargeKind::Scratch.index()].load(Ordering::Acquire)
    }

    /// Returns the bytes currently held by output reservations of this work.
    pub(crate) fn output_held_bytes(&self) -> usize {
        self.by_kind[ChargeKind::Output.index()].load(Ordering::Acquire)
    }

    /// Builds a work context over a fresh bounded test pool without diagnostics.
    pub(crate) fn bounded(grant_bytes: usize) -> Self {
        Self::new(
            crate::resources::bounded_memory_pool(grant_bytes),
            grant_bytes,
            CancellationToken::new(),
            Instant::now() + Self::TEST_DEADLINE,
        )
    }

    /// Builds the same work context as [`Self::bounded`] with diagnostics on.
    pub(crate) fn observed(grant_bytes: usize) -> Self {
        Self::bounded(grant_bytes).with_observations()
    }

    /// Caps expansion buffers at `terms` (at least one), or restores the
    /// default.
    pub(crate) fn limit_expansion_terms_for_test(&mut self, terms: Option<usize>) {
        self.expansion_terms = terms.unwrap_or(WorkUnit::Terms.limit()).max(1);
    }

    /// Holds `bytes` of this operation's grant and pool as a competing claim.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the grant or pool refuses the
    /// bytes; nothing is held in that case.
    pub(crate) fn reserve_for_test(&mut self, bytes: usize) -> Result<Charge, SearchError> {
        let mut charge = self.charge(ChargeKind::Scratch);
        self.grow(&mut charge, bytes)?;
        Ok(charge)
    }

    /// Cancels the real token after the first completed `unit` and records
    /// interval history from here on.
    pub(crate) fn cancel_after_first_unit_for_test(&mut self, unit: WorkUnit) {
        self.arm(unit, Interruption::Cancel);
    }

    /// Moves the work clock past the real deadline after the first `unit`
    /// and records interval history from here on.
    pub(crate) fn expire_after_first_unit_for_test(&mut self, unit: WorkUnit) {
        self.arm(unit, Interruption::Expire);
    }

    /// Arms `interruption` after the first `unit` and enables the probe's
    /// test-only interval history.
    fn arm(&mut self, unit: WorkUnit, interruption: Interruption) {
        self.faults.interruption = Some((unit, interruption));
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.record_intervals();
        }
    }

    /// Denies the next output reservation at its real call site.
    pub(crate) fn refuse_next_output_reservation_for_test(&mut self) {
        self.faults.refuse_output = true;
    }

    /// Grows a real buffer without a charge and reports it to the probe.
    pub(crate) fn exercise_uncharged_growth_for_test(&mut self) {
        let mut buffer: Vec<u8> = Vec::new();
        buffer.reserve_exact(64);
        self.observe_capacity(0, buffer.capacity(), 0);
    }

    /// Fires an armed interruption once the first `unit` has completed and
    /// records the units completed at that moment.
    fn fire_armed(&mut self, unit: WorkUnit) {
        let Some((armed, interruption)) = self.faults.interruption else {
            return;
        };
        if armed != unit {
            return;
        }
        self.faults.interruption = None;
        match interruption {
            Interruption::Cancel => self.cancel.cancel(),
            Interruption::Expire => {
                self.faults.skew = self.deadline.saturating_duration_since(Instant::now())
                    + std::time::Duration::from_nanos(1);
            }
        }
        if let Some(probe) = self.probe.as_deref_mut() {
            probe.injected(unit);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, StringArray};
    use arrow::record_batch::RecordBatch;

    use super::{TextWork, WorkUnit};
    use crate::oracle::fused::test_support::count_thread_allocation_stats;
    use crate::vortex::text::{BatchText, Predicate, SearchError};

    /// An armed interruption fires after exactly one unit of its dimension
    /// and records that progress; the check at the bound then reports it.
    #[test]
    fn interruption_fires_after_the_first_unit() {
        for unit in WorkUnit::ALL {
            for deadline in [false, true] {
                let mut work = TextWork::observed(1 << 10);
                if deadline {
                    work.expire_after_first_unit_for_test(unit);
                } else {
                    work.cancel_after_first_unit_for_test(unit);
                }
                assert_eq!(work.room(unit), 1);
                work.advance(unit, 1).expect("one unit is below the bound");
                let probe = work.observations().expect("probe");
                assert_eq!(probe.injected_after(unit), Some(1), "{unit:?}");
                assert_eq!(work.room(unit), unit.limit() - 1);
                match work.advance(unit, unit.limit() - 1) {
                    Err(SearchError::Deadline { .. }) if deadline => {}
                    Err(SearchError::Cancelled { .. }) if !deadline => {}
                    other => panic!("expected the armed interruption, got {other:?}"),
                }
                let probe = work.observations().expect("probe");
                assert_eq!(probe.intervals_including_exit(unit), [unit.limit(), 0]);
            }
        }
        let mut work = TextWork::observed(1 << 10);
        work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
        assert_eq!(work.input_room(3).expect("one whole scalar"), 3);
    }

    /// Enabled diagnostics grow no buffer of their own: scans with one and
    /// with many checks make the same allocations beyond the charged
    /// growths the probe matched.
    #[test]
    fn enabled_diagnostics_add_no_allocations_per_check() {
        let mut extra = Vec::new();
        for rows in [1_000, 70_000, 70_000] {
            let column: ArrayRef = Arc::new(StringArray::from(vec!["dense"; rows]));
            let batch = RecordBatch::try_from_iter([("detail", column)]).expect("one column");
            let mut work = TextWork::bounded(64 << 20).with_observations();
            let query = BatchText::bind(&batch, "detail", Predicate::Token("dense"), &mut work)
                .expect("bind");
            work.reset_observations();
            let (answer, stats) =
                count_thread_allocation_stats(|| query.exact(None, &mut work).expect("scan"));
            let probe = work.observations().expect("enabled");
            assert_eq!(probe.unadmitted_growths, 0);
            extra.push((probe.polls > 5, stats.total_calls() - probe.growths));
            drop((answer, query));
            assert_eq!(work.held_bytes(), 0);
        }
        assert_eq!(extra[0].1, extra[1].1);
        assert_eq!(extra[1], extra[2]);
        assert!(!extra[0].0 && extra[1].0);
    }

    /// Growing a charge under a different [`TextWork`] panics immediately rather
    /// than corrupting held-byte accounting across grants.
    #[test]
    #[should_panic(expected = "cannot grow a charge under a different TextWork")]
    fn cross_work_charge_growth_is_rejected() {
        let owner = TextWork::bounded(1 << 10);
        let mut other = TextWork::bounded(1 << 10);
        let mut charge = owner.charge(super::ChargeKind::Scratch);
        let _ = other.grow(&mut charge, 8);
    }

    /// Even when an interruption is armed across an early boundary check, `input_room`
    /// never returns fewer bytes than the next UTF-8 scalar width.
    #[test]
    fn input_room_never_returns_below_scalar_after_early_check() {
        let mut work = TextWork::observed(1 << 10);
        work.advance(WorkUnit::InputBytes, WorkUnit::InputBytes.limit() - 2)
            .expect("below bound");
        work.cancel_after_first_unit_for_test(WorkUnit::InputBytes);
        assert_eq!(work.input_room(4).expect("early check resets room"), 4);
    }

    /// Growing a non-empty [`Charged`] buffer admits `before + wanted` bytes
    /// across the moving reallocation peak and releases `before` once done.
    #[test]
    fn grow_to_covers_moving_reallocation_peak() {
        let mut work = TextWork::observed(128);
        let mut buf: super::Charged<u8> =
            super::Charged::with_capacity(64, &mut work, super::ChargeKind::Scratch)
                .expect("initial 64");
        buf.push(b'x', &mut work).expect("within 64");
        assert_eq!(work.held_bytes(), 64);
        work.reset_observations();

        let err = buf
            .reserve_exact(127, &mut work)
            .expect_err("128-byte grant cannot cover 64 + 128 moving peak");
        assert!(matches!(err, SearchError::Resource { .. }));
        assert_eq!(work.observations().expect("probe").refused_growths, 0);
        assert_eq!(buf.capacity_bytes(), 64);
        assert_eq!(work.held_bytes(), 64);
        drop(buf);
        assert_eq!(work.held_bytes(), 0);

        let mut work = TextWork::observed(192);
        let mut buf: super::Charged<u8> =
            super::Charged::with_capacity(64, &mut work, super::ChargeKind::Scratch)
                .expect("initial 64");
        buf.push(b'x', &mut work).expect("within 64");
        buf.reserve_exact(127, &mut work)
            .expect("192-byte grant covers 64 + 128 moving peak");
        assert!(work.observations().expect("probe").peak_bytes >= 192);
        assert_eq!(work.held_bytes(), 128);
        assert_eq!(buf.capacity_bytes(), 128);
        drop(buf);
        assert_eq!(work.held_bytes(), 0);
    }
}
