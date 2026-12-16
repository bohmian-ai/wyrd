//! Process-seeded SipHash-2-4-128 key fingerprinting, complete-image
//! hashing, depth-aware table homing, and separate dictionary representatives.
//!
//! Eligible dictionary strings compare `(fp_lo, fp_hi)` directly in registers
//! with zero representative decoding, decompression, scratch growth, or heap
//! allocation. Non-fingerprinted fallback byte keys compare exact retained
//! bytes only after routing-hash agreement.

use std::sync::OnceLock;

use datafusion::error::{DataFusionError, Result as DataFusionResult};

/// Fibonacci multiplier (`phi * 2^64` rounded to odd) for complete-image
/// key hashing.
const PHI64: u64 = 0x9e37_79b9_7f4a_7c15;

/// Multiplicative inverse of [`PHI64`] modulo `2^64` (Newton's iteration).
#[cfg(test)]
const PHI64_INV: u64 = {
    let mut x = PHI64;
    let mut i = 0;
    while i < 6 {
        x = x.wrapping_mul(2_u64.wrapping_sub(PHI64.wrapping_mul(x)));
        i += 1;
    }
    x
};

/// Per-word right shift applied during multi-word complete-image hash folding.
const IMAGE_FOLD_SHIFT: u32 = 29;

/// Right-shift pair folding a one-word key's upper bits into its lower half.
const WORD_FOLD: (u32, u32) = (43, 44);

/// Number of route bits consumed per 8-way subdivision depth.
pub(crate) const SUB_SPLIT_BITS: u32 = 3;

/// Maximum route bits consumable before leaving at least one home bit (`64 - 1`).
pub(crate) const MAX_ROUTE_BITS: u32 = 63;

/// Process-wide 128-bit key pair for SipHash-2-4-128 cross-dictionary
/// fingerprints (`[lo, hi]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FingerprintKeys {
    /// First 64-bit SipHash key word.
    k0: u64,
    /// Second 64-bit SipHash key word.
    k1: u64,
}

/// Process-scoped SipHash-2-4-128 key pair initialized once from OS entropy.
static PROCESS_FINGERPRINT_KEYS: OnceLock<FingerprintKeys> = OnceLock::new();

impl FingerprintKeys {
    /// Returns the process-wide [`FingerprintKeys`], lazily seeded once from
    /// OS cryptographic randomness.
    #[inline]
    #[must_use]
    pub(crate) fn process() -> Self {
        *PROCESS_FINGERPRINT_KEYS.get_or_init(|| {
            use rand::RngCore as _;
            let mut rng = rand::rngs::OsRng;
            Self {
                k0: rng.next_u64(),
                k1: rng.next_u64(),
            }
        })
    }

    /// Computes the keyed 128-bit SipHash-2-4-128 fingerprint `[lo, hi]` for
    /// `bytes` under this key pair.
    #[inline]
    #[must_use]
    pub(crate) fn fingerprint(self, bytes: &[u8]) -> [u64; 2] {
        siphash24_128(self.k0, self.k1, bytes)
    }

    /// Constructs a deterministic [`FingerprintKeys`] from explicit key words
    /// for unit and vector testing without mutating process seed state.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn from_words(k0: u64, k1: u64) -> Self {
        Self { k0, k1 }
    }
}

/// Single ARX SipRound over state words `v[0..4]`.
#[inline]
fn sip_round(v: &mut [u64; 4]) {
    v[0] = v[0].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(13) ^ v[0];
    v[0] = v[0].rotate_left(32);
    v[2] = v[2].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(16) ^ v[2];
    v[0] = v[0].wrapping_add(v[3]);
    v[3] = v[3].rotate_left(21) ^ v[0];
    v[2] = v[2].wrapping_add(v[1]);
    v[1] = v[1].rotate_left(17) ^ v[2];
    v[2] = v[2].rotate_left(32);
}

/// Standard keyed SipHash-2-4-128 returning `[lo, hi]` as little-endian words.
#[inline]
fn siphash24_128(k0: u64, k1: u64, bytes: &[u8]) -> [u64; 2] {
    let mut v = [
        k0 ^ 0x736f_6d65_7073_6575,
        k1 ^ 0x646f_7261_6e64_6f6d ^ 0xee,
        k0 ^ 0x6c79_6765_6e65_7261,
        k1 ^ 0x7465_6462_7974_6573,
    ];
    let (chunks, tail) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let m = u64::from_le_bytes(chunk);
        v[3] ^= m;
        sip_round(&mut v);
        sip_round(&mut v);
        v[0] ^= m;
    }
    let len_byte = u64::from(u8::try_from(bytes.len() & 0xff).expect("masked to u8"));
    let mut m = len_byte << 56;
    for (i, &b) in tail.iter().enumerate() {
        m |= u64::from(b) << (8 * i);
    }
    v[3] ^= m;
    sip_round(&mut v);
    sip_round(&mut v);
    v[0] ^= m;
    v[2] ^= 0xee;
    for _ in 0..4 {
        sip_round(&mut v);
    }
    let lo = v[0] ^ v[1] ^ v[2] ^ v[3];
    v[1] ^= 0xdd;
    for _ in 0..4 {
        sip_round(&mut v);
    }
    [lo, v[0] ^ v[1] ^ v[2] ^ v[3]]
}

