//! Charged growth and bounded cancellation intervals for history operations.

use std::cmp::Ordering;

use tokio_util::sync::CancellationToken;

use super::HistoryError;

/// Most variable-width bytes processed between two cancellation checks, and the uncompressed
/// target of one frame.
pub(super) const BYTE_INTERVAL: usize = 64 * 1024;
/// Most fixed-width entries processed between two cancellation checks.
const ENTRY_INTERVAL: usize = 8_192;

/// Why one step stopped early.
#[derive(Debug)]
pub(super) enum Stop {
    /// Optional work does not fit its budget. The caller falls back to ordinary storage.
    Full,
    /// The whole operation fails.
    Fail(HistoryError),
}

impl From<HistoryError> for Stop {
    /// An error always ends the operation; only a budget reports [`Stop::Full`].
    fn from(error: HistoryError) -> Self {
        Self::Fail(error)
    }
}

impl Stop {
    /// This stop as an operation failure, for work that has no fallback.
    pub(super) fn mandatory(self, granted: usize) -> HistoryError {
        match self {
            Self::Full => HistoryError::Capacity { granted },
            Self::Fail(error) => error,
        }
    }
}

/// One fixed share of an operation's grant.
///
/// Every backing allocation is charged at its full capacity before it is made, including the old
/// and new backing that coexist while a vector grows. The limit never moves, so what fits
/// depends only on the input and the grant.
#[derive(Debug)]
pub(super) struct Budget {
    /// Fixed byte ceiling.
    limit: usize,
    /// Bytes charged now.
    used: usize,
    /// Highest value `used` has reached.
    peak: usize,
}

impl Budget {
    /// An empty budget of `limit` bytes.
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            used: 0,
            peak: 0,
        }
    }

    /// Bytes charged now.
    pub(super) fn used(&self) -> usize {
        self.used
    }

    /// Highest number of bytes charged at once.
    pub(super) fn peak(&self) -> usize {
        self.peak
    }

    /// Charge `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`], charging nothing, when they do not fit.
    pub(super) fn charge(&mut self, bytes: usize) -> Result<(), Stop> {
        let used = self.used.checked_add(bytes).ok_or(Stop::Full)?;
        if used > self.limit {
            return Err(Stop::Full);
        }
        self.used = used;
        self.peak = self.peak.max(used);
        Ok(())
    }

    /// Return `bytes` whose allocation is gone.
    pub(super) fn release(&mut self, bytes: usize) {
        self.used = self.used.saturating_sub(bytes);
    }

    /// Return to an earlier [`Self::used`] once everything charged since has been dropped.
    pub(super) fn release_to(&mut self, used: usize) {
        self.used = self.used.min(used);
    }

    /// Make room for `additional` more elements, doubling when that fits and otherwise growing
    /// to exactly what is needed.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`], leaving `vec` unchanged, when the new backing does not fit beside
    /// the old one, and [`Stop::Fail`] on cancellation.
    pub(super) fn reserve<T>(
        &mut self,
        vec: &mut Vec<T>,
        additional: usize,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let need = vec.len().checked_add(additional).ok_or(Stop::Full)?;
        let old = vec.capacity();
        if need <= old {
            return Ok(());
        }
        let double = need.max(old.saturating_mul(2)).max(4);
        let room = self.exact(double).or_else(|_| self.exact(need))?;
        self.refill(vec, room, meter)
    }

    /// Move the elements of `vec` into `room` and make it the backing of `vec`.
    ///
    /// The move is explicit because a reallocation would copy any amount between two checks.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Fail`] on cancellation, after which the elements are gone.
    fn refill<T>(
        &mut self,
        vec: &mut Vec<T>,
        mut room: Vec<T>,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        let size = size_of::<T>();
        // Single bytes are variable-width content; anything wider is an entry as well.
        let step = if size > 1 {
            ENTRY_INTERVAL.min(BYTE_INTERVAL / size)
        } else {
            BYTE_INTERVAL
        };
        let old = vec.capacity() * size;
        let mut rest = std::mem::take(vec).into_iter();
        while rest.len() > 0 {
            let count = rest.len().min(step);
            meter.bytes(count * size)?;
            if size > 1 {
                meter.entries(count)?;
            }
            room.extend(rest.by_ref().take(step));
        }
        drop(rest);
        self.release(old);
        *vec = room;
        Ok(())
    }

    /// `vec` without spare capacity.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the exact backing does not fit beside the current one and
    /// [`Stop::Fail`] on cancellation.
    pub(super) fn fit<T>(
        &mut self,
        mut vec: Vec<T>,
        meter: &mut Meter<'_>,
    ) -> Result<Box<[T]>, Stop> {
        if vec.len() < vec.capacity() {
            let room = self.exact(vec.len())?;
            self.refill(&mut vec, room, meter)?;
        }
        Ok(vec.into_boxed_slice())
    }

    /// An empty vector with room for exactly `capacity` elements.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when it does not fit.
    pub(super) fn exact<T>(&mut self, capacity: usize) -> Result<Vec<T>, Stop> {
        let bytes = capacity.checked_mul(size_of::<T>()).ok_or(Stop::Full)?;
        self.charge(bytes)?;
        let mut vec = Vec::new();
        if vec.try_reserve_exact(capacity).is_err() {
            self.release(bytes);
            return Err(Stop::Full);
        }
        // The allocator may round up, and the difference must fit the limit too.
        if let Err(stop) = self.charge(vec.capacity() * size_of::<T>() - bytes) {
            self.release(bytes);
            return Err(stop);
        }
        Ok(vec)
    }

    /// A copy of `values` that carries no spare capacity.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the copy does not fit and [`Stop::Fail`] on cancellation.
    pub(super) fn boxed<T: Copy>(
        &mut self,
        values: &[T],
        meter: &mut Meter<'_>,
    ) -> Result<Box<[T]>, Stop> {
        let mut copy = self.exact(values.len())?;
        for chunk in values.chunks(ENTRY_INTERVAL) {
            meter.entries(chunk.len())?;
            copy.extend_from_slice(chunk);
        }
        Ok(copy.into_boxed_slice())
    }

    /// Append `bytes` to `out`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when `out` cannot grow and [`Stop::Fail`] on cancellation.
    pub(super) fn append(
        &mut self,
        out: &mut Vec<u8>,
        bytes: &[u8],
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        self.reserve(out, bytes.len(), meter)?;
        for chunk in bytes.chunks(BYTE_INTERVAL) {
            meter.bytes(chunk.len())?;
            out.extend_from_slice(chunk);
        }
        Ok(())
    }

    /// Append `count` copies of `value` to `out`.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when `out` cannot grow and [`Stop::Fail`] on cancellation.
    pub(super) fn fill<T: Copy>(
        &mut self,
        out: &mut Vec<T>,
        count: usize,
        value: T,
        meter: &mut Meter<'_>,
    ) -> Result<(), Stop> {
        self.reserve(out, count, meter)?;
        let end = out.len() + count;
        while out.len() < end {
            let step = (end - out.len()).min(ENTRY_INTERVAL);
            meter.entries(step)?;
            out.resize(out.len() + step, value);
        }
        Ok(())
    }
}

