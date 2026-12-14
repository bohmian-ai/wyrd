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

/// Fixed 1 MiB slab size allocated by [`StringArena`] when appending
/// out-of-line keys that do not fit in the current tail slab (keys longer than
/// 1 MiB receive a dedicated exact-sized slab).
pub(crate) const STRING_ARENA_SLAB_BYTES: usize = 1024 * 1024;

/// Chunked 1 MiB slab bump arena owning out-of-line group key bytes longer
/// than [`INLINE_STR_MAX`].
///
/// Slabs are never reallocated once created, eliminating whole-arena copies
/// and `2x` contiguous buffer slack on high-cardinality string workloads.
/// Handles returned by [`Self::push`] encode `(chunk_idx << 32) | in_chunk_offset`
/// and remain valid for the lifetime of this [`StringArena`].
#[derive(Default, Debug)]
pub(crate) struct StringArena {
    /// Fixed-address byte slabs storing out-of-line string payloads.
    chunks: Vec<Vec<u8>>,
    /// Cumulative `capacity()` across all slabs in [`Self::chunks`], kept
    /// incrementally so [`Self::allocated_bytes`] is `O(1)`.
    slab_capacity_bytes: usize,
}

impl StringArena {
    /// Pre-allocates an arena for an expected `bytes` of out-of-line payload:
    /// - `bytes == 0`: allocates nothing.
    /// - `0 < bytes <= STRING_ARENA_SLAB_BYTES`: allocates one exact-sized
    ///   initial slab of `bytes` bytes so small partitions avoid a full 1 MiB
    ///   allocation.
    /// - `bytes > STRING_ARENA_SLAB_BYTES`: pre-allocates the chunk pointer
    ///   vector for `ceil(bytes / 1 MiB)` slabs and allocates the first 1 MiB
    ///   slab; subsequent slabs are allocated on demand.
    #[inline]
    #[must_use]
    pub(crate) fn with_capacity(bytes: usize) -> Self {
        if bytes == 0 {
            return Self::default();
        }
        let initial_slab = bytes.min(STRING_ARENA_SLAB_BYTES);
        let expected_chunks = bytes.div_ceil(STRING_ARENA_SLAB_BYTES).max(1);
        let mut chunks = Vec::with_capacity(expected_chunks);
        let first = Vec::with_capacity(initial_slab);
        let slab_capacity_bytes = first.capacity();
        chunks.push(first);
        Self {
            chunks,
            slab_capacity_bytes,
        }
    }

    /// Appends `bytes` to the arena and returns its packed
    /// `(chunk_idx << 32) | in_chunk_offset` locator.
    ///
    /// # Panics
    ///
    /// Panics if the chunk index or in-chunk offset exceeds `u32::MAX`
    /// (unreachable in memory).
    #[inline]
    pub(crate) fn push(&mut self, bytes: &[u8]) -> u64 {
        let need_new_chunk = self
            .chunks
            .last()
            .is_none_or(|c| c.capacity().saturating_sub(c.len()) < bytes.len());
        if need_new_chunk {
            let cap = bytes.len().max(STRING_ARENA_SLAB_BYTES);
            let chunk = Vec::with_capacity(cap);
            self.slab_capacity_bytes = self.slab_capacity_bytes.saturating_add(chunk.capacity());
            self.chunks.push(chunk);
        }
        let chunk_idx = self.chunks.len() - 1;
        let chunk = &mut self.chunks[chunk_idx];
        let in_chunk_offset = chunk.len();
        chunk.extend_from_slice(bytes);
        let chunk_u32 = u32::try_from(chunk_idx).expect("arena chunk index fits in u32");
        let off_u32 = u32::try_from(in_chunk_offset).expect("in-chunk offset fits in u32");
        (u64::from(chunk_u32) << 32) | u64::from(off_u32)
    }

    /// Returns the byte slice addressed by packed `(chunk_idx << 32) | in_chunk_offset`
    /// `locator` and byte length `len`.
    ///
    /// # Panics
    ///
    /// Panics if `chunk_idx` or `in_chunk_offset + len` exceeds slab bounds
    /// (violates internal [`CompactStringKey`] arena-ownership invariant).
    #[inline]
    #[must_use]
    pub(crate) fn slice(&self, locator: u64, len: u32) -> &[u8] {
        let chunk_idx = usize::try_from(locator >> 32).expect("arena chunk index fits in usize");
        let start =
            usize::try_from(locator & u64::from(u32::MAX)).expect("in-chunk offset fits in usize");
        let end = start
            .checked_add(usize::try_from(len).expect("key len fits in usize"))
            .expect("arena slice end fits in usize");
        &self.chunks[chunk_idx][start..end]
    }