/// Computes the process-seeded 128-bit SipHash-2-4-128 fingerprint `[lo, hi]`
/// for one byte slice.
#[inline]
#[must_use]
pub(crate) fn fp128_bytes(bytes: &[u8]) -> [u64; 2] {
    FingerprintKeys::process().fingerprint(bytes)
}

/// Complete-image 64-bit hash used for table homing, partition routing, and
/// recursive sub-splits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct KeyHash(u64);

impl KeyHash {
    /// Hashes a single-word key image via upper-bit fold followed by Fibonacci
    /// multiplication.
    #[inline]
    #[must_use]
    pub(crate) const fn word(word: u64) -> Self {
        Self((word ^ (word >> WORD_FOLD.0) ^ (word >> WORD_FOLD.1)).wrapping_mul(PHI64))
    }

    /// Computes the exact single-word key preimage whose [`Self::word`] hash is `hash`.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn word_preimage(hash: u64) -> u64 {
        let x = hash.wrapping_mul(PHI64_INV);
        x ^ (x >> WORD_FOLD.0) ^ (x >> WORD_FOLD.1)
    }

    /// Hashes a complete key image word-by-word (fixed words, both 64-bit
    /// fingerprint words, and trailing null/validity flags).
    #[inline]
    #[must_use]
    pub(crate) const fn of(words: &[u64]) -> Self {
        if words.len() == 1 {
            return Self::word(words[0]);
        }
        let mut h = PHI64 ^ (words.len() as u64);
        let mut i = 0;
        while i < words.len() {
            h = (h ^ words[i]).wrapping_mul(PHI64);
            h ^= h >> IMAGE_FOLD_SHIFT;
            i += 1;
        }
        Self(h.wrapping_mul(PHI64))
    }

    /// Reconstructs a [`KeyHash`] from a precomputed 64-bit hash word.
    #[inline]
    #[must_use]
    pub(crate) const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Returns the raw 64-bit hash word.
    #[inline]
    #[must_use]
    pub(crate) const fn bits(self) -> u64 {
        self.0
    }

    /// Extracts the top `pbits` partition index (`0` when `pbits == 0`).
    #[inline]
    #[must_use]
    pub(crate) const fn partition(self, pbits: u32) -> u32 {
        if pbits == 0 {
            return 0;
        }
        let bs = (self.0 >> (64 - pbits)).to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
    }

    /// Computes the home slot inside a `2^cap_bits` table after `used_bits`
    /// top route bits have already been consumed.
    #[inline]
    #[must_use]
    pub(crate) const fn home(self, cap_bits: u32, used_bits: u32) -> usize {
        if cap_bits == 0 || used_bits >= 64 {
            return 0;
        }
        if used_bits == 0 && cap_bits <= 32 {
            return self.partition(cap_bits) as usize;
        }
        let shifted = (self.0 << used_bits) >> (64 - cap_bits);
        usize::from_le_bytes(shifted.to_le_bytes())
    }

    /// Extracts the `3 * depth`-bit sub-split path immediately below `pbits`.
    #[inline]
    #[must_use]
    pub(crate) const fn sub(self, pbits: u32, depth: u32) -> u64 {
        let n = SUB_SPLIT_BITS * depth;
        if n == 0 || pbits >= 64 {
            return 0;
        }
        (self.0 << pbits) >> (64 - n)
    }
}

/// Computes `(route_hash, full_hash)` from one image slice so routing prefixes
/// and full-key homing never diverge.
#[inline]
#[must_use]
pub(crate) const fn route_and_full(image: &[u64], route_words: usize) -> (KeyHash, KeyHash) {
    let full = KeyHash::of(image);
    if route_words >= image.len() {
        return (full, full);
    }
    let (prefix, _) = image.split_at(route_words);
    (KeyHash::of(prefix), full)
}

/// Streaming complete-image [`KeyHash`] folder producing bit-identical output
/// to [`KeyHash::of`] for any image length without heap allocation.
#[derive(Clone, Copy)]
pub(crate) struct KeyHashStream {
    /// Total words promised for this image (`1` uses single-word fold).
    total_words: usize,
    /// Running folded state.
    state: u64,
}

impl KeyHashStream {
    /// Initializes a stream for an image containing exactly `total_words` words.
    #[inline]
    #[must_use]
    pub(crate) const fn new(total_words: usize) -> Self {
        Self {
            total_words,
            state: PHI64 ^ (total_words as u64),
        }
    }

    /// Folds the next 64-bit word into the running image hash.
    #[inline]
    pub(crate) const fn push(&mut self, word: u64) {
        if self.total_words == 1 {
            self.state = KeyHash::word(word).bits();
        } else {
            let mut h = (self.state ^ word).wrapping_mul(PHI64);
            h ^= h >> IMAGE_FOLD_SHIFT;
            self.state = h;
        }
    }

    /// Finalizes the complete-image [`KeyHash`].
    #[inline]
    #[must_use]
    pub(crate) const fn finish(self) -> KeyHash {
        if self.total_words == 1 {
            KeyHash::from_bits(self.state)
        } else {
            KeyHash::from_bits(self.state.wrapping_mul(PHI64))
        }
    }
}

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
