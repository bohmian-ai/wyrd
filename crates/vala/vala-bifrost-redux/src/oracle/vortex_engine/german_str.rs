//! Compact 16-byte German-style string references, bump arenas, and shared
//! zero-copy borrowed dictionary storage.
//!
//! [`GermanStr`] stores SQL `NULL`, inline strings up to 12 bytes, zero-copy
//! references into shared [`VarBinViewArray`] dictionaries, and worker bump
//! arena offsets in a single 16-byte `#[repr(C)]` value. Equality checks
//! reject mismatches on `(len, prefix4)` before touching any out-of-line
//! memory, and identical dictionary or arena references match in O(1).

use std::cmp::Ordering;
use std::sync::{Arc, Mutex};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use vortex::array::ArrayRef as VortexArrayRef;
use vortex::array::arrays::VarBinViewArray;
use vortex::mask::Mask;

/// Fixed seed shared across all workers' [`LocalByteHasher`] instances so
/// identical keys always route to the same partition and sub-bucket.
pub(crate) const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel for SQL `NULL` string keys.
pub(crate) const STR_NULL_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// Maximum byte length stored inline inside [`GermanStr`].
pub(crate) const INLINE_STR_MAX: usize = 12;

/// Sentinel `len` representing SQL `NULL`.
const NULL_LEN: u32 = u32::MAX;

/// High-bit tag in [`GermanStr::payload`] indicating a zero-copy reference into
/// [`SharedBorrowedDicts`].
const DICT_PAYLOAD_TAG: u64 = 1u64 << 63;

/// Bit mask for the 48-bit byte offset stored in arena-backed [`GermanStr`] payloads.
const ARENA_OFFSET_MASK: u64 = (1u64 << 48) - 1;

/// Maximum arena index encodable in the 15-bit arena-id field of [`GermanStr::payload`].
const MAX_ARENA_ID: usize = (1usize << 15) - 1;

/// Maximum dictionary slot index encodable in the 31-bit dict-slot field.
const MAX_DICT_SLOT: usize = (1usize << 31) - 1;

/// Compact 16-byte German-style string handle with inline storage up to 12 bytes
/// and zero-copy borrowed dictionary or arena references for longer strings.
///
/// Layout (`#[repr(C)]`, 16 bytes):
/// - `len == u32::MAX`: SQL `NULL` (`prefix4 = [0; 4]`, `payload = 0`).
/// - `len <= 12`: inline UTF-8/binary bytes (`prefix4` holds bytes `0..4`,
///   `payload` holds bytes `4..12` in little-endian order, zero-padded).
/// - `len > 12` and `payload & DICT_PAYLOAD_TAG != 0`: zero-copy reference into
///   [`SharedBorrowedDicts`] where `dict_slot = ((payload >> 32) & 0x7FFF_FFFF) as u32`
///   and `value_idx = (payload & 0xFFFF_FFFF) as u32`.
/// - `len > 12` and `payload & DICT_PAYLOAD_TAG == 0`: reference into a worker
///   [`StrArena`] where `arena_id = ((payload >> 48) & 0x7FFF) as u16` and
///   `offset = payload & ARENA_OFFSET_MASK`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct GermanStr {
    /// Byte length, or [`NULL_LEN`] for SQL `NULL`.
    len: u32,
    /// First 4 bytes of the string (zero-padded when shorter than 4 bytes).
    prefix4: [u8; 4],
    /// Inline tail bytes (`4..12`), borrowed dict reference, or arena `(id, offset)`.
    payload: u64,
}

impl GermanStr {
    /// Canonical SQL `NULL` sentinel.
    pub(crate) const NULL: Self = Self {
        len: NULL_LEN,
        prefix4: [0; 4],
        payload: 0,
    };

    /// Canonical non-null empty string `""` (inline, zero heap allocation).
    pub(crate) const EMPTY: Self = Self {
        len: 0,
        prefix4: [0; 4],
        payload: 0,
    };

    /// Returns `true` when this value represents SQL `NULL`.
    #[inline]
    pub(crate) const fn is_null(self) -> bool {
        self.len == NULL_LEN
    }

