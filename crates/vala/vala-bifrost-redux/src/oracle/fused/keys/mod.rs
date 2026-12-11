//! Cross-file group-key identity and hash table for `oracle/fused/` grouped
//! aggregation.
//!
//! [`GroupKeyTable`] maps single-column SQL group keys (strings, binary, or
//! typed scalar outputs of dictionary transforms such as `CAST(val AS INT)` or
//! `OCTET_LENGTH(val)`) to dense group indices `0..len()`. String keys are
//! identified by 64-bit hash plus exact byte equality via [`strings`], never by
//! slice-local dictionary codes.

pub(crate) mod strings;

use std::cmp::Ordering;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BinaryViewBuilder, BooleanArray,
    BooleanBuilder, Date32Array, Date32Builder, Date64Array, Date64Builder, Float32Array,
    Float32Builder, Float64Array, Float64Builder, Int8Array, Int8Builder, Int16Array, Int16Builder,
    Int32Array, Int32Builder, Int64Array, Int64Builder, LargeBinaryArray, LargeBinaryBuilder,
    LargeStringArray, LargeStringBuilder, StringArray, StringBuilder, StringViewArray,
    StringViewBuilder, TimestampMicrosecondArray, TimestampMicrosecondBuilder,
    TimestampMillisecondArray, TimestampMillisecondBuilder, TimestampNanosecondArray,
    TimestampNanosecondBuilder, TimestampSecondArray, TimestampSecondBuilder, UInt8Array,
    UInt8Builder, UInt16Array, UInt16Builder, UInt32Array, UInt32Builder, UInt64Array,
    UInt64Builder,
};
use arrow::datatypes::{DataType, TimeUnit};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

use self::strings::{
    BYTE_HASHER_SEED, CompactStringKey, DictStringKey, HashedStringKey, INLINE_STR_MAX,
    NULL_KEY_HASH, StringArena,
};
use crate::oracle::fused::dictionary::countwalk::DictRegistry;

