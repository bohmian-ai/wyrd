//! Fixed string-key hash seeds, `NULL` sentinels, and the integer mixer every
//! dictionary representation and consumer shares.
//!
//! Cached dictionary hash tables are built once in storage and probed by
//! every execution worker, so the seed and sentinels live beside the cached
//! representation: a key hashed at preparation and a key hashed at probe
//! always land on the same partition and sub-bucket.

/// Fixed seed shared by every `LocalByteHasher` that hashes string keys, so
/// identical keys always route to the same partition and sub-bucket.
pub const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel for SQL `NULL` string keys (also used as the low
/// 64 bits of the keyed `Fp128` SQL `NULL` sentinel).
pub const STR_NULL_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// Fixed high 64 bits of the keyed `Fp128` SQL `NULL` sentinel.
pub const STR_NULL_FP_HI: u64 = 0x1319_8a2e_0370_7344;

/// Mixes a 64-bit integer key hash into a well-distributed 64-bit hash.
#[inline]
#[must_use]
pub const fn mix_u64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x
}
