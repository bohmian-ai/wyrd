//! How much of its fixed allowance an execution's history uses.
//!
//! A history is bounded in encoded bytes, frame headers included, and in
//! logical facts, the admitted input and the terminal decision included. A
//! little of both is kept back so an execution that used up the rest can
//! still record how it ended.

use std::io;

use serde::Serialize;

use crate::FRAME_BYTES;
use crate::chain::frame_count;

/// The bytes each frame repeats beside its payload: tenant and execution (16
/// each), format (4), revision (8), its own, its predecessor's and its
/// input's digest (32 each), fact count, ordinal and frame count (4 each).
/// Revision zero is counted the same although it has no predecessor.
const HEADER_BYTES: u64 = 16 + 16 + 4 + 8 + 3 * 32 + 3 * 4;

/// An amount of history: encoded bytes and logical facts, each limited on its
/// own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Extent {
    /// Payload and frame header bytes.
    pub bytes: u64,
    /// Logical facts, however they were batched.
    pub facts: u64,
}

impl Extent {
    /// The most one execution's selected history holds.
    pub const LIMIT: Self = Self {
        bytes: 32 * 1024 * 1024,
        facts: 50_000,
    };

    /// The part of [`Self::LIMIT`] only the terminal decision may use.
    pub const CLOSURE: Self = Self {
        bytes: 64 * 1024,
        facts: 1,
    };

    /// What everything but the terminal decision fits in.
    pub const ORDINARY: Self = Self::LIMIT.less(Self::CLOSURE);

    /// This and `other`.
    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(other.bytes),
            facts: self.facts.saturating_add(other.facts),
        }
    }

    /// What of this `other` leaves; never below nothing.
    #[must_use]
    pub const fn less(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_sub(other.bytes),
            facts: self.facts.saturating_sub(other.facts),
        }
    }

    /// This `count` times.
    #[must_use]
    pub const fn times(self, count: u64) -> Self {
        Self {
            bytes: self.bytes.saturating_mul(count),
            facts: self.facts.saturating_mul(count),
        }
    }

    /// Whether neither part exceeds that of `limit`.
    #[must_use]
    pub const fn fits(self, limit: Self) -> bool {
        self.bytes <= limit.bytes && self.facts <= limit.facts
    }

    /// One revision of `facts` facts in `payload` bytes.
    ///
    /// Joining revisions never makes them larger, so the sum of what facts
    /// take alone bounds what they take in any batches.
    pub(crate) fn revision(payload: usize, facts: u32) -> Self {
        let headers =
            frame_count(payload).map_or(u64::MAX, |frames| u64::from(frames) * HEADER_BYTES);
        Self {
            bytes: (payload as u64).saturating_add(headers),
            facts: facts.into(),
        }
    }

    /// One frame of `payload` bytes, without the facts it is part of.
    pub(crate) const fn frame(payload: usize) -> Self {
        Self {
            bytes: (payload as u64).saturating_add(HEADER_BYTES),
            facts: 0,
        }
    }

    /// `item` as the only fact of its revision: the most recording it adds.
    ///
    /// # Errors
    /// Returns the JSON error when it does not encode.
    pub fn of(item: &impl Serialize) -> Result<Self, serde_json::Error> {
        Ok(Self::fact(Self::encoded(item)?))
    }

    /// A fact of `encoded` JSON bytes as the only one of its revision.
    #[must_use]
    pub const fn fact(encoded: u64) -> Self {
        let payload = encoded.saturating_add(8);
        Self {
            bytes: payload.saturating_add(
                payload
                    .div_ceil(FRAME_BYTES as u64)
                    .saturating_mul(HEADER_BYTES),
            ),
            facts: 1,
        }
    }

    /// The JSON bytes of `item`, without keeping them.
    ///
    /// # Errors
    /// Returns the JSON error when it does not encode.
    pub fn encoded(item: &impl Serialize) -> Result<u64, serde_json::Error> {
        let mut length = Length(0);
        serde_json::to_writer(&mut length, item)?;
        Ok(length.0)
    }
}

/// A writer that only counts.
struct Length(u64);

impl io::Write for Length {
    /// Count `bytes`.
    ///
    /// # Errors
    /// Never fails.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    /// Nothing is held.
    ///
    /// # Errors
    /// Never fails.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