/// Returns `true` when `dt` is supported as a single-column group key output
/// type in [`GroupKeyTable`].
#[inline]
#[must_use]
pub(crate) const fn is_supported_group_key_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::Utf8View
            | DataType::LargeUtf8
            | DataType::Binary
            | DataType::BinaryView
            | DataType::LargeBinary
            | DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Single-column SQL group key value stored inside [`GroupKeyTable`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum GroupKey {
    /// SQL `NULL`.
    Null,
    /// Compact UTF-8 or binary string key backed by its owning [`StringArena`]
    /// (its canonical 64-bit hash is stored once in [`GroupKeyTable::hashes`]).
    Str(CompactStringKey),
    /// Zero-copy dictionary-origin UTF-8 or binary string key referencing a
    /// pinned [`crate::oracle::fused::dictionary::countwalk::DictValuesSlice`]
    /// inside the owning [`DictRegistry`] without copying into [`StringArena`].
    DictStr(DictStringKey),
    /// Boolean scalar key.
    Bool(bool),
    /// Signed 8-bit integer key.
    Int8(i8),
    /// Signed 16-bit integer key.
    Int16(i16),
    /// Signed 32-bit integer (or `Date32`) key.
    Int32(i32),
    /// Signed 64-bit integer (or `Date64` / `Timestamp`) key.
    Int64(i64),
    /// Unsigned 8-bit integer key.
    UInt8(u8),
    /// Unsigned 16-bit integer key.
    UInt16(u16),
    /// Unsigned 32-bit integer key.
    UInt32(u32),
    /// Unsigned 64-bit integer key.
    UInt64(u64),
    /// Canonicalized IEEE-754 `f32` bit pattern (`-0.0` normalized to `+0.0`,
    /// `NaN` canonicalized to `f32::NAN.to_bits()`).
    Float32(u32),
    /// Canonicalized IEEE-754 `f64` bit pattern (`-0.0` normalized to `+0.0`,
    /// `NaN` canonicalized to `f64::NAN.to_bits()`).
    Float64(u64),
}

// Guard that `GroupKey::DictStr` fits within the existing 24-byte enum layout.
const _: () = assert!(size_of::<GroupKey>() == 24);

impl GroupKey {
    /// Canonicalizes `v` so `-0.0 == +0.0` and all `NaN`s map to one group
    /// (matching DataFusion SQL `GROUP BY` semantics).
    #[inline]
    #[must_use]
    pub(crate) fn canonical_f32_bits(v: f32) -> u32 {
        if v.is_nan() {
            f32::NAN.to_bits()
        } else if v == 0.0 {
            0.0_f32.to_bits()
        } else {
            v.to_bits()
        }
    }

    /// Canonicalizes `v` so `-0.0 == +0.0` and all `NaN`s map to one group
    /// (matching DataFusion SQL `GROUP BY` semantics).
    #[inline]
    #[must_use]
    pub(crate) fn canonical_f64_bits(v: f64) -> u64 {
        if v.is_nan() {
            f64::NAN.to_bits()
        } else if v == 0.0 {
            0.0_f64.to_bits()
        } else {
            v.to_bits()
        }
    }

    /// Computes a 64-bit hash for this key.
    #[inline]
    #[must_use]
    pub(crate) fn hash(
        self,
        arena: &StringArena,
        registry: &DictRegistry,
        hasher: &LocalByteHasher,
    ) -> u64 {
        match self {
            Self::Null => NULL_KEY_HASH,
            Self::Str(s) => {
                let mut inline_buf = [0u8; INLINE_STR_MAX];
                hasher.hash_bytes(s.as_bytes(arena, &mut inline_buf))
            }
            Self::DictStr(d) => hasher.hash_bytes(registry.bytes_of(d.dict_slot(), d.code())),
            Self::Bool(v) => hasher.hash_bytes(&[u8::from(v)]),
            Self::Int8(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::Int16(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::Int32(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::Int64(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::UInt8(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::UInt16(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::UInt32(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::UInt64(v) => hasher.hash_bytes(&v.to_le_bytes()),
            Self::Float32(bits) => hasher.hash_bytes(&bits.to_le_bytes()),
            Self::Float64(bits) => hasher.hash_bytes(&bits.to_le_bytes()),
        }
    }

    /// Returns the exact byte length of a string key ([`Self::Str`] or
    /// [`Self::DictStr`]), or `0` for non-string and `NULL` keys.
    #[inline]
    #[must_use]
    pub(crate) fn str_bytes_len(self, registry: &DictRegistry) -> usize {
        match self {
            Self::Str(s) => s.len(),
            Self::DictStr(d) => registry.bytes_of(d.dict_slot(), d.code()).len(),
            _ => 0,
        }
    }

    /// Borrows the exact byte representation of a string key ([`Self::Str`] or
    /// [`Self::DictStr`]), returning `None` for non-string keys.
    #[inline]
    #[must_use]
    pub(crate) fn str_bytes<'a>(
        self,
        arena: &'a StringArena,
        registry: &'a DictRegistry,
        inline_buf: &'a mut [u8; INLINE_STR_MAX],
    ) -> Option<&'a [u8]> {
        match self {
            Self::Str(s) => Some(s.as_bytes(arena, inline_buf)),
            Self::DictStr(d) => Some(registry.bytes_of(d.dict_slot(), d.code())),
            _ => None,
        }
    }

    /// Compares this key against raw string `bytes` using exact byte equality,
    /// seamlessly supporting both [`Self::Str`] and [`Self::DictStr`].
    #[inline]
    #[must_use]
    pub(crate) fn eq_raw_bytes(
        &self,
        bytes: &[u8],
        arena: &StringArena,
        registry: &DictRegistry,
    ) -> bool {
        match self {
            Self::Str(s) => s.eq_raw_bytes(bytes, arena),
            Self::DictStr(d) => {
                d.eq_raw_bytes_with(bytes, |slot, code| registry.bytes_of(slot, code))
            }
            _ => false,
        }
    }

    /// Returns `true` when `self` and `other` represent the exact same SQL
    /// group key inside `(arena, registry)`.
    #[inline]
    #[must_use]
    pub(crate) fn eq_in_arena(
        self,
        other: Self,
        arena: &StringArena,
        registry: &DictRegistry,
    ) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Str(a), Self::Str(b)) => a.eq_in_arena(b, arena),
            (Self::DictStr(a), Self::DictStr(b)) => {
                (a.dict_slot() == b.dict_slot() && a.code() == b.code())
                    || a.eq_raw_bytes_with(registry.bytes_of(b.dict_slot(), b.code()), |s, c| {
                        registry.bytes_of(s, c)
                    })
            }
            (Self::Str(a), Self::DictStr(b)) => {
                a.eq_raw_bytes(registry.bytes_of(b.dict_slot(), b.code()), arena)
            }
            (Self::DictStr(a), Self::Str(b)) => {
                let mut buf = [0u8; INLINE_STR_MAX];
                a.eq_raw_bytes_with(b.as_bytes(arena, &mut buf), |s, c| registry.bytes_of(s, c))
            }
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int8(a), Self::Int8(b)) => a == b,
            (Self::Int16(a), Self::Int16(b)) => a == b,
            (Self::Int32(a), Self::Int32(b)) => a == b,
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::UInt8(a), Self::UInt8(b)) => a == b,
            (Self::UInt16(a), Self::UInt16(b)) => a == b,
            (Self::UInt32(a), Self::UInt32(b)) | (Self::Float32(a), Self::Float32(b)) => a == b,
            (Self::UInt64(a), Self::UInt64(b)) | (Self::Float64(a), Self::Float64(b)) => a == b,
            _ => false,
        }
    }

    /// Returns the out-of-line [`StringArena`] payload bytes required if this
    /// key is copied into another [`GroupKeyTable`] (`0` for dictionary-origin
    /// [`Self::DictStr`] handles, inline strings `<= 12` bytes, and all
    /// scalar/null keys).
    #[inline]
    #[must_use]
    pub(crate) const fn out_of_line_bytes(self) -> usize {
        match self {
            Self::Str(s) if s.len() > INLINE_STR_MAX => s.len(),
            _ => 0,
        }
    }

    /// Compares `self` (backed by `arena_a`, `registry_a`) against `other`
    /// (backed by `arena_b`, `registry_b`) honoring exact
    /// `(descending, nulls_first)` SQL sort order without heap allocation.
    #[inline]
    #[must_use]
    pub(crate) fn cmp_cross_arena_with_order(
        self,
        a_backing: (&StringArena, &DictRegistry),
        other: Self,
        b_backing: (&StringArena, &DictRegistry),
        descending: bool,
        nulls_first: bool,
    ) -> Ordering {
        let (arena_a, registry_a) = a_backing;
        let (arena_b, registry_b) = b_backing;
        let ord = match (self, other) {
            (Self::Null, Self::Null) => return Ordering::Equal,
            (Self::Null, _) => {
                return if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            (_, Self::Null) => {
                return if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            (Self::Str(_) | Self::DictStr(_), Self::Str(_) | Self::DictStr(_)) => {
                let mut buf_a = [0u8; INLINE_STR_MAX];
                let mut buf_b = [0u8; INLINE_STR_MAX];
                let bytes_a = self
                    .str_bytes(arena_a, registry_a, &mut buf_a)
                    .unwrap_or(&[]);
                let bytes_b = other
                    .str_bytes(arena_b, registry_b, &mut buf_b)
                    .unwrap_or(&[]);
                bytes_a.cmp(bytes_b)
            }
            (Self::Bool(a), Self::Bool(b)) => a.cmp(&b),
            (Self::Int8(a), Self::Int8(b)) => a.cmp(&b),
            (Self::Int16(a), Self::Int16(b)) => a.cmp(&b),
            (Self::Int32(a), Self::Int32(b)) => a.cmp(&b),
            (Self::Int64(a), Self::Int64(b)) => a.cmp(&b),
            (Self::UInt8(a), Self::UInt8(b)) => a.cmp(&b),
            (Self::UInt16(a), Self::UInt16(b)) => a.cmp(&b),
            (Self::UInt32(a), Self::UInt32(b)) => a.cmp(&b),
            (Self::UInt64(a), Self::UInt64(b)) => a.cmp(&b),
            (Self::Float32(a), Self::Float32(b)) => f32::from_bits(a).total_cmp(&f32::from_bits(b)),
            (Self::Float64(a), Self::Float64(b)) => f64::from_bits(a).total_cmp(&f64::from_bits(b)),
            _ => Ordering::Equal,
        };
        if descending { ord.reverse() } else { ord }
    }
}

/// Hash-indexed cross-file group key table assigning dense group IDs
/// `0..self.len()`, backed by a SIMD 1-byte H2 tag table ([`FlatTagTable`]).
pub(crate) struct GroupKeyTable {
    /// SIMD 1-byte H2 tag open-addressing table storing dense group slot
    /// indices `0..self.keys.len()`.
    table: FlatTagTable<u32>,
    /// Dense group keys indexed by group slot.
    keys: Vec<GroupKey>,
    /// Cached 64-bit hashes parallel to [`Self::keys`].
    hashes: Vec<u64>,
    /// Chunked 1 MiB slab arena backing out-of-line string keys (`> 12` bytes)
    /// via packed `(chunk_idx << 32) | in_chunk_offset` locators.
    arena: StringArena,
    /// Deterministic 64-bit byte hasher.
    hasher: LocalByteHasher,
    /// Diagnostic count of fresh hash computations (never incremented on
    /// cached-hash merges).
    #[cfg(test)]
    hash_computations: usize,
}

impl Default for GroupKeyTable {
    fn default() -> Self {
        Self::new()
    }
}

impl GroupKeyTable {
    /// Creates an empty [`GroupKeyTable`].
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            arena: StringArena::default(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            #[cfg(test)]
            hash_computations: 0,
        }
    }

    /// Returns the exact heap byte allocation of a [`FlatTagTable<u32>`] sized
    /// for `expected_groups` distinct entries (`5 * buckets + 16`, `0` when
    /// `expected_groups == 0`), matching `FlatTagTable::with_capacity`'s 75%
    /// load factor (`ceil(expected_groups * 4 / 3)`).
    #[inline]
    #[must_use]
    pub(crate) const fn estimate_table_bytes(expected_groups: usize) -> usize {
        crate::oracle::fused::memory::estimate_flat_tag_table_bytes(expected_groups)
    }

    /// Creates an empty [`GroupKeyTable`] pre-sized for `expected_groups`
    /// distinct keys so merges avoid repeated rehash/reallocation cycles.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_capacity(expected_groups: usize) -> Self {
        Self::with_capacity_and_arena(expected_groups, expected_groups.saturating_mul(16))
    }

    /// Creates an empty [`GroupKeyTable`] pre-sized for `expected_groups`
    /// distinct keys and `arena_bytes` of out-of-line string payload.
    #[must_use]
    pub(crate) fn with_capacity_and_arena(expected_groups: usize, arena_bytes: usize) -> Self {
        if expected_groups == 0 && arena_bytes == 0 {
            return Self::new();
        }
        Self {
            table: FlatTagTable::with_capacity(expected_groups),
            keys: Vec::with_capacity(expected_groups),
            hashes: Vec::with_capacity(expected_groups),
            arena: StringArena::with_capacity(arena_bytes),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            #[cfg(test)]
            hash_computations: 0,
        }
    }

    /// Returns the number of fresh hash computations performed on this table
    /// (used in unit tests to assert zero re-hashing during cross-worker merge).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn hash_computations(&self) -> usize {
        self.hash_computations
    }

    /// Returns the number of distinct groups stored in this table.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns the dense slice of stored group keys.
    #[inline]
    #[must_use]
    pub(crate) fn keys(&self) -> &[GroupKey] {
        &self.keys
    }

    /// Returns the dense slice of cached 64-bit hashes parallel to [`Self::keys`].
    #[inline]
    #[must_use]
    pub(crate) fn hashes(&self) -> &[u64] {
        &self.hashes
    }

    /// Borrows the underlying [`StringArena`].
    #[inline]
    #[must_use]
    pub(crate) fn arena(&self) -> &StringArena {
        &self.arena
    }

    /// Computes the canonical 64-bit hash for raw string `bytes` using this
    /// table's seeded [`LocalByteHasher`].
    #[inline]
    #[must_use]
    pub(crate) fn hash_bytes(&mut self, bytes: &[u8]) -> u64 {
        #[cfg(test)]
        {
            self.hash_computations = self.hash_computations.saturating_add(1);
        }
        HashedStringKey::hash_bytes(bytes, &self.hasher)
    }

    /// Prefetches the [`FlatTagTable`] tag group and slot for `hash` into L1
    /// cache to hide probe latency during software-pipelined loops.
    #[inline]
    pub(crate) fn prefetch(&self, hash: u64) {
        self.table.prefetch(hash);
    }

    /// Clears all stored keys and hash entries while retaining bounded capacity
    /// (`FlatTagTable` slots, `keys`, `hashes`, and at most one [`StringArena`]
    /// slab) for cache-resident reuse across radix merge partitions.
    #[inline]
    pub(crate) fn clear_retain_capacity(&mut self) {
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.arena.clear_retain_first_slab();
    }

    /// Returns the heap bytes currently allocated by the underlying
    /// [`FlatTagTable`].
    #[inline]
    #[must_use]
    pub(crate) fn table_allocated_bytes(&self) -> usize {
        self.table.allocation_size()
    }

    /// Returns the current capacity of [`Self::keys`].
    #[inline]
    #[must_use]
    pub(crate) fn keys_capacity(&self) -> usize {
        self.keys.capacity()
    }

    /// Returns the current capacity of [`Self::hashes`].
    #[inline]
    #[must_use]
    pub(crate) fn hashes_capacity(&self) -> usize {
        self.hashes.capacity()
    }

    /// Ensures this currently empty table has capacity for `expected_groups`
    /// distinct entries and `arena_bytes` of out-of-line payload without
    /// rehashing mid-merge.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if called while `self.len() > 0`.
    pub(crate) fn reserve_for_empty_merge(&mut self, expected_groups: usize, arena_bytes: usize) {
        debug_assert!(self.keys.is_empty());
        if expected_groups > self.table.capacity() {
            // Release the old backing buffer before allocating the larger table
            // so old and new tables never coexist simultaneously.
            self.table = FlatTagTable::new();
            self.table = FlatTagTable::with_capacity(expected_groups);
        }
        if expected_groups > self.keys.capacity() {
            self.keys.reserve_exact(expected_groups);
        }
        if expected_groups > self.hashes.capacity() {
            self.hashes.reserve_exact(expected_groups);
        }
        if arena_bytes > 0 {
            self.arena.reserve_empty(arena_bytes);
        }
    }

    /// Probes or inserts a raw byte string key, returning `(group_id, is_new)`.
    ///
    /// Probes by 64-bit hash and verifies exact byte equality against both
    /// arena-backed [`GroupKey::Str`] and pinned [`GroupKey::DictStr`] keys so
    /// hash collisions never coalesce distinct strings.
    pub(crate) fn intern_bytes(&mut self, bytes: &[u8], registry: &DictRegistry) -> (usize, bool) {
        let hash = self.hash_bytes(bytes);
        self.intern_bytes_with_hash(bytes, hash, registry)
    }

    /// Probes or inserts a raw byte string key using a precomputed 64-bit
    /// `hash`, returning `(group_id, is_new)` in a single probe pass without
    /// re-hashing `bytes`.
    #[inline]
    pub(crate) fn intern_bytes_with_hash(
        &mut self,
        bytes: &[u8],
        hash: u64,
        registry: &DictRegistry,
    ) -> (usize, bool) {
        let next_slot = u32::try_from(self.keys.len()).expect("group slot fits in u32");
        let hashes = &self.hashes;
        let keys = &self.keys;
        let arena = &self.arena;
        let (&mut slot_u32, is_new) = self.table.get_or_insert_with(
            hash,
            |&s| {
                let idx = s as usize;
                hashes[idx] == hash && keys[idx].eq_raw_bytes(bytes, arena, registry)
            },
            |&s| hashes[s as usize],
            || next_slot,
        );
        if is_new {
            let key = GroupKey::Str(CompactStringKey::from_bytes(bytes, &mut self.arena));
            self.keys.push(key);
            self.hashes.push(hash);
        }
        (slot_u32 as usize, is_new)
    }

    /// Probes or inserts a zero-copy dictionary-origin string key using its
    /// precomputed 64-bit `hash` and pinned `(dict_slot, code)` locator in a
    /// single probe pass, allocating **zero** bytes in [`StringArena`].
    ///
    /// Calls `make_dict_slot` lazily ONLY on insertion so hash-table hits never
    /// register or remap a dictionary unnecessarily.
    #[inline]
    pub(crate) fn intern_dict_str_with_hash_lazy(
        &mut self,
        bytes: &[u8],
        hash: u64,
        code: u32,
        registry: &DictRegistry,
        make_dict_slot: impl FnOnce() -> u32,
    ) -> (usize, bool) {
        let next_slot = u32::try_from(self.keys.len()).expect("group slot fits in u32");
        let hashes = &self.hashes;
        let keys = &self.keys;
        let arena = &self.arena;
        let (&mut slot_u32, is_new) = self.table.get_or_insert_with(
            hash,
            |&s| {
                let idx = s as usize;
                hashes[idx] == hash && keys[idx].eq_raw_bytes(bytes, arena, registry)
            },
            |&s| hashes[s as usize],
            || next_slot,
        );
        if is_new {
            let dict_slot = make_dict_slot();
            self.keys
                .push(GroupKey::DictStr(DictStringKey::from_bytes_and_loc(
                    bytes, dict_slot, code,
                )));
            self.hashes.push(hash);
        }
        (slot_u32 as usize, is_new)
    }

    /// Probes or inserts SQL `NULL`, returning `(group_id, is_new)`.
    pub(crate) fn intern_null(&mut self, registry: &DictRegistry) -> (usize, bool) {
        self.intern_scalar_with_hash(GroupKey::Null, NULL_KEY_HASH, registry)
    }

    /// Probes or inserts a non-string scalar [`GroupKey`] (or `GroupKey::Null`),
    /// returning `(group_id, is_new)`.
    pub(crate) fn intern_scalar(
        &mut self,
        key: GroupKey,
        registry: &DictRegistry,
    ) -> (usize, bool) {
        #[cfg(test)]
        {
            self.hash_computations = self.hash_computations.saturating_add(1);
        }
        let hash = key.hash(&self.arena, registry, &self.hasher);
        self.intern_scalar_with_hash(key, hash, registry)
    }

    /// Probes or inserts a non-string scalar [`GroupKey`] using a precomputed
    /// 64-bit `hash`, returning `(group_id, is_new)` in a single probe pass
    /// without re-hashing.
    #[inline]
    pub(crate) fn intern_scalar_with_hash(
        &mut self,
        key: GroupKey,
        hash: u64,
        registry: &DictRegistry,
    ) -> (usize, bool) {
        let next_slot = u32::try_from(self.keys.len()).expect("group slot fits in u32");
        let hashes = &self.hashes;
        let keys = &self.keys;
        let arena = &self.arena;
        let (&mut slot_u32, is_new) = self.table.get_or_insert_with(
            hash,
            |&s| {
                let idx = s as usize;
                hashes[idx] == hash && keys[idx].eq_in_arena(key, arena, registry)
            },
            |&s| hashes[s as usize],
            || next_slot,
        );
        if is_new {
            self.keys.push(key);
            self.hashes.push(hash);
        }
        (slot_u32 as usize, is_new)
    }

    /// Interns a key from another [`GroupKeyTable`] reusing its cached 64-bit
    /// `hash`.
    ///
    /// - [`GroupKey::DictStr`] keys remain zero-copy [`GroupKey::DictStr`]
    ///   handles bound to `dst_registry` via `remap_dict_slot` (allocating
    ///   **zero** bytes in `self.arena`).
    /// - [`GroupKey::Str`] keys copy out-of-line bytes into `self.arena` only
    ///   on first insertion.
    /// - Scalar / `NULL` keys reuse `hash` directly.
    ///
    /// # Panics
    ///
    /// Panics if the destination table's group count exceeds `u32::MAX`
    /// (unreachable in memory).
    #[inline]
    pub(crate) fn intern_from_other(
        &mut self,
        key: GroupKey,
        hash: u64,
        other_arena: &StringArena,
        other_registry: &DictRegistry,
        dst_registry: &mut DictRegistry,
        remap_dict_slot: impl FnOnce(u32, &mut DictRegistry) -> u32,
    ) -> (usize, bool) {
        match key {
            GroupKey::DictStr(d) => {
                let bytes = other_registry.bytes_of(d.dict_slot(), d.code());
                let next_slot = u32::try_from(self.keys.len()).expect("group slot fits in u32");
                let hashes = &self.hashes;
                let keys = &self.keys;
                let arena = &self.arena;
                let (&mut slot_u32, is_new) = self.table.get_or_insert_with(
                    hash,
                    |&s| {
                        let idx = s as usize;
                        hashes[idx] == hash && keys[idx].eq_raw_bytes(bytes, arena, dst_registry)
                    },
                    |&s| hashes[s as usize],
                    || next_slot,
                );
                if is_new {
                    let new_slot = remap_dict_slot(d.dict_slot(), dst_registry);
                    self.keys
                        .push(GroupKey::DictStr(d.with_dict_slot(new_slot)));
                    self.hashes.push(hash);
                }
                (slot_u32 as usize, is_new)
            }
            GroupKey::Str(s) => {
                let mut inline_buf = [0u8; INLINE_STR_MAX];
                let bytes = s.as_bytes(other_arena, &mut inline_buf);
                if s.len() <= INLINE_STR_MAX {
                    let next_slot = u32::try_from(self.keys.len()).expect("group slot fits in u32");
                    let hashes = &self.hashes;
                    let keys = &self.keys;
                    let arena = &self.arena;
                    let (&mut slot_u32, is_new) = self.table.get_or_insert_with(
                        hash,
                        |&slot| {
                            let idx = slot as usize;
                            hashes[idx] == hash
                                && keys[idx].eq_raw_bytes(bytes, arena, dst_registry)
                        },
                        |&slot| hashes[slot as usize],
                        || next_slot,
                    );
                    if is_new {
                        self.keys.push(GroupKey::Str(s));
                        self.hashes.push(hash);
                    }
                    (slot_u32 as usize, is_new)
                } else {
                    self.intern_bytes_with_hash(bytes, hash, dst_registry)
                }
            }
            scalar => self.intern_scalar_with_hash(scalar, hash, dst_registry),
        }
    }

    /// Interns the value at `row` of Arrow `array`, returning `(group_id, is_new)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::NotImplemented`] if `array.data_type()` is
    /// not supported by [`is_supported_group_key_type`].
    pub(crate) fn intern_arrow_value(
        &mut self,
        array: &dyn Array,
        row: usize,
        registry: &DictRegistry,
    ) -> DataFusionResult<(usize, bool)> {
        if array.is_null(row) {
            return Ok(self.intern_null(registry));
        }
        match array.data_type() {
            DataType::Utf8 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| DataFusionError::Internal("expected StringArray".to_owned()))?;
                Ok(self.intern_bytes(arr.value(row).as_bytes(), registry))
            }
            DataType::Utf8View => {
                let arr = array
                    .as_any()
                    .downcast_ref::<StringViewArray>()
                    .ok_or_else(|| {
                        DataFusionError::Internal("expected StringViewArray".to_owned())
                    })?;
                Ok(self.intern_bytes(arr.value(row).as_bytes(), registry))
            }
            DataType::LargeUtf8 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<LargeStringArray>()
                    .ok_or_else(|| {
                        DataFusionError::Internal("expected LargeStringArray".to_owned())
                    })?;
                Ok(self.intern_bytes(arr.value(row).as_bytes(), registry))
            }
            DataType::Binary => {
                let arr = array
                    .as_any()
                    .downcast_ref::<BinaryArray>()
                    .ok_or_else(|| DataFusionError::Internal("expected BinaryArray".to_owned()))?;
                Ok(self.intern_bytes(arr.value(row), registry))
            }
            DataType::BinaryView => {
                let arr = array
                    .as_any()
                    .downcast_ref::<BinaryViewArray>()
                    .ok_or_else(|| {
                        DataFusionError::Internal("expected BinaryViewArray".to_owned())
                    })?;
                Ok(self.intern_bytes(arr.value(row), registry))
            }
            DataType::LargeBinary => {
                let arr = array
                    .as_any()
                    .downcast_ref::<LargeBinaryArray>()
                    .ok_or_else(|| {
                        DataFusionError::Internal("expected LargeBinaryArray".to_owned())
                    })?;
                Ok(self.intern_bytes(arr.value(row), registry))
            }
            DataType::Boolean => {
                let arr = array
                    .as_any()
                    .downcast_ref::<BooleanArray>()
                    .ok_or_else(|| DataFusionError::Internal("expected BooleanArray".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::Bool(arr.value(row)), registry))
            }
            DataType::Int8 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Int8Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Int8Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::Int8(arr.value(row)), registry))
            }
            DataType::Int16 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Int16Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Int16Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::Int16(arr.value(row)), registry))
            }
            DataType::Int32 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Int32Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Int32Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::Int32(arr.value(row)), registry))
            }
            DataType::Int64 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Int64Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::Int64(arr.value(row)), registry))
            }
            DataType::UInt8 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<UInt8Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected UInt8Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::UInt8(arr.value(row)), registry))
            }
            DataType::UInt16 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<UInt16Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected UInt16Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::UInt16(arr.value(row)), registry))
            }
            DataType::UInt32 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<UInt32Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected UInt32Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::UInt32(arr.value(row)), registry))
            }
            DataType::UInt64 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<UInt64Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected UInt64Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::UInt64(arr.value(row)), registry))
            }
            DataType::Float32 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Float32Array".to_owned()))?;
                Ok(self.intern_scalar(
                    GroupKey::Float32(GroupKey::canonical_f32_bits(arr.value(row))),
                    registry,
                ))
            }
            DataType::Float64 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Float64Array".to_owned()))?;
                Ok(self.intern_scalar(
                    GroupKey::Float64(GroupKey::canonical_f64_bits(arr.value(row))),
                    registry,
                ))
            }
            DataType::Date32 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Date32Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Date32Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::Int32(arr.value(row)), registry))
            }
            DataType::Date64 => {
                let arr = array
                    .as_any()
                    .downcast_ref::<Date64Array>()
                    .ok_or_else(|| DataFusionError::Internal("expected Date64Array".to_owned()))?;
                Ok(self.intern_scalar(GroupKey::Int64(arr.value(row)), registry))
            }
            DataType::Timestamp(unit, _) => {
                let v = match unit {
                    TimeUnit::Second => array
                        .as_any()
                        .downcast_ref::<TimestampSecondArray>()
                        .ok_or_else(|| {
                            DataFusionError::Internal("expected TimestampSecondArray".to_owned())
                        })?
                        .value(row),
                    TimeUnit::Millisecond => array
                        .as_any()
                        .downcast_ref::<TimestampMillisecondArray>()
                        .ok_or_else(|| {
                            DataFusionError::Internal(
                                "expected TimestampMillisecondArray".to_owned(),
                            )
                        })?
                        .value(row),
                    TimeUnit::Microsecond => array
                        .as_any()
                        .downcast_ref::<TimestampMicrosecondArray>()
                        .ok_or_else(|| {
                            DataFusionError::Internal(
                                "expected TimestampMicrosecondArray".to_owned(),
                            )
                        })?
                        .value(row),
                    TimeUnit::Nanosecond => array
                        .as_any()
                        .downcast_ref::<TimestampNanosecondArray>()
                        .ok_or_else(|| {
                            DataFusionError::Internal(
                                "expected TimestampNanosecondArray".to_owned(),
                            )
                        })?
                        .value(row),
                };
                Ok(self.intern_scalar(GroupKey::Int64(v), registry))
            }
            other => Err(DataFusionError::NotImplemented(format!(
                "unsupported fused group key type: {other:?}"
            ))),
        }
    }

    /// Emits only the group keys at `selected_indices` (in the order given) as
    /// one Arrow [`ArrayRef`] matching `data_type`, avoiding materialization of
    /// non-winning groups (e.g. under a pushed count Top-K bound).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a stored UTF-8 key is invalid
    /// UTF-8, or [`DataFusionError::NotImplemented`] for an unsupported type.
    #[cfg(test)]
    pub(crate) fn emit_arrow_column_selected(
        &self,
        data_type: &DataType,
        selected_indices: &[usize],
        registry: &DictRegistry,
    ) -> DataFusionResult<ArrayRef> {
        Self::emit_arrow_column_from_pairs(
            data_type,
            selected_indices
                .iter()
                .map(|&idx| (&self.keys[idx], &self.arena, registry)),
        )
    }

    /// Emits an iterator of `(GroupKey, StringArena, DictRegistry)` triples as
    /// one Arrow [`ArrayRef`] matching `data_type`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if a stored UTF-8 key is invalid
    /// UTF-8 or does not match `data_type`, or
    /// [`DataFusionError::NotImplemented`] for an unsupported type.
    pub(crate) fn emit_arrow_column_from_pairs<'a, I>(
        data_type: &DataType,
        items: I,
    ) -> DataFusionResult<ArrayRef>
    where
        I: ExactSizeIterator<Item = (&'a GroupKey, &'a StringArena, &'a DictRegistry)>,
    {
        let len = items.len();
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        match data_type {
            DataType::Utf8 => {
                let mut builder = StringBuilder::with_capacity(len, len.saturating_mul(8));
                for (key, arena, registry) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Str(_) | GroupKey::DictStr(_) => {
                            let bytes = key
                                .str_bytes(arena, registry, &mut inline_buf)
                                .unwrap_or(&[]);
                            let text = std::str::from_utf8(bytes).map_err(|e| {
                                DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                            })?;
                            builder.append_value(text);
                        }
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Utf8 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Utf8View => {
                let mut builder = StringViewBuilder::with_capacity(len);
                for (key, arena, registry) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Str(_) | GroupKey::DictStr(_) => {
                            let bytes = key
                                .str_bytes(arena, registry, &mut inline_buf)
                                .unwrap_or(&[]);
                            let text = std::str::from_utf8(bytes).map_err(|e| {
                                DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                            })?;
                            builder.append_value(text);
                        }
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Utf8View group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::LargeUtf8 => {
                let mut builder = LargeStringBuilder::with_capacity(len, len.saturating_mul(8));
                for (key, arena, registry) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Str(_) | GroupKey::DictStr(_) => {
                            let bytes = key
                                .str_bytes(arena, registry, &mut inline_buf)
                                .unwrap_or(&[]);
                            let text = std::str::from_utf8(bytes).map_err(|e| {
                                DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                            })?;
                            builder.append_value(text);
                        }
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting LargeUtf8 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Binary => {
                let mut builder = BinaryBuilder::with_capacity(len, len.saturating_mul(8));
                for (key, arena, registry) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Str(_) | GroupKey::DictStr(_) => {
                            let bytes = key
                                .str_bytes(arena, registry, &mut inline_buf)
                                .unwrap_or(&[]);
                            builder.append_value(bytes);
                        }
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Binary group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::BinaryView => {
                let mut builder = BinaryViewBuilder::with_capacity(len);
                for (key, arena, registry) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Str(_) | GroupKey::DictStr(_) => {
                            let bytes = key
                                .str_bytes(arena, registry, &mut inline_buf)
                                .unwrap_or(&[]);
                            builder.append_value(bytes);
                        }
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting BinaryView group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::LargeBinary => {
                let mut builder = LargeBinaryBuilder::with_capacity(len, len.saturating_mul(8));
                for (key, arena, registry) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Str(_) | GroupKey::DictStr(_) => {
                            let bytes = key
                                .str_bytes(arena, registry, &mut inline_buf)
                                .unwrap_or(&[]);
                            builder.append_value(bytes);
                        }
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting LargeBinary group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Boolean => {
                let mut builder = BooleanBuilder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Bool(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Boolean group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Int8 => {
                let mut builder = Int8Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Int8(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Int8 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Int16 => {
                let mut builder = Int16Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Int16(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Int16 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Int32 => {
                let mut builder = Int32Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Int32(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Int32 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Int64 => {
                let mut builder = Int64Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Int64(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Int64 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::UInt8 => {
                let mut builder = UInt8Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::UInt8(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting UInt8 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::UInt16 => {
                let mut builder = UInt16Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::UInt16(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting UInt16 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::UInt32 => {
                let mut builder = UInt32Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::UInt32(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting UInt32 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::UInt64 => {
                let mut builder = UInt64Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::UInt64(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting UInt64 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Float32 => {
                let mut builder = Float32Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Float32(bits) => builder.append_value(f32::from_bits(*bits)),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Float32 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Float64 => {
                let mut builder = Float64Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Float64(bits) => builder.append_value(f64::from_bits(*bits)),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Float64 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Date32 => {
                let mut builder = Date32Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Int32(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Date32 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Date64 => {
                let mut builder = Date64Builder::with_capacity(len);
                for (key, _, _) in items {
                    match key {
                        GroupKey::Null => builder.append_null(),
                        GroupKey::Int64(v) => builder.append_value(*v),
                        _ => {
                            return Err(DataFusionError::Internal(
                                "type mismatch emitting Date64 group key".to_owned(),
                            ));
                        }
                    }
                }
                Ok(Arc::new(builder.finish()))
            }
            DataType::Timestamp(unit, tz) => match unit {
                TimeUnit::Second => {
                    let mut builder = TimestampSecondBuilder::with_capacity(len);
                    for (key, _, _) in items {
                        match key {
                            GroupKey::Null => builder.append_null(),
                            GroupKey::Int64(v) => builder.append_value(*v),
                            _ => {
                                return Err(DataFusionError::Internal(
                                    "type mismatch emitting TimestampSecond group key".to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(Arc::new(builder.finish().with_timezone_opt(tz.clone())))
                }
                TimeUnit::Millisecond => {
                    let mut builder = TimestampMillisecondBuilder::with_capacity(len);
                    for (key, _, _) in items {
                        match key {
                            GroupKey::Null => builder.append_null(),
                            GroupKey::Int64(v) => builder.append_value(*v),
                            _ => {
                                return Err(DataFusionError::Internal(
                                    "type mismatch emitting TimestampMillisecond group key"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(Arc::new(builder.finish().with_timezone_opt(tz.clone())))
                }
                TimeUnit::Microsecond => {
                    let mut builder = TimestampMicrosecondBuilder::with_capacity(len);
                    for (key, _, _) in items {
                        match key {
                            GroupKey::Null => builder.append_null(),
                            GroupKey::Int64(v) => builder.append_value(*v),
                            _ => {
                                return Err(DataFusionError::Internal(
                                    "type mismatch emitting TimestampMicrosecond group key"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(Arc::new(builder.finish().with_timezone_opt(tz.clone())))
                }
                TimeUnit::Nanosecond => {
                    let mut builder = TimestampNanosecondBuilder::with_capacity(len);
                    for (key, _, _) in items {
                        match key {
                            GroupKey::Null => builder.append_null(),
                            GroupKey::Int64(v) => builder.append_value(*v),
                            _ => {
                                return Err(DataFusionError::Internal(
                                    "type mismatch emitting TimestampNanosecond group key"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(Arc::new(builder.finish().with_timezone_opt(tz.clone())))
                }
            },
            other => Err(DataFusionError::NotImplemented(format!(
                "unsupported fused group key output type: {other:?}"
            ))),
        }
    }

    /// Returns heap bytes currently allocated by this table's metadata vectors
    /// (`keys`, `hashes`, `table`), excluding out-of-line [`StringArena`]
    /// slabs.
    #[inline]
    #[must_use]
    pub(crate) fn table_meta_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<GroupKey>())
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.table.allocation_size())
    }

    /// Computes a conservative upper bound on additional metadata heap bytes
    /// (`keys`, `hashes`, `table`) when inserting up to `additional_groups`
    /// new distinct keys, excluding existing [`StringArena`] payload bytes.
    #[must_use]
    pub(crate) fn worst_case_meta_growth_bytes(&self, additional_groups: usize) -> usize {
        if additional_groups == 0 {
            return 0;
        }
        let new_len = self.keys.len().saturating_add(additional_groups);
        let keys_growth = if new_len > self.keys.capacity() {
            let next_cap = new_len
                .next_power_of_two()
                .max(self.keys.capacity().saturating_mul(2))
                .max(4);
            next_cap
                .saturating_sub(self.keys.capacity())
                .saturating_mul(size_of::<GroupKey>())
        } else {
            0
        };
        let hashes_growth = if new_len > self.hashes.capacity() {
            let next_cap = new_len
                .next_power_of_two()
                .max(self.hashes.capacity().saturating_mul(2))
                .max(4);
            next_cap
                .saturating_sub(self.hashes.capacity())
                .saturating_mul(size_of::<u64>())
        } else {
            0
        };
        let table_growth = if new_len > self.table.capacity() {
            // During FlatTagTable::grow, both old and new tables briefly
            // coexist before the old allocation is dropped.
            let target_bytes = Self::estimate_table_bytes(new_len);
            target_bytes.max(self.table.allocation_size().saturating_mul(2))
        } else {
            0
        };
        keys_growth
            .saturating_add(hashes_growth)
            .saturating_add(table_growth)
    }

    /// Estimates heap bytes currently allocated by this group key table.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.table_meta_bytes()
            .saturating_add(self.arena.allocated_bytes())
    }
}

#[cfg(test)]
mod tests {
    use arrow::array::{Array as _, StringArray};
    use arrow::datatypes::DataType;

    use super::{DictRegistry, GroupKey, GroupKeyTable};

    #[test]
    fn cached_hash_merge_performs_zero_rehashes_and_emits_selected_indices() {
        let src_reg = DictRegistry::default();
        let mut dst_reg = DictRegistry::default();
        let mut src = GroupKeyTable::new();
        let long_a = b"https://example.com/very/long/url/path/alpha";
        let long_b = b"https://example.com/very/long/url/path/beta";
        let _ = src.intern_bytes(b"short", &src_reg);
        let _ = src.intern_bytes(long_a, &src_reg);
        let _ = src.intern_bytes(long_b, &src_reg);
        let _ = src.intern_null(&src_reg);
        assert_eq!(src.len(), 4);

        let mut dst = GroupKeyTable::with_capacity(4);
        let hashes_before = dst.hash_computations();
        for (&key, &hash) in src.keys().iter().zip(src.hashes().iter()) {
            let (_slot, is_new) =
                dst.intern_from_other(key, hash, src.arena(), &src_reg, &mut dst_reg, |s, _| s);
            assert!(is_new);
        }
        // Re-merging identical keys also performs zero hash computations.
        for (&key, &hash) in src.keys().iter().zip(src.hashes().iter()) {
            let (_slot, is_new) =
                dst.intern_from_other(key, hash, src.arena(), &src_reg, &mut dst_reg, |s, _| s);
            assert!(!is_new);
        }
        assert_eq!(
            dst.hash_computations(),
            hashes_before,
            "intern_from_other must reuse cached hashes with zero re-hashing"
        );
        assert_eq!(dst.len(), 4);
        assert_eq!(dst.hashes(), src.hashes());

        // Selected emission materializes ONLY requested indices in exact order.
        let selected = dst
            .emit_arrow_column_selected(&DataType::Utf8, &[2, 0], &dst_reg)
            .expect("emit selected");
        let arr = selected
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("StringArray");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr.value(0), "https://example.com/very/long/url/path/beta");
        assert_eq!(arr.value(1), "short");

        // Verify scalar cached-hash merge too.
        let mut scalar_src = GroupKeyTable::new();
        let _ = scalar_src.intern_scalar(GroupKey::Int64(42), &src_reg);
        let _ = scalar_src.intern_scalar(GroupKey::Int64(99), &src_reg);
        let mut scalar_dst = GroupKeyTable::new();
        for (&key, &hash) in scalar_src.keys().iter().zip(scalar_src.hashes().iter()) {
            let _ = scalar_dst.intern_from_other(
                key,
                hash,
                scalar_src.arena(),
                &src_reg,
                &mut dst_reg,
                |s, _| s,
            );
        }
        assert_eq!(scalar_dst.hash_computations(), 0);
        assert_eq!(scalar_dst.len(), 2);
    }

    /// Proves that growing `GroupKeyTable` across multiple rehashes never
    /// leaves duplicate occupied buckets and that `worst_case_meta_growth_bytes`
    /// covers metadata growth without double-charging existing arena payload.
    #[test]
    fn rehash_never_inserts_duplicate_buckets_and_meta_growth_excludes_arena() {
        let reg = DictRegistry::default();
        let mut table = GroupKeyTable::new();
        for i in 0..1_000_usize {
            let before_meta = table.table_meta_bytes();
            let est_meta_growth = table.worst_case_meta_growth_bytes(1);
            let s = format!("https://example.com/rehash/key/{i:06}");
            let (slot, is_new) = table.intern_bytes(s.as_bytes(), &reg);
            assert!(is_new);
            assert_eq!(slot, i);
            let after_meta = table.table_meta_bytes();
            assert!(
                before_meta.saturating_add(est_meta_growth) >= after_meta,
                "meta growth estimate ({est_meta_growth}) must cover meta jump ({before_meta} -> {after_meta}) at i={i}"
            );
            assert_eq!(
                table.table.len(),
                table.len(),
                "rehash at i={i} must not leave duplicate occupied buckets"
            );
        }
        // `table_meta_bytes()` must strictly exclude the 1 MiB arena slab.
        assert!(table.allocated_bytes() > table.table_meta_bytes());
    }

    /// Verifies that [`GroupKeyTable::estimate_table_bytes`] matches
    /// [`FlatTagTable::allocation_size`] byte-for-byte across empty, boundary,
    /// and large capacities.
    #[test]
    fn estimate_table_bytes_matches_flat_tag_table_allocation_size_exactly() {
        use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

        for n in [0_usize, 1, 12, 13, 16, 1_000, 100_000] {
            let estimated = GroupKeyTable::estimate_table_bytes(n);
            let actual = FlatTagTable::<u32>::with_capacity(n).allocation_size();
            assert_eq!(
                estimated, actual,
                "estimate_table_bytes({n}) must equal FlatTagTable::<u32>::with_capacity({n}).allocation_size()"
            );
        }
    }
}
