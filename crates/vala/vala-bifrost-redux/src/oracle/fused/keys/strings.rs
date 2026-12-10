//! Compact cross-file string key storage and exact byte-equality identity for
//! `oracle/fused/` grouped aggregation.
//!
//! Local dictionary codes are never global identities across Vortex files or
//! slices. [`HashedStringKey`] pairs a 64-bit [`LocalByteHasher`] digest with a
//! compact 16-byte [`CompactStringKey`] handle (storing strings `<= 12` bytes
//! inline and longer strings inside a bump [`StringArena`]). Probing always
//! verifies exact byte equality after matching the 64-bit hash so hash
//! collisions never merge distinct values.

use datafusion::common::hash_utils::LocalByteHasher;

/// Fixed 64-bit seed shared across all `oracle/fused/` string hashers.
pub(crate) const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel reserved for SQL `NULL` group keys.
pub(crate) const NULL_KEY_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// Maximum byte length stored inline inside [`CompactStringKey`].
pub(crate) const INLINE_STR_MAX: usize = 12;

/// Contiguous byte bump arena owning out-of-line group key bytes longer than
/// [`INLINE_STR_MAX`].
#[derive(Default, Debug)]
pub(crate) struct StringArena {
    /// Concatenated UTF-8 / binary payload bytes for arena-backed keys.
    buf: Vec<u8>,
}

impl StringArena {
    /// Pre-allocates an arena with capacity for `bytes` payload bytes.
    #[inline]
    #[must_use]
    pub(crate) fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
        }
    }

    /// Appends `bytes` to the arena and returns its starting byte offset.
    ///
    /// # Panics
    ///
    /// Panics if the arena offset exceeds `u64::MAX` (unreachable in memory).
    #[inline]
    pub(crate) fn push(&mut self, bytes: &[u8]) -> u64 {
        let offset = u64::try_from(self.buf.len()).expect("arena length fits in u64");
        self.buf.extend_from_slice(bytes);
        offset
    }

    /// Returns the byte slice at `[offset .. offset + len]`.
    ///
    /// # Panics
    ///
    /// Panics if `offset + len` exceeds the arena bounds (violates internal
    /// [`CompactStringKey`] provenance invariant).
    #[inline]
    #[must_use]
    pub(crate) fn slice(&self, offset: u64, len: u32) -> &[u8] {
        let start = usize::try_from(offset).expect("arena offset fits in usize");
        let end = start
            .checked_add(usize::try_from(len).expect("key len fits in usize"))
            .expect("arena slice end fits in usize");
        &self.buf[start..end]
    }

    /// Estimates heap bytes currently allocated by this arena.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.buf.capacity()
    }
}

/// Compact 16-byte string key handle with inline storage for `<= 12` bytes and
/// [`StringArena`] offset storage for longer strings.
///
/// Layout:
/// - `len <= 12`: `prefix4` stores bytes `0..4` and `payload` stores bytes
///   `4..12` in little-endian order (zero-padded).
/// - `len > 12`: `prefix4` stores the first 4 bytes for O(1) mismatch
///   rejection, and `payload` stores the byte offset into [`StringArena`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompactStringKey {
    /// Exact byte length of the string.
    len: u32,
    /// First 4 bytes of the string (zero-padded when shorter than 4 bytes).
    prefix4: [u8; 4],
    /// Inline tail bytes (`4..12`) when `len <= 12`, or [`StringArena`] offset.
    payload: u64,
}

impl CompactStringKey {
    /// Interns `bytes` inline (when `bytes.len() <= 12`) or into `arena`.
    ///
    /// # Panics
    ///
    /// Panics if `bytes.len()` exceeds `u32::MAX`.
    #[inline]
    pub(crate) fn from_bytes(bytes: &[u8], arena: &mut StringArena) -> Self {
        let len = u32::try_from(bytes.len()).expect("string key length fits in u32");
        let mut prefix4 = [0u8; 4];
        let p_len = bytes.len().min(4);
        prefix4[..p_len].copy_from_slice(&bytes[..p_len]);
        if bytes.len() <= INLINE_STR_MAX {
            let mut tail = [0u8; 8];
            if bytes.len() > 4 {
                tail[..bytes.len() - 4].copy_from_slice(&bytes[4..]);
            }
            Self {
                len,
                prefix4,
                payload: u64::from_le_bytes(tail),
            }
        } else {
            let offset = arena.push(bytes);
            Self {
                len,
                prefix4,
                payload: offset,
            }
        }
    }

    /// Returns the exact byte length of this key.
    #[inline]
    #[must_use]
    pub(crate) const fn len(self) -> usize {
        self.len as usize
    }

    /// Copies inline bytes into `inline_buf` (when `len <= 12`) and returns a
    /// borrowed slice over the exact key bytes.
    #[inline]
    #[must_use]
    pub(crate) fn as_bytes<'a>(
        self,
        arena: &'a StringArena,
        inline_buf: &'a mut [u8; INLINE_STR_MAX],
    ) -> &'a [u8] {
        let len = self.len();
        if len <= INLINE_STR_MAX {
            inline_buf[..4].copy_from_slice(&self.prefix4);
            inline_buf[4..12].copy_from_slice(&self.payload.to_le_bytes());
            &inline_buf[..len]
        } else {
            arena.slice(self.payload, self.len)
        }
    }

    /// Compares this key against raw `bytes` using exact byte equality after
    /// O(1) `(len, prefix4)` fast rejection.
    #[inline]
    #[must_use]
    pub(crate) fn eq_raw_bytes(self, bytes: &[u8], arena: &StringArena) -> bool {
        if self.len() != bytes.len() {
            return false;
        }
        let p_len = bytes.len().min(4);
        if self.prefix4[..p_len] != bytes[..p_len] {
            return false;
        }
        if bytes.len() <= 4 {
            return true;
        }
        if bytes.len() <= INLINE_STR_MAX {
            let tail = self.payload.to_le_bytes();
            tail[..bytes.len() - 4] == bytes[4..]
        } else {
            arena.slice(self.payload, self.len) == bytes
        }
    }

    /// Compares two keys backed by `arena` using exact byte equality after O(1)
    /// `(len, prefix4)` fast rejection.
    #[inline]
    #[must_use]
    pub(crate) fn eq_in_arena(self, other: Self, arena: &StringArena) -> bool {
        if self.len != other.len || self.prefix4 != other.prefix4 {
            return false;
        }
        if self.len() <= INLINE_STR_MAX {
            self.payload == other.payload
        } else {
            self.payload == other.payload
                || arena.slice(self.payload, self.len) == arena.slice(other.payload, other.len)
        }
    }
}