    /// Returns `true` when this value is non-null and has length 0 (`""`).
    #[inline]
    pub(crate) const fn is_empty_non_null(self) -> bool {
        self.len == 0
    }

    /// Returns `true` when this value is stored inline (or is `NULL`).
    #[inline]
    pub(crate) const fn is_inline_or_null(self) -> bool {
        self.len == NULL_LEN || (self.len as usize) <= INLINE_STR_MAX
    }

    /// Returns `true` when this value is a zero-copy borrowed dictionary reference.
    #[inline]
    pub(crate) const fn is_dict_ref(self) -> bool {
        !self.is_inline_or_null() && (self.payload & DICT_PAYLOAD_TAG) != 0
    }

    /// Encodes a string slice `bytes` inline when `bytes.len() <= 12`, or copies
    /// it into `arena` under `arena_id = 0` otherwise.
    ///
    /// # Panics
    ///
    /// Panics if `bytes.len() >= u32::MAX as usize` or `arena` offset exceeds 48 bits.
    #[inline]
    pub(crate) fn from_bytes_in_arena(bytes: &[u8], arena: &mut StrArena) -> Self {
        let len = bytes.len();
        if len <= INLINE_STR_MAX {
            Self::from_inline(bytes)
        } else {
            let offset = arena.push_bytes(bytes);
            Self::from_arena_offset(len, bytes, 0, offset)
        }
    }

    /// Encodes an optional string slice into inline storage or `arena`.
    #[inline]
    pub(crate) fn from_opt_bytes_in_arena(bytes: Option<&[u8]>, arena: &mut StrArena) -> Self {
        match bytes {
            Some(b) => Self::from_bytes_in_arena(b, arena),
            None => Self::NULL,
        }
    }

    /// Encodes a string slice `bytes` inline when `bytes.len() <= 12`, or as a
    /// zero-copy borrowed reference to `(dict_slot, value_idx)` otherwise.
    ///
    /// # Panics
    ///
    /// Panics if `dict_slot > MAX_DICT_SLOT` or `bytes.len() >= u32::MAX as usize`.
    #[inline]
    pub(crate) fn from_dict_entry(bytes: &[u8], dict_slot: u32, value_idx: u32) -> Self {
        let len = bytes.len();
        if len <= INLINE_STR_MAX {
            Self::from_inline(bytes)
        } else {
            assert!(
                (dict_slot as usize) <= MAX_DICT_SLOT,
                "shared dictionary slot exceeds 31-bit GermanStr capacity"
            );
            let len_u32 = u32::try_from(len).expect("string length fits in u32");
            assert!(len_u32 != NULL_LEN, "string length collides with NULL_LEN");
            let prefix4 = [bytes[0], bytes[1], bytes[2], bytes[3]];
            let payload = DICT_PAYLOAD_TAG | ((u64::from(dict_slot)) << 32) | u64::from(value_idx);
            Self {
                len: len_u32,
                prefix4,
                payload,
            }
        }
    }