/// Counts work since the last cancellation check.
///
/// Callers report each unit before doing it, so no more than one interval of either kind passes
/// between checks.
#[derive(Debug)]
pub(super) struct Meter<'a> {
    /// The caller's cancellation signal.
    cancel: &'a CancellationToken,
    /// Variable-width bytes since the last check.
    bytes: usize,
    /// Fixed-width entries since the last check.
    entries: usize,
    /// Checks made so far, so a test can locate them.
    #[cfg(test)]
    pub(super) checks: usize,
}

impl<'a> Meter<'a> {
    /// Start counting work under `cancel`.
    pub(super) fn new(cancel: &'a CancellationToken) -> Self {
        Self {
            cancel,
            bytes: 0,
            entries: 0,
            #[cfg(test)]
            checks: 0,
        }
    }

    /// Check for cancellation now.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn check(&mut self) -> Result<(), HistoryError> {
        self.bytes = 0;
        self.entries = 0;
        #[cfg(test)]
        {
            self.checks += 1;
        }
        if self.cancel.is_cancelled() {
            return Err(HistoryError::Cancelled);
        }
        Ok(())
    }

    /// Report `count` variable-width bytes about to be processed, at most [`BYTE_INTERVAL`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    ///
    /// # Panics
    ///
    /// Panics in debug builds when a caller has not split longer work.
    pub(super) fn bytes(&mut self, count: usize) -> Result<(), HistoryError> {
        debug_assert!(count <= BYTE_INTERVAL, "{count} bytes in one step");
        if self.bytes + count > BYTE_INTERVAL {
            self.check()?;
        }
        self.bytes += count;
        Ok(())
    }

    /// Report `count` fixed-width entries about to be visited, at most [`ENTRY_INTERVAL`].
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    ///
    /// # Panics
    ///
    /// Panics in debug builds when a caller has not split longer work.
    pub(super) fn entries(&mut self, count: usize) -> Result<(), HistoryError> {
        debug_assert!(count <= ENTRY_INTERVAL, "{count} entries in one step");
        if self.entries + count > ENTRY_INTERVAL {
            self.check()?;
        }
        self.entries += count;
        Ok(())
    }

    /// Compare two byte strings lexicographically.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn compare(&mut self, left: &[u8], right: &[u8]) -> Result<Ordering, HistoryError> {
        for (left, right) in left.chunks(BYTE_INTERVAL).zip(right.chunks(BYTE_INTERVAL)) {
            self.bytes(left.len().max(right.len()))?;
            let order = left.cmp(right);
            if order != Ordering::Equal {
                return Ok(order);
            }
        }
        Ok(left.len().cmp(&right.len()))
    }

    /// Whether two byte strings are identical.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn same(&mut self, left: &[u8], right: &[u8]) -> Result<bool, HistoryError> {
        Ok(left.len() == right.len() && self.compare(left, right)? == Ordering::Equal)
    }

    /// Whether two reference lists are identical.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn same_references(
        &mut self,
        left: &[u32],
        right: &[u32],
    ) -> Result<bool, HistoryError> {
        if left.len() != right.len() {
            return Ok(false);
        }
        for (left, right) in left
            .chunks(ENTRY_INTERVAL)
            .zip(right.chunks(ENTRY_INTERVAL))
        {
            self.entries(left.len())?;
            if left != right {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