/// 64-bit pre-hashed [`CompactStringKey`] for cross-file value identity.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HashedStringKey {
    /// Cached 64-bit byte digest.
    hash: u64,
    /// Compact inline or arena-backed byte handle.
    key: CompactStringKey,
}

impl HashedStringKey {
    /// Computes the 64-bit [`LocalByteHasher`] digest of `bytes`.
    #[inline]
    #[must_use]
    pub(crate) fn hash_bytes(bytes: &[u8], hasher: &LocalByteHasher) -> u64 {
        hasher.hash_bytes(bytes)
    }

    /// Hashes `bytes` with `hasher` and interns them into `arena`.
    #[inline]
    pub(crate) fn from_bytes(
        bytes: &[u8],
        arena: &mut StringArena,
        hasher: &LocalByteHasher,
    ) -> Self {
        Self::from_bytes_with_hash(bytes, Self::hash_bytes(bytes, hasher), arena)
    }

    /// Interns `bytes` into `arena` using a precomputed 64-bit `hash`.
    #[inline]
    pub(crate) fn from_bytes_with_hash(bytes: &[u8], hash: u64, arena: &mut StringArena) -> Self {
        Self {
            hash,
            key: CompactStringKey::from_bytes(bytes, arena),
        }
    }

    /// Constructs a key with an explicit 64-bit `hash` (for collision testing).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn with_hash(key: CompactStringKey, hash: u64) -> Self {
        Self { hash, key }
    }

    /// Returns the cached 64-bit hash.
    #[inline]
    #[must_use]
    pub(crate) const fn hash(self) -> u64 {
        self.hash
    }

    /// Returns the exact byte length of this string key.
    #[inline]
    #[must_use]
    pub(crate) const fn len(self) -> usize {
        self.key.len()
    }

    /// Returns the exact bytes of this key.
    #[inline]
    #[must_use]
    pub(crate) fn as_bytes<'a>(
        self,
        arena: &'a StringArena,
        inline_buf: &'a mut [u8; INLINE_STR_MAX],
    ) -> &'a [u8] {
        self.key.as_bytes(arena, inline_buf)
    }

    /// Compares this key against raw `bytes` (verifying exact bytes, never
    /// trusting hash equality alone).
    #[inline]
    #[must_use]
    pub(crate) fn eq_raw_bytes(self, bytes: &[u8], arena: &StringArena) -> bool {
        self.key.eq_raw_bytes(bytes, arena)
    }

    /// Compares two keys in `arena` by exact byte equality.
    #[inline]
    #[must_use]
    pub(crate) fn eq_in_arena(self, other: Self, arena: &StringArena) -> bool {
        self.hash == other.hash && self.key.eq_in_arena(other.key, arena)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{CompactStringKey, HashedStringKey, StringArena};

    /// Proves that distinct inline (`<= 12 B`) and arena (`> 12 B`, identical
    /// 4-byte prefix and identical length) string keys with an identical forced
    /// 64-bit hash stay distinct under exact byte comparison.
    #[test]
    fn forced_hash_collision_keeps_distinct_strings_separate() {
        const FORCED_HASH: u64 = 0xfeed_face_cafe_beef;

        let mut arena = StringArena::default();
        let keys = [
            HashedStringKey::with_hash(CompactStringKey::from_bytes(b"a", &mut arena), FORCED_HASH),
            HashedStringKey::with_hash(CompactStringKey::from_bytes(b"b", &mut arena), FORCED_HASH),
            HashedStringKey::with_hash(
                CompactStringKey::from_bytes(b"same_prefix_payload_one", &mut arena),
                FORCED_HASH,
            ),
            HashedStringKey::with_hash(
                CompactStringKey::from_bytes(b"same_prefix_payload_two", &mut arena),
                FORCED_HASH,
            ),
        ];

        let mut stored: Vec<HashedStringKey> = Vec::new();
        let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();
        for key in keys {
            let entry = buckets.entry(key.hash()).or_default();
            let found = entry
                .iter()
                .copied()
                .find(|&slot| stored[slot].eq_in_arena(key, &arena));
            assert!(
                found.is_none(),
                "distinct colliding string must not match an existing slot"
            );
            let slot = stored.len();
            stored.push(key);
            entry.push(slot);
        }

        assert_eq!(stored.len(), 4);
        assert_eq!(buckets[&FORCED_HASH].len(), 4);
        for (expected_slot, key) in keys.into_iter().enumerate() {
            let found = buckets[&key.hash()]
                .iter()
                .copied()
                .find(|&slot| stored[slot].eq_in_arena(key, &arena));
            assert_eq!(found, Some(expected_slot));
        }
    }
}