    /// Encodes a slice of length `<= 12` inline.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `bytes.len() > INLINE_STR_MAX`.
    #[inline]
    pub(crate) fn from_inline(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= INLINE_STR_MAX);
        let mut buf = [0u8; INLINE_STR_MAX];
        buf[..bytes.len()].copy_from_slice(bytes);
        let prefix4 = [buf[0], buf[1], buf[2], buf[3]];
        let payload = u64::from_le_bytes([
            buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
        ]);
        Self {
            len: u32::try_from(bytes.len()).expect("inline string fits in u32"),
            prefix4,
            payload,
        }
    }

    /// Constructs an arena-backed [`GermanStr`] from its byte slice, `arena_id`,
    /// and byte `offset`.
    #[inline]
    fn from_arena_offset(len: usize, bytes: &[u8], arena_id: u16, offset: u64) -> Self {
        let len_u32 = u32::try_from(len).expect("string length fits in u32");
        assert!(len_u32 != NULL_LEN, "string length collides with NULL_LEN");
        assert!(
            offset <= ARENA_OFFSET_MASK,
            "StrArena offset exceeds 48-bit GermanStr capacity"
        );
        assert!(
            (arena_id as usize) <= MAX_ARENA_ID,
            "arena_id exceeds 15-bit GermanStr capacity"
        );
        let prefix4 = [bytes[0], bytes[1], bytes[2], bytes[3]];
        let payload = ((u64::from(arena_id)) << 48) | offset;
        Self {
            len: len_u32,
            prefix4,
            payload,
        }
    }

    /// Tags a Phase 1 local arena reference with its `worker_idx` for Phase 2
    /// multi-arena resolution. Inline, `NULL`, and dictionary references are
    /// returned unchanged.
    ///
    /// # Panics
    ///
    /// Panics if `worker_idx > MAX_ARENA_ID`.
    #[inline]
    pub(crate) const fn with_arena_id(self, worker_idx: u16) -> Self {
        if self.is_inline_or_null() || (self.payload & DICT_PAYLOAD_TAG) != 0 {
            self
        } else {
            assert!(
                (worker_idx as usize) <= MAX_ARENA_ID,
                "worker_idx exceeds 15-bit GermanStr capacity"
            );
            let offset = self.payload & ARENA_OFFSET_MASK;
            Self {
                len: self.len,
                prefix4: self.prefix4,
                payload: ((worker_idx as u64) << 48) | offset,
            }
        }
    }

    /// Copies the inline bytes into a 12-byte stack buffer and returns the
    /// active length. Only valid when `!self.is_null() && self.len <= 12`.
    #[inline]
    pub(crate) fn inline_bytes(self) -> ([u8; INLINE_STR_MAX], usize) {
        debug_assert!(!self.is_null() && (self.len as usize) <= INLINE_STR_MAX);
        let tail = self.payload.to_le_bytes();
        let buf = [
            self.prefix4[0],
            self.prefix4[1],
            self.prefix4[2],
            self.prefix4[3],
            tail[0],
            tail[1],
            tail[2],
            tail[3],
            tail[4],
            tail[5],
            tail[6],
            tail[7],
        ];
        (buf, self.len as usize)
    }

    /// Packs this 16-byte [`GermanStr`] into two `u64` words for storage in
    /// fixed-width accumulator slots.
    #[inline]
    pub(crate) const fn to_u64_pair(self) -> (u64, u64) {
        let p = u32::from_le_bytes(self.prefix4);
        let lo = (self.len as u64) | ((p as u64) << 32);
        (lo, self.payload)
    }

    /// Reconstructs a [`GermanStr`] from the two `u64` words produced by
    /// [`Self::to_u64_pair`].
    #[inline]
    pub(crate) const fn from_u64_pair(lo: u64, hi: u64) -> Self {
        let lo_bytes = lo.to_le_bytes();
        let len = u32::from_le_bytes([lo_bytes[0], lo_bytes[1], lo_bytes[2], lo_bytes[3]]);
        let prefix4 = [lo_bytes[4], lo_bytes[5], lo_bytes[6], lo_bytes[7]];
        Self {
            len,
            prefix4,
            payload: hi,
        }
    }

    /// Extracts `(dict_slot, value_idx)` for a dictionary-backed reference.
    #[inline]
    fn dict_coords(self) -> (usize, usize) {
        let slot = usize::try_from((self.payload >> 32) & 0x7FFF_FFFF)
            .expect("31-bit dict slot fits in usize");
        let idx =
            usize::try_from(self.payload & 0xFFFF_FFFF).expect("32-bit dict idx fits in usize");
        (slot, idx)
    }

    /// Extracts `(arena_id, offset)` for an arena-backed reference.
    #[inline]
    fn arena_coords(self) -> (usize, usize) {
        let arena_id =
            usize::try_from((self.payload >> 48) & 0x7FFF).expect("15-bit arena_id fits in usize");
        let offset =
            usize::try_from(self.payload & ARENA_OFFSET_MASK).expect("arena offset fits in usize");
        (arena_id, offset)
    }
}