    /// Returns the unused capacity remaining in the current tail slab (`0` when
    /// no slab has been allocated yet).
    #[inline]
    #[must_use]
    pub(crate) fn current_chunk_remaining(&self) -> usize {
        self.chunks
            .last()
            .map_or(0, |c| c.capacity().saturating_sub(c.len()))
    }

    /// Computes an exact upper bound on additional heap bytes this arena will
    /// allocate when appending strings with the given byte `lengths` (skipping
    /// inline strings `<= INLINE_STR_MAX`), with zero heap allocations.
    ///
    /// Simulates the Next-Fit slab watermark starting from
    /// [`Self::current_chunk_remaining`]. Because Next-Fit bin packing is
    /// strictly monotonic under subsequence deletion, simulating all candidate
    /// lengths is a mathematical upper bound even when deduplication skips
    /// already-interned keys — accurately covering fragmented mid-sized strings
    /// (e.g. `5 × 540 KiB` requiring 5 slabs) and oversized `> 1 MiB` strings
    /// without `2 * payload` over-reservation.
    #[must_use]
    pub(crate) fn estimate_growth_for_lengths(
        &self,
        lengths: impl IntoIterator<Item = usize>,
    ) -> usize {
        let mut rem = self.current_chunk_remaining();
        let mut new_slabs = 0_usize;
        let mut slab_bytes = 0_usize;
        for len in lengths {
            if len <= INLINE_STR_MAX {
                continue;
            }
            if len > rem {
                let cap = len.max(STRING_ARENA_SLAB_BYTES);
                new_slabs = new_slabs.saturating_add(1);
                slab_bytes = slab_bytes.saturating_add(cap);
                rem = cap.saturating_sub(len);
            } else {
                rem -= len;
            }
        }
        if new_slabs == 0 {
            return 0;
        }
        let next_chunks_len = self.chunks.len().saturating_add(new_slabs);
        let chunk_header_growth = if next_chunks_len > self.chunks.capacity() {
            let next_cap = next_chunks_len
                .next_power_of_two()
                .max(self.chunks.capacity().saturating_mul(2))
                .max(4);
            next_cap
                .saturating_sub(self.chunks.capacity())
                .saturating_mul(size_of::<Vec<u8>>())
        } else {
            0
        };
        slab_bytes.saturating_add(chunk_header_growth)
    }

    /// Computes a tight upper bound on total heap bytes allocated by a fresh
    /// [`StringArena::with_capacity`]`(payload_bytes)` after pushing any
    /// subsequence of strings characterized by `(regular_payload_bytes,
    /// regular_count, max_regular_len, oversized_bytes, oversized_count)`.
    ///
    /// Covers the initial slab, tail slack on regular 1 MiB slabs, exact
    /// oversized slabs (`> 1 MiB`), and `chunks` vector header capacity without
    /// the `2 * payload_bytes` over-reservation of a contiguous doubling buffer.
    #[must_use]
    pub(crate) fn estimate_fresh_slab_bytes(
        regular_payload_bytes: usize,
        regular_count: usize,
        max_regular_len: usize,
        oversized_bytes: usize,
        oversized_count: usize,
    ) -> usize {
        let total_payload = regular_payload_bytes.saturating_add(oversized_bytes);
        if total_payload == 0 {
            return 0;
        }
        if total_payload <= STRING_ARENA_SLAB_BYTES {
            // `with_capacity(total_payload)` allocates one exact-sized slab of
            // `total_payload` bytes; every entry fits with zero additional slabs.
            return total_payload.saturating_add(size_of::<Vec<u8>>());
        }
        // `total_payload > STRING_ARENA_SLAB_BYTES`: initial slab is 1 MiB.
        let regular_slabs = if regular_count == 0 {
            // Initial 1 MiB slab is allocated by `with_capacity(total_payload)`
            // even if all entries are oversized.
            1_usize
        } else {
            // Every full regular slab before the last holds at least
            // `S - max_regular_len + 1` bytes. Also every pair of adjacent
            // regular slabs holds > S bytes, and at most `regular_count` slabs
            // can be opened. Oversized entries can split at most 1 slab each.
            let by_max_len = if max_regular_len < STRING_ARENA_SLAB_BYTES {
                let min_fill = STRING_ARENA_SLAB_BYTES
                    .saturating_sub(max_regular_len)
                    .saturating_add(1);
                1_usize.saturating_add(regular_payload_bytes.saturating_sub(1) / min_fill)
            } else {
                regular_count
            };
            let by_pairs = 1_usize.saturating_add(
                regular_payload_bytes.saturating_mul(2) / STRING_ARENA_SLAB_BYTES.saturating_add(1),
            );
            by_max_len
                .min(by_pairs)
                .saturating_add(oversized_count)
                .min(regular_count.saturating_add(1))
                .max(1)
        };
        let total_chunks = regular_slabs.saturating_add(oversized_count);
        let expected_chunks = total_payload.div_ceil(STRING_ARENA_SLAB_BYTES).max(1);
        let chunks_vec_cap = if total_chunks <= expected_chunks {
            expected_chunks
        } else {
            total_chunks
                .max(expected_chunks.saturating_mul(2))
                .next_power_of_two()
        };
        regular_slabs
            .saturating_mul(STRING_ARENA_SLAB_BYTES)
            .saturating_add(oversized_bytes)
            .saturating_add(chunks_vec_cap.saturating_mul(size_of::<Vec<u8>>()))
    }

