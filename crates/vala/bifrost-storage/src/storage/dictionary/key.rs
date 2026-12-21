//! Process-seeded dictionary fingerprint identity and complete-image routing
//! hashes.
//!
//! Cached fingerprint tables, fingerprint runs, and every engine that groups,
//! homes, or partitions dictionary keys derive their identity from these
//! primitives, so a cached representation and its consumers always agree on
//! which partition and slot a key belongs to.

use std::sync::OnceLock;

/// Maximum `T1` partition exponent (`11` bits = `2,048` partitions).
///
/// Fingerprint runs bucket on this many route bits so every owner partition
/// reads one contiguous bucket range of each run.
pub const PARTITION_MAX_BITS: u8 = 11;

/// Fibonacci multiplier (`phi * 2^64` rounded to odd) for complete-image
/// key hashing.
const PHI64: u64 = 0x9e37_79b9_7f4a_7c15;

/// Multiplicative inverse of [`PHI64`] modulo `2^64` (Newton's iteration).
#[cfg(any(test, feature = "test-support"))]
pub const PHI64_INV: u64 = {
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
pub const SUB_SPLIT_BITS: u32 = 3;

/// Maximum route bits consumable before leaving at least one home bit (`64 - 1`).
pub const MAX_ROUTE_BITS: u32 = 63;

/// Process-wide 128-bit key pair for SipHash-2-4-128 cross-dictionary
/// fingerprints (`[lo, hi]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FingerprintKeys {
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
    pub fn process() -> Self {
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
    pub fn fingerprint(self, bytes: &[u8]) -> [u64; 2] {
        siphash24_128(self.k0, self.k1, bytes)
    }

    /// Constructs a deterministic [`FingerprintKeys`] from explicit key words
    /// for unit and vector testing without mutating process seed state.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn from_words(k0: u64, k1: u64) -> Self {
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
pub fn fp128_bytes(bytes: &[u8]) -> [u64; 2] {
    FingerprintKeys::process().fingerprint(bytes)
}

/// Complete-image 64-bit hash used for table homing, partition routing, and
/// recursive sub-splits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyHash(u64);

impl KeyHash {
    /// Hashes a single-word key image via upper-bit fold followed by Fibonacci
    /// multiplication.
    #[inline]
    #[must_use]
    pub const fn word(word: u64) -> Self {
        Self((word ^ (word >> WORD_FOLD.0) ^ (word >> WORD_FOLD.1)).wrapping_mul(PHI64))
    }

    /// Computes the exact single-word key preimage whose [`Self::word`] hash is `hash`.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn word_preimage(hash: u64) -> u64 {
        let x = hash.wrapping_mul(PHI64_INV);
        x ^ (x >> WORD_FOLD.0) ^ (x >> WORD_FOLD.1)
    }

    /// Hashes a complete key image word-by-word (fixed words, both 64-bit
    /// fingerprint words, and trailing null/validity flags).
    #[inline]
    #[must_use]
    pub const fn of(words: &[u64]) -> Self {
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
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Returns the raw 64-bit hash word.
    #[inline]
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Extracts the top `pbits` partition index (`0` when `pbits == 0`).
    #[inline]
    #[must_use]
    pub const fn partition(self, pbits: u32) -> u32 {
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
    pub const fn home(self, cap_bits: u32, used_bits: u32) -> usize {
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
    pub const fn sub(self, pbits: u32, depth: u32) -> u64 {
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
pub const fn route_and_full(image: &[u64], route_words: usize) -> (KeyHash, KeyHash) {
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
pub struct KeyHashStream {
    /// Total words promised for this image (`1` uses single-word fold).
    total_words: usize,
    /// Running folded state.
    state: u64,
}

impl KeyHashStream {
    /// Initializes a stream for an image containing exactly `total_words` words.
    #[inline]
    #[must_use]
    pub const fn new(total_words: usize) -> Self {
        Self {
            total_words,
            state: PHI64 ^ (total_words as u64),
        }
    }

    /// Folds the next 64-bit word into the running image hash.
    #[inline]
    pub const fn push(&mut self, word: u64) {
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
    pub const fn finish(self) -> KeyHash {
        if self.total_words == 1 {
            KeyHash::from_bits(self.state)
        } else {
            KeyHash::from_bits(self.state.wrapping_mul(PHI64))
        }
    }
}

#[cfg(test)]
#[path = "key_tests.rs"]
mod tests;