/// 16-byte [`GermanStr`] paired with its precomputed 64-bit hash (24 bytes total).
///
/// Used as the [`super::count_distinct::GroupKey`] and [`super::count_distinct::DistinctValue`]
/// for variable-length strings so Phase 2 sub-bucket scatter and Phase 2 hash-table
/// probes never re-read `VarBinViewArray` bytes or re-run `hash_bytes_aesni`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HashedGermanStr {
    /// Compact 16-byte string handle (inline, dict-borrowed, or arena-backed).
    pub(crate) str: GermanStr,
    /// Precomputed 64-bit hash of the string bytes (or null sentinel hash).
    pub(crate) hash: u64,
}

impl HashedGermanStr {
    /// Creates a new [`HashedGermanStr`] from `(str, hash)`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(str: GermanStr, hash: u64) -> Self {
        Self { str, hash }
    }

    /// Tags any Phase 1 local arena reference inside `self.str` with `worker_idx`.
    #[inline]
    #[must_use]
    pub(crate) const fn with_arena_id(self, worker_idx: u16) -> Self {
        Self {
            str: self.str.with_arena_id(worker_idx),
            hash: self.hash,
        }
    }
}

/// Contiguous worker-local bump arena for non-dictionary strings longer than 12 bytes.
#[derive(Default, Debug)]
pub(crate) struct StrArena {
    buf: Vec<u8>,
}

impl StrArena {
    /// Creates an empty [`StrArena`].
    pub(crate) fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Appends `bytes` to the arena and returns its starting byte offset.
    #[inline]
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> u64 {
        let offset = self.buf.len() as u64;
        self.buf.extend_from_slice(bytes);
        offset
    }

    /// Returns the underlying byte slice for resolution.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Returns the number of live bytes copied into this arena.
    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    /// Returns the heap capacity reserved by this arena.
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.buf.capacity()
    }

    /// Consumes this arena and returns its backing byte vector.
    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Returns the zero-copy byte slice at `index` inside a [`VarBinViewArray`]
/// without cloning any `ByteBuffer` handle.
#[inline]
pub(crate) fn varbinview_bytes_at(array: &VarBinViewArray, index: usize) -> &[u8] {
    let view = &array.views()[index];
    if view.is_inlined() {
        view.as_inlined().value()
    } else {
        let view_ref = view.as_view();
        &array.buffer(view_ref.buffer_index as usize).as_slice()[view_ref.as_range()]
    }
}

/// Estimates heap bytes retained by a decoded [`VarBinViewArray`] and its validity mask.
pub(crate) fn varbinview_allocated_bytes(values: &VarBinViewArray, validity: &Mask) -> usize {
    let views_bytes = values.views().len().saturating_mul(16);
    let data_bytes: usize = values
        .data_buffers()
        .iter()
        .map(vortex::array::buffer::BufferHandle::len)
        .sum();
    let mask_bytes = match validity {
        Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
        Mask::Values(v) => v.bit_buffer().len().div_ceil(8),
    };
    views_bytes
        .saturating_add(data_bytes)
        .saturating_add(mask_bytes)
}

/// Mutable Phase 1 registry collecting unique decoded [`VarBinViewArray`]
/// dictionaries behind a single [`MemoryReservation`].
///
/// Registration happens at most once per unique dictionary per file (never per
/// row), assigning a stable `dict_slot: u32` shared across all workers and
/// Phase 2 partitions.
pub(crate) struct SharedBorrowedDictRegistry {
    inner: Mutex<BorrowedDictRegistryState>,
}

/// Interior mutable state of [`SharedBorrowedDictRegistry`].
struct BorrowedDictRegistryState {
    dicts: Vec<(VortexArrayRef, Arc<VarBinViewArray>)>,
    reservation: MemoryReservation,
}