    /// Resets the arena for reuse across bounded merge partitions, dropping any
    /// overflow slabs beyond the first slab and clearing the retained first
    /// slab so capacity stays strictly bounded.
    #[inline]
    pub(crate) fn clear_retain_first_slab(&mut self) {
        if self.chunks.len() > 1 {
            self.chunks.truncate(1);
        }
        if let Some(first) = self.chunks.first_mut() {
            first.clear();
            self.slab_capacity_bytes = first.capacity();
        } else {
            self.slab_capacity_bytes = 0;
        }
    }

    /// Ensures the arena has at least `bytes` of initial slab capacity when
    /// currently empty, avoiding mid-merge slab reallocations.
    #[inline]
    pub(crate) fn reserve_empty(&mut self, bytes: usize) {
        debug_assert!(self.chunks.iter().all(Vec::is_empty));
        if bytes == 0 {
            return;
        }
        let target_first = bytes.min(STRING_ARENA_SLAB_BYTES);
        if let Some(first) = self.chunks.first_mut() {
            if first.capacity() < target_first {
                first.reserve_exact(target_first);
                self.slab_capacity_bytes = first.capacity();
            }
        } else {
            let expected_chunks = bytes.div_ceil(STRING_ARENA_SLAB_BYTES).max(1);
            if self.chunks.capacity() < expected_chunks {
                self.chunks.reserve_exact(expected_chunks);
            }
            let first = Vec::with_capacity(target_first);
            self.slab_capacity_bytes = first.capacity();
            self.chunks.push(first);
        }
    }

    /// Returns heap bytes currently allocated by the `chunks` slab-header
    /// vector (excluding the byte slab payloads themselves).
    #[inline]
    #[must_use]
    pub(crate) fn chunks_header_bytes(&self) -> usize {
        self.chunks.capacity().saturating_mul(size_of::<Vec<u8>>())
    }

    /// Returns heap bytes currently allocated by retained byte slabs
    /// (excluding the `chunks` header vector).
    #[inline]
    #[must_use]
    pub(crate) const fn slab_bytes(&self) -> usize {
        self.slab_capacity_bytes
    }

    /// Estimates heap bytes currently allocated by this arena in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.slab_capacity_bytes
            .saturating_add(self.chunks_header_bytes())
    }
}

/// Compact 16-byte zero-copy handle for a dictionary-origin string key
/// referencing a pinned dictionary entry `(dict_slot, code)` in the owning
/// [`crate::oracle::fused::dictionary::countwalk::DictRegistry`].
///
/// Stores `(len, prefix4)` inline for `O(1)` mismatch rejection on hash
/// collisions without touching the pinned dictionary buffer, and resolves exact
/// bytes via `(dict_slot, code)` so dictionary-origin strings are never copied
/// into [`StringArena`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct DictStringKey {
    /// Exact byte length of the dictionary string.
    len: u32,
    /// First 4 bytes of the string (zero-padded when shorter than 4 bytes).
    prefix4: [u8; 4],
    /// Slot index in the owning dictionary registry.
    dict_slot: u32,
    /// Local dictionary code within the registered dictionary slice.
    code: u32,
}

