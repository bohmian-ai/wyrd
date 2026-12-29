//! Hash index over interned entries that the caller stores and compares.

use twox_hash::XxHash3_128;

use super::HistoryError;
use super::budget::{BYTE_INTERVAL, Budget, Meter, Stop};

/// Chain terminator, and the marker for an absent reference.
pub(super) const NONE: u32 = u32::MAX;

/// One indexed entry.
#[derive(Clone, Copy, Debug)]
struct Link {
    /// Full hash of the entry.
    hash: u64,
    /// The previous entry in the same bucket.
    next: u32,
}

/// Maps hashes to dense entry ids in insertion order.
///
/// The newest entry heads its bucket, so removing entries newest first undoes them exactly. The
/// index only narrows candidates; callers confirm every hit with a full comparison.
#[derive(Debug, Default)]
pub(super) struct HashIndex {
    /// Newest entry of each bucket; the length is zero or a power of two.
    heads: Vec<u32>,
    /// One link per entry, by id.
    links: Vec<Link>,
}

impl HashIndex {
    /// The bucket holding `hash`.
    fn bucket(&self, hash: u64) -> usize {
        // The mask keeps the value below the bucket count, which is a usize.
        usize::try_from(hash & (self.heads.len() as u64 - 1)).unwrap_or(0)
    }

    /// The newest entry with `hash` among the entries inserted before `before`.
    ///
    /// Pass [`NONE`] to start and the last candidate to continue after it differed.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn candidate(
        &self,
        hash: u64,
        before: u32,
        meter: &mut Meter<'_>,
    ) -> Result<Option<u32>, HistoryError> {
        let mut at = match before {
            NONE if self.heads.is_empty() => NONE,
            NONE => self.heads[self.bucket(hash)],
            id => self.links[id as usize].next,
        };
        while at != NONE {
            meter.entries(1)?;
            let link = self.links[at as usize];
            if link.hash == hash {
                return Ok(Some(at));
            }
            at = link.next;
        }
        Ok(None)
    }

    /// Append an entry and return its id.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Full`] when the index cannot grow and [`Stop::Fail`] on cancellation.
    pub(super) fn insert(
        &mut self,
        hash: u64,
        budget: &mut Budget,
        meter: &mut Meter<'_>,
    ) -> Result<u32, Stop> {
        let id = to_u32(self.links.len())?;
        budget.reserve(&mut self.links, 1, meter)?;
        if self.links.len() == self.heads.len() {
            let mut heads = Vec::new();
            budget.fill(&mut heads, (self.heads.len() * 2).max(16), NONE, meter)?;
            let old = std::mem::replace(&mut self.heads, heads);
            budget.release(old.capacity() * size_of::<u32>());
            for index in 0..self.links.len() {
                // An interrupted rebuild leaves the index unusable; the operation is over then.
                meter.entries(1)?;
                self.link(index);
            }
        }
        self.links.push(Link { hash, next: NONE });
        self.link(self.links.len() - 1);
        Ok(id)
    }

    /// Put entry `index` at the head of its bucket.
    fn link(&mut self, index: usize) {
        let bucket = self.bucket(self.links[index].hash);
        self.links[index].next = self.heads[bucket];
        // `insert` admitted every index as a u32 below `NONE`.
        self.heads[bucket] = u32::try_from(index).unwrap_or(NONE);
    }

    /// Remove the newest entry.
    pub(super) fn pop(&mut self) {
        if let Some(link) = self.links.pop() {
            let bucket = self.bucket(link.hash);
            self.heads[bucket] = link.next;
        }
    }

    /// Remove the newest entries until `len` are left, keeping the backing.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
    pub(super) fn truncate(
        &mut self,
        len: usize,
        meter: &mut Meter<'_>,
    ) -> Result<(), HistoryError> {
        while self.links.len() > len {
            meter.entries(1)?;
            self.pop();
        }
        Ok(())
    }
}

/// Hash `bytes`, continuing from `seed`.
///
/// # Errors
///
/// Returns [`HistoryError::Cancelled`] once the caller has cancelled.
pub(super) fn hash(seed: u64, bytes: &[u8], meter: &mut Meter<'_>) -> Result<u64, HistoryError> {
    let mut hash = seed;
    for chunk in bytes.chunks(BYTE_INTERVAL) {
        meter.bytes(chunk.len())?;
        hash = low_half(XxHash3_128::oneshot_with_seed(hash, chunk));
    }
    Ok(hash)
}

/// The low 64 bits of `wide`.
fn low_half(wide: u128) -> u64 {
    u64::try_from(wide & u128::from(u64::MAX)).unwrap_or(0)
}

/// `value` as a stored reference or length below [`NONE`].
///
/// # Errors
///
/// Returns [`Stop::Full`] past that range, which closes the region like any other limit.
pub(super) fn to_u32(value: usize) -> Result<u32, Stop> {
    u32::try_from(value)
        .ok()
        .filter(|value| *value != NONE)
        .ok_or(Stop::Full)
}