impl SharedBorrowedDictRegistry {
    /// Creates an empty registry charging `pool` under a single shared reservation.
    pub(crate) fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        let reservation = MemoryConsumer::new("VortexAggregateExec[shared_dicts]").register(pool);
        Self {
            inner: Mutex::new(BorrowedDictRegistryState {
                dicts: Vec::new(),
                reservation,
            }),
        }
    }

    /// Registers `(source_values, values)` if absent (by [`VortexArrayRef::ptr_eq`]
    /// on the unwrapped values array) and returns its stable `dict_slot`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving `decoded_bytes`
    /// exceeds the query memory pool, or [`DataFusionError::Execution`] if the
    /// internal mutex is poisoned.
    pub(crate) fn register(
        &self,
        source_values: &VortexArrayRef,
        values: &Arc<VarBinViewArray>,
        decoded_bytes: usize,
    ) -> DataFusionResult<u32> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some(pos) = guard
            .dicts
            .iter()
            .position(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
        {
            return u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            });
        }
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit GermanStr limit".to_owned(),
            ));
        }
        guard.reservation.try_grow(decoded_bytes)?;
        guard
            .dicts
            .push((source_values.clone(), Arc::clone(values)));
        Ok(u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT"))
    }

    /// Returns a cloned snapshot of all currently registered dictionaries.
    ///
    /// Called only on worker dictionary-cache misses (a handful of times per
    /// file, never per row) so workers can resolve borrowed dictionary strings
    /// lock-free during Phase 1.
    pub(crate) fn snapshot(&self) -> Vec<Arc<VarBinViewArray>> {
        self.inner
            .lock()
            .map(|g| g.dicts.iter().map(|(_, v)| Arc::clone(v)).collect())
            .unwrap_or_default()
    }

    /// Freezes this registry into a lock-free [`SharedBorrowedDicts`] handle
    /// that retains the single [`MemoryReservation`] across all Phase 2 partitions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the internal mutex is poisoned.
    pub(crate) fn freeze(self) -> DataFusionResult<Arc<SharedBorrowedDicts>> {
        let state = self.inner.into_inner().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        let dicts = state.dicts.into_iter().map(|(_, v)| v).collect();
        Ok(Arc::new(SharedBorrowedDicts {
            dicts,
            _reservation: state.reservation,
        }))
    }
}

/// Lock-free Phase 2 holder of all zero-copy borrowed [`VarBinViewArray`]
/// dictionaries, backed by a single [`MemoryReservation`].
pub(crate) struct SharedBorrowedDicts {
    dicts: Vec<Arc<VarBinViewArray>>,
    _reservation: MemoryReservation,
}

impl SharedBorrowedDicts {
    /// Returns the slice of borrowed dictionaries indexed by `dict_slot`.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[Arc<VarBinViewArray>] {
        &self.dicts
    }

    /// Returns the number of registered shared dictionaries.
    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.dicts.len()
    }
}

/// Arena backing for [`StrStore`]: either a single worker's live slice (Phase 1,
/// zero allocation) or all workers' frozen arenas (Phase 2).
#[derive(Clone, Copy)]
pub(crate) enum StrArenas<'a> {
    /// Single worker bump arena slice (Phase 1).
    Single(&'a [u8]),
    /// All workers' arenas indexed by `arena_id` (Phase 2).
    Multi(&'a [Vec<u8>]),
}

/// Read-only resolver for [`GermanStr`] values backed by borrowed dictionaries
/// and one or more worker bump arenas.
pub(crate) struct StrStore<'a> {
    dicts: &'a [Arc<VarBinViewArray>],
    arenas: StrArenas<'a>,
}

impl<'a> StrStore<'a> {
    /// Creates a Phase 2 store referencing `dicts` and all workers' `arenas`.
    #[inline]
    pub(crate) const fn new(dicts: &'a [Arc<VarBinViewArray>], arenas: &'a [Vec<u8>]) -> Self {
        Self {
            dicts,
            arenas: StrArenas::Multi(arenas),
        }
    }

    /// Creates a zero-allocation Phase 1 store referencing `dicts` and one worker's `arena`.
    #[inline]
    pub(crate) const fn single(dicts: &'a [Arc<VarBinViewArray>], arena: &'a [u8]) -> Self {
        Self {
            dicts,
            arenas: StrArenas::Single(arena),
        }
    }