impl DictStringKey {
    /// Constructs a zero-copy dictionary string key from its borrowed `bytes`
    /// and pinned `(dict_slot, code)` locator.
    ///
    /// # Panics
    ///
    /// Panics if `bytes.len()` exceeds `u32::MAX`.
    #[inline]
    #[must_use]
    pub(crate) fn from_bytes_and_loc(bytes: &[u8], dict_slot: u32, code: u32) -> Self {
        let len = u32::try_from(bytes.len()).expect("dictionary string length fits in u32");
        let mut prefix4 = [0u8; 4];
        let p_len = bytes.len().min(4);
        prefix4[..p_len].copy_from_slice(&bytes[..p_len]);
        Self {
            len,
            prefix4,
            dict_slot,
            code,
        }
    }

    /// Returns the exact byte length of this dictionary string key.
    #[inline]
    #[must_use]
    pub(crate) const fn len(self) -> usize {
        self.len as usize
    }

    /// Returns the owning registry `dict_slot`.
    #[inline]
    #[must_use]
    pub(crate) const fn dict_slot(self) -> u32 {
        self.dict_slot
    }

    /// Returns the local dictionary `code`.
    #[inline]
    #[must_use]
    pub(crate) const fn code(self) -> u32 {
        self.code
    }

    /// Returns a copy of this handle rebound to `new_dict_slot` in a target
    /// dictionary registry without copying string bytes.
    #[inline]
    #[must_use]
    pub(crate) const fn with_dict_slot(self, new_dict_slot: u32) -> Self {
        Self {
            dict_slot: new_dict_slot,
            ..self
        }
    }

    /// Compares this dictionary string key against raw `bytes` using `O(1)`
    /// `(len, prefix4)` fast rejection followed by exact byte equality via
    /// `resolve_bytes`.
    #[inline]
    #[must_use]
    pub(crate) fn eq_raw_bytes_with<'a>(
        self,
        bytes: &[u8],
        resolve_bytes: impl FnOnce(u32, u32) -> &'a [u8],
    ) -> bool {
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
        resolve_bytes(self.dict_slot, self.code) == bytes
    }
}

