//! Complete key images, dictionary code representatives, and fingerprinted
//! probe-key comparison over the shared dictionary identity primitives.
//!
//! Eligible dictionary strings compare `(fp_lo, fp_hi)` directly in registers
//! with zero representative decoding, decompression, scratch growth, or heap
//! allocation. Non-fingerprinted fallback byte keys compare exact retained
//! bytes only after routing-hash agreement.

use datafusion::error::{DataFusionError, Result as DataFusionResult};

#[cfg(test)]
use crate::storage::dictionary::key::KeyHash;

/// Writes a single-string key image (`[fp_lo, fp_hi]` or `[fp_lo, fp_hi, flag]`)
/// into `out`, distinguishing SQL `NULL` (`[0, 0, 1]`) from `""` (`[fp(""), 0]`).
///
/// # Errors
///
/// Returns [`DataFusionError::Plan`] if `out.len()` is smaller than the
/// encoded image width.
#[inline]
pub(crate) fn write_str_image(
    fp: [u64; 2],
    is_null: bool,
    nullable: bool,
    out: &mut [u64],
) -> DataFusionResult<()> {
    let need = if nullable { 3 } else { 2 };
    if out.len() < need {
        return Err(DataFusionError::Plan(format!(
            "string image output slice too small: {} < {need}",
            out.len()
        )));
    }
    if is_null {
        out[0] = 0;
        out[1] = 0;
    } else {
        out[0] = fp[0];
        out[1] = fp[1];
    }
    if nullable {
        out[2] = u64::from(is_null);
    }
    Ok(())
}

/// Separate output dictionary representative `(part << 32) | code`.
///
/// Retained independently from the 128-bit fingerprint identity so hash probes
/// never compare or resolve representatives while output emission decodes the
/// retained representative directly.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct CodeRepresentative(u64);

impl CodeRepresentative {
    /// Packs a stable retained source ordinal `part` and dictionary `code`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(part: u32, code: u32) -> Self {
        Self(((part as u64) << 32) | (code as u64))
    }

    /// Reconstructs a [`CodeRepresentative`] from a raw packed `u64` word.
    #[inline]
    #[must_use]
    pub(crate) const fn from_word(word: u64) -> Self {
        Self(word)
    }

    /// Returns the packed 64-bit `(part << 32) | code` word.
    #[inline]
    #[must_use]
    pub(crate) const fn word(self) -> u64 {
        self.0
    }

    /// Extracts the retained dictionary source ordinal `part`.
    #[inline]
    #[must_use]
    pub(crate) const fn part(self) -> u32 {
        let bs = (self.word() >> 32).to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
    }

    /// Extracts the dictionary entry `code` within [`Self::part`].
    #[inline]
    #[must_use]
    pub(crate) const fn code(self) -> u32 {
        let bs = self.word().to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
    }
}

/// Borrowed slice of complete key-image words (stack-allocated for short keys,
/// never heap-allocated per row).
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyImage<'a> {
    /// Image words in declared logical key order followed by optional flags.
    words: &'a [u64],
}

#[cfg(test)]
impl<'a> KeyImage<'a> {
    /// Wraps caller-owned key-image `words`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(words: &'a [u64]) -> Self {
        Self { words }
    }

    /// Returns the underlying key-image word slice.
    #[inline]
    #[must_use]
    pub(crate) const fn words(self) -> &'a [u64] {
        self.words
    }

    /// Computes the complete-image [`KeyHash`] over [`Self::words`].
    #[inline]
    #[must_use]
    pub(crate) const fn hash(self) -> KeyHash {
        KeyHash::of(self.words())
    }
}

/// Byte backing consulted only on non-fingerprinted fallback routing collisions.
#[cfg(test)]
pub(crate) trait FallbackByteSource {
    /// Compares two retained fallback entries by exact bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if resolving either entry fails.
    fn bytes_equal(&mut self, lhs: u32, rhs: u32) -> DataFusionResult<bool>;
}

/// Probe identity distinguishing register-only fingerprinted dictionary keys
/// from non-fingerprinted fallback byte keys.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeKey {
    /// Eligible dictionary string identified solely by `(fp_lo, fp_hi, is_null)`.
    Fingerprinted {
        /// Keyed 128-bit SipHash-2-4-128 fingerprint `[lo, hi]`.
        fp: [u64; 2],
        /// SQL `NULL` flag (`true` forces zeroed payload `[0, 0]`).
        is_null: bool,
    },
    /// Non-fingerprinted byte key comparing exact retained bytes after
    /// routing-hash agreement.
    Fallback {
        /// 64-bit routing hash over the byte payload.
        route_hash: u64,
        /// Stable token inside the owning [`FallbackByteSource`].
        byte_id: u32,
        /// SQL `NULL` flag.
        is_null: bool,
    },
}

#[cfg(test)]
impl ProbeKey {
    /// Returns the routing [`KeyHash`] for this probe key.
    #[inline]
    #[must_use]
    pub(crate) const fn hash(self) -> KeyHash {
        match self {
            Self::Fingerprinted { fp, is_null } => {
                if is_null {
                    KeyImage::new(&[0, 0, 1]).hash()
                } else {
                    KeyImage::new(&[fp[0], fp[1], 0]).hash()
                }
            }
            Self::Fallback {
                route_hash,
                is_null,
                ..
            } => {
                if is_null {
                    KeyImage::new(&[0, 1]).hash()
                } else {
                    KeyImage::new(&[route_hash, 0]).hash()
                }
            }
        }
    }
}

/// Compares two [`ProbeKey`]s for exact identity without decoding, scratch
/// allocation, or representative access for [`ProbeKey::Fingerprinted`] keys.
///
/// # Errors
///
/// Returns [`DataFusionError`] if comparing fallback keys fails during byte
/// resolution, or if a fingerprinted key is compared against a fallback key.
#[cfg(test)]
#[inline]
pub(crate) fn probe_keys_equal(
    lhs: ProbeKey,
    rhs: ProbeKey,
    fallback_source: &mut impl FallbackByteSource,
) -> DataFusionResult<bool> {
    match (lhs, rhs) {
        (
            ProbeKey::Fingerprinted {
                fp: l_fp,
                is_null: l_null,
            },
            ProbeKey::Fingerprinted {
                fp: r_fp,
                is_null: r_null,
            },
        ) => Ok(l_null == r_null && (l_null || (l_fp[0] == r_fp[0] && l_fp[1] == r_fp[1]))),
        (
            ProbeKey::Fallback {
                route_hash: lh,
                byte_id: lid,
                is_null: l_null,
            },
            ProbeKey::Fallback {
                route_hash: rh,
                byte_id: rid,
                is_null: r_null,
            },
        ) => {
            if l_null != r_null {
                return Ok(false);
            }
            if l_null {
                return Ok(true);
            }
            if lh != rh {
                return Ok(false);
            }
            if lid == rid {
                return Ok(true);
            }
            fallback_source.bytes_equal(lid, rid)
        }
        _ => Err(DataFusionError::Plan(
            "cannot compare fingerprinted probe key against fallback key".to_owned(),
        )),
    }
}

#[cfg(test)]
#[path = "key_tests.rs"]
mod tests;