    /// Resolves an out-of-line [`GermanStr`] (`len > 12`) to its backing byte slice.
    #[inline]
    pub(crate) fn resolve_out_of_line(&self, s: GermanStr) -> &'a [u8] {
        debug_assert!(!s.is_inline_or_null());
        if s.is_dict_ref() {
            let (slot, idx) = s.dict_coords();
            varbinview_bytes_at(&self.dicts[slot], idx)
        } else {
            let (arena_id, offset) = s.arena_coords();
            let len = s.len as usize;
            match self.arenas {
                StrArenas::Single(buf) => &buf[offset..offset + len],
                StrArenas::Multi(bufs) => &bufs[arena_id][offset..offset + len],
            }
        }
    }

    /// Invokes `f` with the resolved `Option<&[u8]>` of `s` without heap allocation.
    #[inline]
    pub(crate) fn with_bytes<R>(&self, s: GermanStr, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        if s.is_null() {
            f(None)
        } else if (s.len as usize) <= INLINE_STR_MAX {
            let (buf, len) = s.inline_bytes();
            f(Some(&buf[..len]))
        } else {
            f(Some(self.resolve_out_of_line(s)))
        }
    }

    /// Returns `true` when `a` and `b` represent identical SQL string values
    /// (treating `NULL == NULL` for grouping equality).
    #[inline]
    pub(crate) fn eq(&self, a: GermanStr, b: GermanStr) -> bool {
        if a.len != b.len || a.prefix4 != b.prefix4 {
            return false;
        }
        if a.is_inline_or_null() {
            return a.payload == b.payload;
        }
        if a.payload == b.payload {
            return true;
        }
        self.resolve_out_of_line(a) == self.resolve_out_of_line(b)
    }

    /// Compares two non-null [`GermanStr`] values lexicographically, checking
    /// `prefix4` first before touching out-of-line memory.
    #[inline]
    pub(crate) fn cmp_non_null(&self, a: GermanStr, b: GermanStr) -> Ordering {
        debug_assert!(!a.is_null() && !b.is_null());
        let min_prefix = (a.len.min(b.len) as usize).min(4);
        let p_ord = a.prefix4[..min_prefix].cmp(&b.prefix4[..min_prefix]);
        if p_ord != Ordering::Equal {
            return p_ord;
        }
        if a.len <= 4 && b.len <= 4 {
            return a.len.cmp(&b.len);
        }
        if !a.is_inline_or_null() && !b.is_inline_or_null() && a.payload == b.payload {
            return Ordering::Equal;
        }
        self.with_bytes(a, |ab| {
            self.with_bytes(b, |bb| ab.unwrap_or_default().cmp(bb.unwrap_or_default()))
        })
    }

    /// Hashes `s` with `hasher`, returning [`STR_NULL_HASH`] for SQL `NULL`.
    #[inline]
    pub(crate) fn hash_with(&self, s: GermanStr, hasher: &LocalByteHasher) -> u64 {
        self.with_bytes(s, |opt| hash_opt_bytes(hasher, opt))
    }
}

/// Hashes an optional byte slice using `hasher`, returning [`STR_NULL_HASH`] for `None`.
#[inline]
pub(crate) fn hash_opt_bytes(hasher: &LocalByteHasher, bytes: Option<&[u8]>) -> u64 {
    match bytes {
        Some(b) => hasher.hash_bytes(b),
        None => STR_NULL_HASH,
    }
}

/// Mixes a 64-bit integer key hash into a well-distributed 64-bit hash.
#[inline]
pub(crate) const fn mix_u64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x
}

/// Mixes a 128-bit integer key into a well-distributed 64-bit hash.
#[inline]
pub(crate) const fn mix_u128(x: u128) -> u64 {
    let bytes = x.to_le_bytes();
    let lo = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let hi = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    mix_u64(lo ^ mix_u64(hi.wrapping_add(0x9e37_79b9_7f4a_7c15)))
}

/// Maps a 64-bit key hash into the `FlatTagTable` tag/slot hash space.
#[inline]
pub(crate) const fn table_hash(hash: u64) -> u64 {
    hash.rotate_right(16)
}