/// Compact 16-byte string key handle with inline storage for `<= 12` bytes and
/// [`StringArena`] packed-locator storage for longer strings.
///
/// Layout:
/// - `len <= 12`: `prefix4` stores bytes `0..4` and `payload` stores bytes
///   `4..12` in little-endian order (zero-padded).
/// - `len > 12`: `prefix4` stores the first 4 bytes for O(1) mismatch
///   rejection, and `payload` stores the packed
///   `(chunk_idx << 32) | in_chunk_offset` locator into its owning [`StringArena`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompactStringKey {
    /// Exact byte length of the string.
    len: u32,
    /// First 4 bytes of the string (zero-padded when shorter than 4 bytes).
    prefix4: [u8; 4],
    /// Inline tail bytes (`4..12`) when `len <= 12`, or packed
    /// `(chunk_idx << 32) | in_chunk_offset` locator into its owning [`StringArena`].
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
    #[cfg(test)]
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

    /// Verifies `estimate_growth_for_lengths` covers impending 1 MiB slabs,
    /// avoids 2x over-reservation on multi-slab payloads, and covers fragmented
    /// mid-sized strings.
    ///
    /// # Panics
    ///
    /// Panics if any growth estimate under-covers actual allocation or
    /// over-reserves multi-slab payloads by >= 2x.
    fn assert_slab_growth_estimates(
        small: &[u8],
        item_len: usize,
        count: usize,
        multi_actual_bytes: usize,
    ) {
        use super::STRING_ARENA_SLAB_BYTES;

        let total_payload = count * item_len;
        let mut growing = StringArena::default();
        let growth_est = growing.estimate_growth_for_lengths([small.len()]);
        assert!(growth_est >= STRING_ARENA_SLAB_BYTES);
        let _ = growing.push(small);
        assert!(
            growth_est >= growing.allocated_bytes(),
            "estimate_growth_for_lengths ({growth_est}) must cover impending 1 MiB slab ({})",
            growing.allocated_bytes()
        );
        let multi_growth_est = StringArena::default()
            .estimate_growth_for_lengths(std::iter::repeat_n(item_len, count));
        assert!(
            multi_growth_est < total_payload.saturating_mul(2),
            "worker growth estimate ({multi_growth_est}) must avoid 2x payload over-reservation ({})",
            total_payload * 2
        );
        assert!(
            multi_growth_est >= multi_actual_bytes,
            "worker growth estimate ({multi_growth_est}) must cover multi-slab actual ({multi_actual_bytes})"
        );

        // Fragmented mid-sized strings: 5 x 540,000 bytes (2.7 MB total) cannot
        // share 1 MiB slabs and require exactly 5 slabs (5 MiB).
        let frag_len = 540_000_usize;
        let frag_count = 5_usize;
        let mut frag_arena = StringArena::default();
        let frag_est =
            frag_arena.estimate_growth_for_lengths(std::iter::repeat_n(frag_len, frag_count));
        let frag_payload = vec![b'f'; frag_len];
        for _ in 0..frag_count {
            let _ = frag_arena.push(&frag_payload);
        }
        assert!(
            frag_est >= frag_arena.allocated_bytes(),
            "fragmented 5x540KB estimate ({frag_est}) must cover actual 5-slab allocation ({})",
            frag_arena.allocated_bytes()
        );
        assert!(
            frag_est >= 5 * STRING_ARENA_SLAB_BYTES,
            "fragmented 5x540KB must budget at least 5 MiB slabs, got {frag_est}"
        );
    }

    /// Proves chunked 1 MiB slab allocation, exact small initial slabs,
    /// oversized (> 1 MiB) slabs, and exact upper-bound slab estimation.
    #[test]
    fn chunked_slab_arena_accounting_covers_small_multi_slab_and_oversized() {
        use super::STRING_ARENA_SLAB_BYTES;

        // 1. Small exact initial slab: 100-byte key fits without a 1 MiB slab.
        let small = vec![b'x'; 100];
        let est_small = StringArena::estimate_fresh_slab_bytes(100, 1, 100, 0, 0);
        let mut arena_small = StringArena::with_capacity(100);
        let loc_small = arena_small.push(&small);
        assert_eq!(arena_small.slice(loc_small, 100), small.as_slice());
        assert!(
            arena_small.allocated_bytes() < STRING_ARENA_SLAB_BYTES,
            "small exact initial slab must not allocate 1 MiB"
        );
        assert!(
            est_small >= arena_small.allocated_bytes(),
            "estimate ({est_small}) must cover small arena ({})",
            arena_small.allocated_bytes()
        );

        // 2. Multi-slab (> 2.5 MiB) of 200-byte URLs: estimate stays near 1x
        //    payload (not 2x) while covering actual allocation.
        let count = 13_500_usize;
        let item_len = 200_usize;
        let total_payload = count * item_len;
        let est_multi =
            StringArena::estimate_fresh_slab_bytes(total_payload, count, item_len, 0, 0);
        assert!(
            est_multi < total_payload.saturating_mul(2),
            "chunked slab estimate ({est_multi}) must eliminate 2x payload over-reservation ({})",
            total_payload * 2
        );
        let mut arena_multi = StringArena::with_capacity(total_payload);
        let mut locs = Vec::with_capacity(count);
        for i in 0..count {
            let payload = format!("https://example.com/path/{i:08}/{}", "a".repeat(166));
            assert_eq!(payload.len(), item_len);
            locs.push((arena_multi.push(payload.as_bytes()), payload));
        }
        assert!(
            est_multi >= arena_multi.allocated_bytes(),
            "multi-slab estimate ({est_multi}) must cover actual ({})",
            arena_multi.allocated_bytes()
        );
        for &(loc, ref expected) in [locs.first(), locs.get(count / 2), locs.last()]
            .into_iter()
            .flatten()
        {
            assert_eq!(
                arena_multi.slice(loc, u32::try_from(item_len).expect("fits")),
                expected.as_bytes()
            );
        }

        // 3. Growth pre-admission via `estimate_growth_for_lengths`.
        assert_slab_growth_estimates(&small, item_len, count, arena_multi.allocated_bytes());

        // 4. Oversized string (> 1 MiB) gets a dedicated slab and is covered.
        let huge_len = STRING_ARENA_SLAB_BYTES + 1234;
        let huge = vec![b'z'; huge_len];
        let est_huge = StringArena::estimate_fresh_slab_bytes(100, 1, 100, huge_len, 1);
        let mut arena_huge = StringArena::with_capacity(100 + huge_len);
        let l1 = arena_huge.push(&small);
        let l2 = arena_huge.push(&huge);
        assert_eq!(arena_huge.slice(l1, 100), small.as_slice());
        assert_eq!(
            arena_huge.slice(l2, u32::try_from(huge_len).expect("fits")),
            huge.as_slice()
        );
        assert!(
            est_huge >= arena_huge.allocated_bytes(),
            "oversized estimate ({est_huge}) must cover actual ({})",
            arena_huge.allocated_bytes()
        );
    }
}
