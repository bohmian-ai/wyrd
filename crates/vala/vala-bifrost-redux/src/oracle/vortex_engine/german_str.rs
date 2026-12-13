//! Compact 16-byte German-style string references, bump arenas, and shared
//! zero-copy borrowed dictionary storage.
//!
//! [`GermanStr`] stores SQL `NULL`, inline strings up to 12 bytes, zero-copy
//! references into shared [`VarBinViewArray`] dictionaries, and worker bump
//! arena offsets in a single 16-byte `#[repr(C)]` value. Equality checks
//! reject mismatches on `(len, prefix4)` before touching any out-of-line
//! memory, and identical dictionary or arena references match in O(1).

use std::cmp::Ordering;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx};
use vortex::buffer::{Buffer, ByteBuffer};
use vortex::dtype::PType;
use vortex::encodings::fastlanes::{BitPacked, BitPackedArrayExt as _, BitWidthsView};
use vortex::mask::Mask;
use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

use crate::resources::MetadataReservation;
use crate::storage::{CachedDecodedVarBinView, DecodedOnPairCache};

/// Fixed seed shared across all workers' [`LocalByteHasher`] instances so
/// identical keys always route to the same partition and sub-bucket.
pub(crate) const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel for SQL `NULL` string keys (also used as the low
/// 64 bits of the keyed `Fp128` SQL `NULL` sentinel).
pub(crate) const STR_NULL_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// Fixed high 64 bits of the keyed `Fp128` SQL `NULL` sentinel.
pub(crate) const STR_NULL_FP_HI: u64 = 0x1319_8a2e_0370_7344;

/// Maximum byte length stored inline inside [`GermanStr`].
pub(crate) const INLINE_STR_MAX: usize = 12;

/// Sentinel `len` representing SQL `NULL`.
const NULL_LEN: u32 = u32::MAX;

/// High-bit tag in [`GermanStr::len`] indicating a compressed `OnPair` token
/// dictionary reference (never inlined, always paired with [`DICT_PAYLOAD_TAG`]).
const COMPRESSED_LEN_TAG: u32 = 1u32 << 31;

/// Second-highest bit tag in [`GermanStr::len`] indicating an arena-backed
/// composite key record containing packed fixed fields, a string null-validity
/// mask, and packed [`DictHandle`] entries.
///
/// Layout of [`GermanStr::len`] when [`COMPOSITE_LEN_TAG`] is set:
/// - Bit 31: `0` (distinct from [`COMPRESSED_LEN_TAG`] and [`NULL_LEN`]).
/// - Bit 30: `1` (`COMPOSITE_LEN_TAG`).
/// - Bits 16..24: number of string handle slots (`1..=64`).
/// - Bits 14..16: fixed-width header class (`0` = 0 B, `1` = 8 B, `2` = 16 B).
/// - Bits 0..14: total arena record byte length (`<= 536`).
const COMPOSITE_LEN_TAG: u32 = 1u32 << 30;

/// Combined top two bits (`0xC000_0000`) in [`GermanStr::len`] indicating a
/// keyed 128-bit `Fp128` dictionary-backed reference (`exact: true`):
/// - Bits 31..30: `11` (`FP128_LEN_TAG`), strictly disjoint from normal strings
///   (`00`), composite key records (`01`), compressed `OnPair` refs (`10`), and
///   [`NULL_LEN`] (`0xFFFF_FFFF`).
/// - Bits 0..30: 30-bit `dict_slot` (`<= MAX_FP128_DICT_SLOT`), or
///   `FP128_NULL_LEN` (`0xFFFF_FFFE`) for SQL `NULL`.
/// - `prefix4`: 32-bit dictionary `code` in little-endian order.
/// - `payload`: full 64-bit `fp_hi` of the keyed 128-bit fingerprint.
const FP128_LEN_TAG: u32 = COMPRESSED_LEN_TAG | COMPOSITE_LEN_TAG;

/// Mask for the 30-bit dictionary slot stored inside an `Fp128` [`GermanStr::len`].
const FP128_SLOT_MASK: u32 = !FP128_LEN_TAG;

/// Maximum dictionary slot encodable in an `Fp128` [`GermanStr`] (`0x3FFF_FFFD`),
/// reserving `0x3FFF_FFFE` for [`FP128_NULL_LEN`] and `0x3FFF_FFFF` for [`NULL_LEN`].
const MAX_FP128_DICT_SLOT: u32 = FP128_SLOT_MASK - 2;

/// Sentinel `len` representing SQL `NULL` in keyed `Fp128` mode (`0xFFFF_FFFE`).
const FP128_NULL_LEN: u32 = FP128_LEN_TAG | (FP128_SLOT_MASK - 1);

/// Bit mask for the arena record byte length inside a composite [`GermanStr::len`].
const COMPOSITE_RECORD_LEN_MASK: u32 = 0x3FFF;

/// Maximum string length encodable in non-composite [`GermanStr::len`] (30 bits).
const MAX_STR_LEN: u32 = COMPOSITE_LEN_TAG - 1;

/// Private packed dictionary representative `(dict_slot << 32) | code`.
///
/// Identifies retained storage inside [`SharedBorrowedDictRegistry`] /
/// [`SharedBorrowedDicts`]. Never defines cross-dictionary equality: equal
/// semantic strings in different slots or constants carry distinct handles and
/// must compare via semantic hashes plus exact byte comparison. SQL `NULL`
/// validity is always tracked separately from [`DictHandle`] (distinct from
/// empty string `""` and code `0`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DictHandle(u64);

impl DictHandle {
    /// Zero placeholder handle used for `NULL` slots and stack initialization.
    pub(crate) const ZERO: Self = Self(0);

    /// Packs a query-stable `dict_slot` and 32-bit dictionary `code`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(dict_slot: u32, code: u32) -> Self {
        Self(((dict_slot as u64) << 32) | (code as u64))
    }

    /// Returns the query-stable 32-bit dictionary slot index.
    #[inline]
    #[must_use]
    pub(crate) const fn slot(self) -> u32 {
        (self.0 >> 32) as u32
    }

    /// Returns the 32-bit entry code within [`Self::slot`].
    #[inline]
    #[must_use]
    pub(crate) const fn code(self) -> u32 {
        let bs = self.0.to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
    }

    /// Serializes this handle to little-endian bytes for composite key records.
    #[inline]
    #[must_use]
    pub(crate) const fn to_le_bytes(self) -> [u8; 8] {
        self.0.to_le_bytes()
    }

    /// Deserializes a handle from little-endian composite key record bytes.
    #[inline]
    #[must_use]
    pub(crate) const fn from_le_bytes(bytes: [u8; 8]) -> Self {
        Self(u64::from_le_bytes(bytes))
    }
}

/// High-bit tag in [`GermanStr::payload`] indicating a zero-copy reference into
/// [`SharedBorrowedDicts`].
const DICT_PAYLOAD_TAG: u64 = 1u64 << 63;

/// Bit mask for the 48-bit byte offset stored in arena-backed [`GermanStr`] payloads.
const ARENA_OFFSET_MASK: u64 = (1u64 << 48) - 1;

/// Maximum arena index encodable in the 15-bit arena-id field of [`GermanStr::payload`].
const MAX_ARENA_ID: usize = (1usize << 15) - 1;

/// Maximum dictionary slot index encodable in the 31-bit dict-slot field.
const MAX_DICT_SLOT: usize = (1usize << 31) - 1;

/// Compact 2-byte per-token delimiter classification for [`CompressedOnPairDict`].
///
/// Bit 15 records whether the token contains `b'\n'`; bits `0..15` store either
/// the exact byte offset of the first `b'/'` (`0..0x7FFE`), a fallback sentinel
/// (`0x7FFE`) for tokens whose first `b'/'` lies at offset `>= 0x7FFE`, or
/// `0x7FFF` when the token contains no `b'/'`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TokenDelimMeta(u16);

impl TokenDelimMeta {
    /// High bit indicating that this token contains `b'\n'`.
    const HAS_NEWLINE_BIT: u16 = 1u16 << 15;
    /// Low 15 bits storing the first `b'/'` offset or a sentinel.
    const SLASH_OFFSET_MASK: u16 = 0x7FFF;
    /// Sentinel indicating that this token contains no `b'/'`.
    const NO_SLASH: u16 = 0x7FFF;
    /// Sentinel indicating that this token contains `b'/'` at offset `>= 0x7FFE`.
    const LONG_SLASH_FALLBACK: u16 = 0x7FFE;

    /// Classifies a single dictionary token's byte slice once.
    #[inline]
    #[must_use]
    pub(crate) fn from_token_bytes(bytes: &[u8]) -> Self {
        let mut bits = match bytes.iter().position(|&b| b == b'/') {
            None => Self::NO_SLASH,
            Some(pos) if pos < usize::from(Self::LONG_SLASH_FALLBACK) => {
                u16::try_from(pos).expect("bounded slash offset fits in u16")
            }
            Some(_) => Self::LONG_SLASH_FALLBACK,
        };
        if bytes.contains(&b'\n') {
            bits |= Self::HAS_NEWLINE_BIT;
        }
        Self(bits)
    }

    /// Returns `true` when this token contains at least one `b'\n'` byte.
    #[inline]
    #[must_use]
    pub(crate) const fn has_newline(self) -> bool {
        (self.0 & Self::HAS_NEWLINE_BIT) != 0
    }

    /// Returns `true` when this token contains at least one `b'/'` byte.
    #[inline]
    #[must_use]
    pub(crate) const fn has_slash(self) -> bool {
        (self.0 & Self::SLASH_OFFSET_MASK) != Self::NO_SLASH
    }

    /// Returns the byte offset of the first `b'/'` within `token_bytes`, or
    /// `None` when this token contains no `b'/'`.
    #[inline]
    #[must_use]
    pub(crate) fn first_slash_offset(self, token_bytes: &[u8]) -> Option<usize> {
        let raw = self.0 & Self::SLASH_OFFSET_MASK;
        if raw == Self::NO_SLASH {
            None
        } else if raw == Self::LONG_SLASH_FALLBACK {
            token_bytes.iter().position(|&b| b == b'/')
        } else {
            Some(usize::from(raw))
        }
    }
}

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

    /// Canonical SQL `NULL` sentinel in keyed 128-bit `Fp128` mode.
    pub(crate) const FP128_NULL: Self = Self {
        len: FP128_NULL_LEN,
        prefix4: [0; 4],
        payload: STR_NULL_FP_HI,
    };

    /// Canonical non-null empty string `""` (inline, zero heap allocation).
    pub(crate) const EMPTY: Self = Self {
        len: 0,
        prefix4: [0; 4],
        payload: 0,
    };

    /// Constructs a keyed 128-bit `Fp128` dictionary-backed [`GermanStr`]
    /// carrying `(dict_slot, code)` provenance for lazy output resolution and
    /// full 64-bit `fp_hi` for zero-dereference exact equality.
    ///
    /// # Panics
    ///
    /// Panics if `dict_slot > MAX_FP128_DICT_SLOT`.
    #[inline]
    #[must_use]
    pub(crate) fn from_fp128_dict_entry(dict_slot: u32, code: u32, fp_hi: u64) -> Self {
        assert!(
            dict_slot <= MAX_FP128_DICT_SLOT,
            "shared dictionary slot exceeds 30-bit Fp128 GermanStr capacity"
        );
        Self {
            len: FP128_LEN_TAG | dict_slot,
            prefix4: code.to_le_bytes(),
            payload: fp_hi,
        }
    }

    /// Returns `true` when this value carries a keyed 128-bit `Fp128`
    /// dictionary reference or [`Self::FP128_NULL`].
    #[inline]
    #[must_use]
    pub(crate) const fn is_fp128(self) -> bool {
        (self.len & FP128_LEN_TAG) == FP128_LEN_TAG && self.len != NULL_LEN
    }

    /// Returns `true` when this value is [`Self::FP128_NULL`].
    #[inline]
    #[must_use]
    pub(crate) const fn is_fp128_null(self) -> bool {
        self.len == FP128_NULL_LEN
    }

    /// Returns the high 64 bits (`fp_hi`) of a keyed `Fp128` [`GermanStr`].
    #[inline]
    #[must_use]
    pub(crate) const fn fp128_hi(self) -> u64 {
        debug_assert!(self.is_fp128());
        self.payload
    }

    /// Extracts `(dict_slot, code)` provenance from a non-null `Fp128` [`GermanStr`].
    #[inline]
    #[must_use]
    pub(crate) fn fp128_coords(self) -> (usize, usize) {
        debug_assert!(self.is_fp128() && !self.is_fp128_null());
        let slot = (self.len & FP128_SLOT_MASK) as usize;
        let code = u32::from_le_bytes(self.prefix4) as usize;
        (slot, code)
    }

    /// Returns `true` when this value represents SQL `NULL`.
    #[inline]
    pub(crate) const fn is_null(self) -> bool {
        self.len == NULL_LEN || self.len == FP128_NULL_LEN
    }

    /// Returns `true` when this value is non-null and has length 0 (`""`).
    #[inline]
    pub(crate) const fn is_empty_non_null(self) -> bool {
        self.len == 0
    }

    /// Returns `true` when this value is stored inline (plain UTF-8/binary OR
    /// inline compressed `OnPair` tokens of length `<= 12`) or is `NULL`.
    #[inline]
    pub(crate) const fn is_inline_or_null(self) -> bool {
        self.is_null()
            || (!self.is_fp128() && ((self.len & !COMPRESSED_LEN_TAG) as usize) <= INLINE_STR_MAX)
    }

    /// Returns `true` when this value is a zero-copy borrowed dictionary reference.
    #[inline]
    pub(crate) const fn is_dict_ref(self) -> bool {
        !self.is_fp128() && !self.is_inline_or_null() && (self.payload & DICT_PAYLOAD_TAG) != 0
    }

    /// Returns `true` when this value references compressed `OnPair` tokens
    /// (either inline `<= 12` bytes or out-of-line in a [`BorrowedDict::Compressed`]).
    #[inline]
    pub(crate) const fn is_compressed_ref(self) -> bool {
        !self.is_null() && !self.is_fp128() && (self.len & COMPRESSED_LEN_TAG) != 0
    }

    /// Returns `true` when this value stores compressed `OnPair` tokens inline
    /// (`1..=12` bytes) inside `(prefix4, payload)`.
    #[inline]
    pub(crate) const fn is_compressed_inline(self) -> bool {
        self.is_compressed_ref() && ((self.len & !COMPRESSED_LEN_TAG) as usize) <= INLINE_STR_MAX
    }

    /// Returns `true` when this value is an arena-backed composite key record
    /// holding packed fixed fields, a string null-validity mask, and packed
    /// [`DictHandle`] entries.
    #[inline]
    pub(crate) const fn is_composite_key(self) -> bool {
        self.len != NULL_LEN
            && (self.len & COMPRESSED_LEN_TAG) == 0
            && (self.len & COMPOSITE_LEN_TAG) != 0
    }

    /// Extracts `(fixed_bytes, num_strs, record_bytes)` from a composite key
    /// [`GermanStr`].
    #[inline]
    pub(crate) const fn composite_meta(self) -> (usize, usize, usize) {
        debug_assert!(self.is_composite_key());
        let record_bytes = (self.len & COMPOSITE_RECORD_LEN_MASK) as usize;
        let fixed_class = ((self.len >> 14) & 0x3) as usize;
        let fixed_bytes = match fixed_class {
            0 => 0,
            1 => 8,
            2 => 16,
            _ => unreachable!(),
        };
        let num_strs = ((self.len >> 16) & 0xFF) as usize;
        (fixed_bytes, num_strs, record_bytes)
    }

    /// Encodes a composite key record into `arena` under `arena_id = 0` with
    /// semantic 4-byte `prefix4` fingerprint (never derived from dictionary
    /// slot/code numbers).
    ///
    /// # Panics
    ///
    /// Panics if `fixed_class > 2`, `num_strs == 0 || num_strs > 64`,
    /// `record_bytes.len() > COMPOSITE_RECORD_LEN_MASK`, or `arena` offset
    /// exceeds 48 bits.
    #[inline]
    pub(crate) fn from_composite_bytes_in_arena(
        record_bytes: &[u8],
        fixed_class: u8,
        num_strs: u8,
        prefix4: [u8; 4],
        arena: &mut StrArena,
    ) -> Self {
        debug_assert!(fixed_class <= 2);
        debug_assert!((1..=64).contains(&num_strs));
        let rec_len = u32::try_from(record_bytes.len()).expect("composite record len fits in u32");
        assert!(
            rec_len <= COMPOSITE_RECORD_LEN_MASK,
            "composite record length exceeds 14-bit GermanStr capacity"
        );
        let offset = arena.push_bytes(record_bytes);
        assert!(
            offset <= ARENA_OFFSET_MASK,
            "StrArena offset exceeds 48-bit GermanStr capacity"
        );
        let len = COMPOSITE_LEN_TAG
            | (u32::from(num_strs) << 16)
            | (u32::from(fixed_class) << 14)
            | rec_len;
        Self {
            len,
            prefix4,
            payload: offset,
        }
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
            assert!(
                len_u32 <= MAX_STR_LEN,
                "string length exceeds 30-bit GermanStr capacity"
            );
            let prefix4 = [bytes[0], bytes[1], bytes[2], bytes[3]];
            let payload = DICT_PAYLOAD_TAG | ((u64::from(dict_slot)) << 32) | u64::from(value_idx);
            Self {
                len: len_u32,
                prefix4,
                payload,
            }
        }
    }

    /// Encodes a compressed `OnPair` token byte slice tagged with [`COMPRESSED_LEN_TAG`]:
    /// - Empty token sequences (`token_bytes.is_empty()`) return [`Self::EMPTY`].
    /// - Short token sequences (`1..=12` bytes) are stored **inline** inside
    ///   `(prefix4, payload)` so `StrStore::eq` is a 2-instruction register compare
    ///   with zero DRAM dereference.
    /// - Longer token sequences (`> 12` bytes) are stored as a zero-copy borrowed
    ///   dictionary reference `(dict_slot, value_idx)`.
    ///
    /// # Panics
    ///
    /// Panics if `dict_slot > MAX_DICT_SLOT` or `token_bytes.len() >= 2^31`.
    #[inline]
    pub(crate) fn from_compressed_dict_entry(
        token_bytes: &[u8],
        dict_slot: u32,
        value_idx: u32,
    ) -> Self {
        let len = token_bytes.len();
        if len == 0 {
            return Self::EMPTY;
        }
        if len <= INLINE_STR_MAX {
            let mut buf = [0u8; INLINE_STR_MAX];
            buf[..len].copy_from_slice(token_bytes);
            let prefix4 = [buf[0], buf[1], buf[2], buf[3]];
            let payload = u64::from_le_bytes([
                buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
            ]);
            let len_u32 = u32::try_from(len).expect("inline compressed length fits in u32");
            return Self {
                len: len_u32 | COMPRESSED_LEN_TAG,
                prefix4,
                payload,
            };
        }
        assert!(
            (dict_slot as usize) <= MAX_DICT_SLOT,
            "shared dictionary slot exceeds 31-bit GermanStr capacity"
        );
        let len_u32 = u32::try_from(len).expect("compressed token length fits in u32");
        assert!(
            len_u32 <= MAX_STR_LEN,
            "compressed token length exceeds 30-bit GermanStr capacity"
        );
        let prefix4 = [
            token_bytes[0],
            token_bytes[1],
            token_bytes[2],
            token_bytes[3],
        ];
        let payload = DICT_PAYLOAD_TAG | ((u64::from(dict_slot)) << 32) | u64::from(value_idx);
        Self {
            len: len_u32 | COMPRESSED_LEN_TAG,
            prefix4,
            payload,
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
        assert!(
            len_u32 <= MAX_STR_LEN,
            "string length exceeds 30-bit GermanStr capacity"
        );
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
        if self.is_fp128() || self.is_inline_or_null() || (self.payload & DICT_PAYLOAD_TAG) != 0 {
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
    /// active length. Valid for both plain inline and inline compressed `OnPair`
    /// handles (`!self.is_null() && (self.len & !COMPRESSED_LEN_TAG) <= 12`).
    #[inline]
    pub(crate) fn inline_bytes(self) -> ([u8; INLINE_STR_MAX], usize) {
        let byte_len = (self.len & !COMPRESSED_LEN_TAG) as usize;
        debug_assert!(!self.is_null() && byte_len <= INLINE_STR_MAX);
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
        (buf, byte_len)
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
    pub(crate) fn dict_coords(self) -> (usize, usize) {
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
/// Used as the [`super::key_layout::GroupKey`] and [`super::count_distinct::DistinctValue`]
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
        #[cfg(test)]
        super::partitions::record_string_arena_bytes_copied(bytes.len());
        let offset = self.buf.len() as u64;
        self.buf.extend_from_slice(bytes);
        offset
    }

    /// Reserves capacity for at least `additional` more bytes in this arena so
    /// bulk decoding avoids repeated reallocations.
    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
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

/// Owned, immutable, zero-copy unpacked view over one `OnPair`-encoded string
/// dictionary.
///
/// Stores zero-copy `Buffer<u16>` token codes (aliased as little-endian
/// `token_bytes` on little-endian platforms), flat `Buffer<u32>` row and token
/// offsets, `ByteBuffer` dictionary bytes, and the row validity [`Mask`].
/// Shared across Phase 1/2 compressed string grouping, prefix-only URL host
/// extraction (`PrefixDelimExtract`), lazy prefix-first `MIN`/`MAX`
/// comparisons (`cmp_rows_lazy`), and lazy output decoding (`StrOutputDecoder`),
/// and cached across hot queries in [`DecodedOnPairCache`].
pub(crate) struct CompressedOnPairDict {
    /// Dictionary bytes blob from `OnPairData::dict_bytes()`.
    dict_bytes: ByteBuffer,
    /// Zero-copy `u32` dictionary token byte boundaries (`num_tokens + 1` entries).
    dict_offsets: Buffer<u32>,
    /// Lazily computed 64-bit fingerprint over `(dict_bytes, dict_offsets)` so
    /// consumers that never compare dictionaries (e.g. expression evaluation)
    /// pay zero hashing overhead on unpack.
    dict_fingerprint: OnceLock<u64>,
    /// Lazily computed per-token delimiter metadata (`b'/'` offset and `b'\n'`
    /// presence), computed once on first prefix-delimiter extraction and reused
    /// across workers and hot queries.
    token_delim_meta: OnceLock<Box<[TokenDelimMeta]>>,
    /// Zero-copy unpacked `u16` token codes covering all rows.
    codes: Buffer<u16>,
    /// Zero-copy little-endian byte view of [`Self::codes`] for byte-level
    /// hashing and equality (`GermanStr` compressed token references).
    token_bytes: ByteBuffer,
    /// Flat `u32` per-row token code offsets (`len + 1` entries into `codes`),
    /// zero-copy when the source `OnPair` stores `PType::U32` offsets.
    codes_offsets: Buffer<u32>,
    /// Row validity mask aligned with `0..len`.
    validity: Mask,
    /// Optional Oracle memory-ledger reservation owned by [`DecodedOnPairCache`],
    /// kept alive until the final `Arc<CompressedOnPairDict>` drops even if
    /// evicted from the cache while a query still references it.
    cache_reservation: Option<MetadataReservation>,
}

impl CompressedOnPairDict {
    /// Attempts to build a zero-copy [`CompressedOnPairDict`] from `source` when
    /// `source` is an [`OnPair`] array, without decompressing any strings or
    /// copying token/offset buffers on the little-endian `U16`/`U32` fast path.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading `OnPair` codes, offsets, or
    /// validity fails, or if any token code or offset is out of bounds.
    pub(crate) fn try_new(
        source: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Self>> {
        let Some(onpair_view) = source.as_opt::<OnPair>() else {
            return Ok(None);
        };
        let is_little_endian = u16::from_ne_bytes([1, 0]) == 1;
        let dict_bytes = onpair_view.dict_bytes().clone();
        let dict_offsets_prim = onpair_view
            .dict_offsets()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let dict_offsets = validate_and_flatten_offsets(dict_offsets_prim, dict_bytes.len())?;

        let codes_prim = onpair_view
            .codes()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let (codes, token_bytes) = if codes_prim.ptype() == PType::U16 {
            let codes_buf = codes_prim.into_buffer::<u16>();
            let tok_bytes = if is_little_endian {
                codes_buf.clone().into_byte_buffer()
            } else {
                let mut bytes = Vec::with_capacity(codes_buf.len().saturating_mul(2));
                for &c in codes_buf.as_slice() {
                    bytes.extend_from_slice(&c.to_le_bytes());
                }
                ByteBuffer::from(bytes)
            };
            (codes_buf, tok_bytes)
        } else {
            let mut codes_vec = Vec::with_capacity(codes_prim.len());
            let mut bytes = if is_little_endian {
                Vec::new()
            } else {
                Vec::with_capacity(codes_prim.len().saturating_mul(2))
            };
            for i in 0..codes_prim.len() {
                let c = u16::try_from(prim_usize_at_checked(&codes_prim, i)?).map_err(|_| {
                    DataFusionError::Execution("OnPair token code exceeds u16::MAX".to_owned())
                })?;
                codes_vec.push(c);
                if !is_little_endian {
                    bytes.extend_from_slice(&c.to_le_bytes());
                }
            }
            let codes_buf = Buffer::from(codes_vec);
            let tok_bytes = if is_little_endian {
                codes_buf.clone().into_byte_buffer()
            } else {
                ByteBuffer::from(bytes)
            };
            (codes_buf, tok_bytes)
        };
        let codes_offsets_prim = onpair_view
            .codes_offsets()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if codes_offsets_prim.len() != onpair_view.len().saturating_add(1) {
            return Err(DataFusionError::Execution(format!(
                "OnPair codes_offsets length {} != rows + 1 ({})",
                codes_offsets_prim.len(),
                onpair_view.len().saturating_add(1),
            )));
        }
        let num_codes = codes.len();
        let codes_offsets = validate_and_flatten_offsets(codes_offsets_prim, num_codes)?;
        let num_tokens = dict_offsets.len().saturating_sub(1);
        let codes_in_bounds_by_construction = num_tokens > usize::from(u16::MAX)
            || onpair_view.codes().as_opt::<BitPacked>().is_some_and(|bp| {
                bp.patches().is_none()
                    && bp.dtype().as_ptype().is_unsigned_int()
                    && matches!(
                        bp.bit_widths(),
                        BitWidthsView::Global(bw) if bw <= 16 && (1usize << bw) <= num_tokens
                    )
            });
        if !codes_in_bounds_by_construction
            && let Some(&bad_code) = codes
                .as_slice()
                .iter()
                .find(|&&c| usize::from(c) >= num_tokens)
        {
            return Err(DataFusionError::Execution(format!(
                "OnPair token code {bad_code} >= dict entries {num_tokens}"
            )));
        }
        let validity = onpair_view
            .array()
            .validity()
            .map_err(|e| DataFusionError::External(Box::new(e)))?
            .execute_mask(onpair_view.len(), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;

        Ok(Some(Self {
            dict_bytes,
            dict_offsets,
            dict_fingerprint: OnceLock::new(),
            token_delim_meta: OnceLock::new(),
            codes,
            token_bytes,
            codes_offsets,
            validity,
            cache_reservation: None,
        }))
    }

    /// Attaches a shared Oracle memory-ledger [`MetadataReservation`] owned by
    /// [`DecodedOnPairCache`] so the reservation persists until the final
    /// `Arc<CompressedOnPairDict>` drops.
    pub(crate) fn attach_cache_reservation(&mut self, reservation: MetadataReservation) {
        self.cache_reservation = Some(reservation);
    }

    /// Returns `true` when this dictionary already carries a shared
    /// [`DecodedOnPairCache`] [`MetadataReservation`], so query-scoped
    /// registries do not double-charge the same shared allocation.
    #[inline]
    #[must_use]
    pub(crate) const fn is_cache_charged(&self) -> bool {
        self.cache_reservation.is_some()
    }

    /// Returns the compressed little-endian token byte slice for dictionary entry `idx`.
    ///
    /// # Panics
    ///
    /// Panics if `idx >= self.len()`.
    #[inline]
    pub(crate) fn token_bytes_at(&self, idx: usize) -> &[u8] {
        let offs = self.codes_offsets.as_slice();
        let start = (offs[idx] as usize) * 2;
        let end = (offs[idx + 1] as usize) * 2;
        &self.token_bytes.as_slice()[start..end]
    }

    /// Returns the unpacked `u16` token code slice for `row`.
    ///
    /// # Panics
    ///
    /// Panics if `row >= self.len()`.
    #[inline]
    pub(crate) fn row_codes(&self, row: usize) -> &[u16] {
        let offs = self.codes_offsets.as_slice();
        let start = offs[row] as usize;
        let end = offs[row + 1] as usize;
        &self.codes.as_slice()[start..end]
    }

    /// Returns the number of tokens in this dictionary.
    #[inline]
    pub(crate) fn num_tokens(&self) -> usize {
        self.dict_offsets.len().saturating_sub(1)
    }

    /// Returns the decoded byte slice for token `code`.
    ///
    /// # Panics
    ///
    /// Panics if `usize::from(code) >= self.num_tokens()`.
    #[inline]
    pub(crate) fn dict_token(&self, code: u16) -> &[u8] {
        let idx = usize::from(code);
        let offs = self.dict_offsets.as_slice();
        let start = offs[idx] as usize;
        let end = offs[idx + 1] as usize;
        &self.dict_bytes.as_slice()[start..end]
    }

    /// Returns the number of rows in this dictionary.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.validity.len()
    }

    /// Returns the validity mask of this dictionary.
    #[inline]
    pub(crate) fn validity(&self) -> &Mask {
        &self.validity
    }

    /// Returns `true` when every row is valid (non-null).
    #[inline]
    pub(crate) fn all_valid(&self) -> bool {
        self.validity.all_true()
    }

    /// Returns `true` when `row` is valid (non-null).
    #[inline]
    pub(crate) fn is_valid(&self, row: usize) -> bool {
        self.validity.value(row)
    }

    /// Returns `true` when entry `idx` is a valid empty string `""` (0 tokens).
    #[inline]
    pub(crate) fn is_empty_str(&self, idx: usize) -> bool {
        let offs = self.codes_offsets.as_slice();
        self.validity.value(idx) && offs[idx] == offs[idx + 1]
    }

    /// Computes and caches the 64-bit fingerprint over `(dict_bytes, dict_offsets)`
    /// on first dictionary-sharing check.
    #[inline]
    fn dict_fingerprint(&self) -> u64 {
        *self.dict_fingerprint.get_or_init(|| {
            let is_little_endian = u16::from_ne_bytes([1, 0]) == 1;
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            let bytes_hash = hasher.hash_bytes(self.dict_bytes.as_slice());
            let offsets_hash = if is_little_endian {
                let off_buf = self.dict_offsets.clone().into_byte_buffer();
                hasher.hash_bytes(off_buf.as_slice())
            } else {
                let mut off_bytes = Vec::with_capacity(self.dict_offsets.len().saturating_mul(4));
                for &o in self.dict_offsets.as_slice() {
                    off_bytes.extend_from_slice(&o.to_le_bytes());
                }
                hasher.hash_bytes(&off_bytes)
            };
            mix_u64(bytes_hash ^ offsets_hash.rotate_left(23))
        })
    }

    /// Returns `true` when `self` and `other` share the exact same `OnPair`
    /// dictionary `(dict_bytes, dict_offsets)`.
    #[inline]
    pub(crate) fn shares_dictionary_with(&self, other: &Self) -> bool {
        self.dict_fingerprint() == other.dict_fingerprint()
            && self.dict_bytes.as_slice() == other.dict_bytes.as_slice()
            && self.dict_offsets.as_slice() == other.dict_offsets.as_slice()
    }

    /// Returns the lazily computed per-token delimiter metadata slice indexed
    /// by `u16` token code (`0..self.num_tokens()`).
    ///
    /// Computed once per immutable [`CompressedOnPairDict`] and reused across
    /// workers and hot queries. Its byte budget is pre-charged in
    /// [`Self::allocated_bytes`].
    #[inline]
    pub(crate) fn token_delim_meta(&self) -> &[TokenDelimMeta] {
        self.token_delim_meta.get_or_init(|| {
            let num_tokens = self.num_tokens();
            let mut meta = Vec::with_capacity(num_tokens);
            for id in 0..num_tokens {
                let code = u16::try_from(id).expect("OnPair token ID fits in u16");
                meta.push(TokenDelimMeta::from_token_bytes(self.dict_token(code)));
            }
            meta.into_boxed_slice()
        })
    }

    /// Returns the decoded byte length of `row` without copying token bytes.
    ///
    /// # Panics
    ///
    /// Panics if `row >= self.len()`.
    #[inline]
    pub(crate) fn decoded_row_len(&self, row: usize) -> usize {
        let offs = self.dict_offsets.as_slice();
        let mut total = 0usize;
        for &code in self.row_codes(row) {
            let idx = usize::from(code);
            total = total.saturating_add((offs[idx + 1] - offs[idx]) as usize);
        }
        total
    }

    /// Appends the full decoded bytes of `row` to `out`.
    #[inline]
    pub(crate) fn decode_row_into(&self, row: usize, out: &mut Vec<u8>) {
        for &code in self.row_codes(row) {
            out.extend_from_slice(self.dict_token(code));
        }
    }

    /// Decodes `row` directly into `arena` as a [`GermanStr`] without an
    /// intermediate scratch copy.
    ///
    /// Strings of length `<= 12` are encoded inline and leave `arena`'s live
    /// length unchanged; longer strings are written directly into `arena` in a
    /// single pass.
    ///
    /// # Panics
    ///
    /// Panics if `row >= self.len()`, the decoded byte length exceeds
    /// `u32::MAX - 1`, or the resulting arena offset exceeds 48 bits.
    #[inline]
    pub(crate) fn decode_row_into_arena(&self, row: usize, arena: &mut StrArena) -> GermanStr {
        let codes = self.row_codes(row);
        if codes.is_empty() {
            return GermanStr::EMPTY;
        }
        let start = arena.buf.len();
        for &code in codes {
            arena.buf.extend_from_slice(self.dict_token(code));
        }
        let len = arena.buf.len() - start;
        if len <= INLINE_STR_MAX {
            let gs = GermanStr::from_inline(&arena.buf[start..]);
            arena.buf.truncate(start);
            gs
        } else {
            #[cfg(test)]
            super::partitions::record_string_arena_bytes_copied(len);
            GermanStr::from_arena_offset(len, &arena.buf[start..], 0, start as u64)
        }
    }

    /// Compares two compressed rows lexicographically by their decoded bytes
    /// without allocating or materializing either full string, skipping any
    /// shared token-code prefix and returning on the first differing byte.
    #[inline]
    pub(crate) fn cmp_rows_lazy(&self, row_a: usize, row_b: usize) -> Ordering {
        let codes_a = self.row_codes(row_a);
        let codes_b = self.row_codes(row_b);
        let common = codes_a
            .iter()
            .zip(codes_b.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let rem_a = &codes_a[common..];
        let rem_b = &codes_b[common..];
        let mut idx_a = 0usize;
        let mut idx_b = 0usize;
        let mut cur_a: &[u8] = &[];
        let mut cur_b: &[u8] = &[];

        loop {
            while cur_a.is_empty() && idx_a < rem_a.len() {
                cur_a = self.dict_token(rem_a[idx_a]);
                idx_a += 1;
            }
            while cur_b.is_empty() && idx_b < rem_b.len() {
                cur_b = self.dict_token(rem_b[idx_b]);
                idx_b += 1;
            }
            match (cur_a.is_empty(), cur_b.is_empty()) {
                (true, true) => return Ordering::Equal,
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                (false, false) => {
                    let common_len = cur_a.len().min(cur_b.len());
                    match cur_a[..common_len].cmp(&cur_b[..common_len]) {
                        Ordering::Equal => {
                            cur_a = &cur_a[common_len..];
                            cur_b = &cur_b[common_len..];
                        }
                        ordering => return ordering,
                    }
                }
            }
        }
    }

    /// Decodes an inline compressed little-endian `u16` token byte slice directly
    /// from `(dict_bytes, dict_offsets)` into `out`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `token_bytes` has odd length or
    /// any token code is out of bounds.
    pub(crate) fn decode_token_bytes_into(
        &self,
        token_bytes: &[u8],
        out: &mut Vec<u8>,
    ) -> DataFusionResult<()> {
        self.visit_tokens(token_bytes, |token| out.extend_from_slice(token))
    }

    /// Traverses validated inline tokens for both sizing and decoding.
    ///
    /// # Errors
    /// Rejects incomplete codes or codes outside this dictionary.
    fn visit_tokens(
        &self,
        token_bytes: &[u8],
        mut visit: impl FnMut(&[u8]),
    ) -> DataFusionResult<()> {
        if !token_bytes.len().is_multiple_of(2) {
            return Err(DataFusionError::Execution(
                "inline compressed OnPair token bytes must have even length".to_owned(),
            ));
        }
        let num_entries = self.num_tokens();
        for &pair in token_bytes.as_chunks::<2>().0 {
            let code = u16::from_le_bytes(pair);
            if usize::from(code) >= num_entries {
                return Err(DataFusionError::Execution(format!(
                    "inline compressed OnPair token code {code} >= dict entries {num_entries}"
                )));
            }
            visit(self.dict_token(code));
        }
        Ok(())
    }

    /// Estimates heap bytes retained by this unpacked dictionary view, including
    /// any materialized validity bit-buffer and the bounded budget for lazily
    /// initialized per-token delimiter metadata.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let mask_bytes = match &self.validity {
            Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
            Mask::Values(v) => v.bit_buffer().len().div_ceil(8),
        };
        // On little-endian `U16`, `codes` and `token_bytes` alias the same
        // backing `ByteBuffer` (identical base pointer); count once when aliased,
        // or sum both buffers when separate (e.g. big-endian).
        let raw_codes_bytes = self.codes.len().saturating_mul(size_of::<u16>());
        let codes_bytes = if self.token_bytes.as_ptr() == self.codes.as_ptr().cast::<u8>() {
            self.token_bytes.len().max(raw_codes_bytes)
        } else {
            self.token_bytes.len().saturating_add(raw_codes_bytes)
        };
        let token_delim_bytes = self
            .num_tokens()
            .saturating_mul(size_of::<TokenDelimMeta>());
        codes_bytes
            .saturating_add(self.codes_offsets.len().saturating_mul(size_of::<u32>()))
            .saturating_add(self.dict_offsets.len().saturating_mul(size_of::<u32>()))
            .saturating_add(self.dict_bytes.len())
            .saturating_add(mask_bytes)
            .saturating_add(token_delim_bytes)
    }
}

/// Validates that `offsets` contains monotonically non-decreasing integer
/// token offsets bounded by `max_tokens` and returns a flat [`Buffer<u32>`]
/// (zero-copy when `offsets.ptype() == PType::U32`).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if any offset is negative, non-monotonic,
/// unsupported, exceeds `u32::MAX`, or exceeds `max_tokens`.
fn validate_and_flatten_offsets(
    offsets: PrimitiveArray,
    max_tokens: usize,
) -> DataFusionResult<Buffer<u32>> {
    if offsets.is_empty() {
        return Ok(Buffer::empty());
    }
    if offsets.ptype() == PType::U32 {
        let slice = offsets.as_slice::<u32>();
        let mut prev = 0u32;
        for &cur in slice {
            if cur < prev {
                return Err(DataFusionError::Execution(format!(
                    "OnPair codes_offsets not monotonic: {cur} < {prev}"
                )));
            }
            prev = cur;
        }
        let last = usize::try_from(prev).map_err(|_| {
            DataFusionError::Execution("OnPair codes_offsets last value overflows usize".to_owned())
        })?;
        if last > max_tokens {
            return Err(DataFusionError::Execution(format!(
                "OnPair end token offset {last} exceeds token count {max_tokens}"
            )));
        }
        return Ok(offsets.into_buffer::<u32>());
    }
    let mut flat = Vec::with_capacity(offsets.len());
    let mut prev = 0usize;
    for i in 0..offsets.len() {
        let cur = prim_usize_at_checked(&offsets, i)?;
        if cur < prev {
            return Err(DataFusionError::Execution(format!(
                "OnPair codes_offsets not monotonic: {cur} < {prev}"
            )));
        }
        let cur32 = u32::try_from(cur).map_err(|_| {
            DataFusionError::Execution("OnPair codes_offsets element exceeds u32::MAX".to_owned())
        })?;
        flat.push(cur32);
        prev = cur;
    }
    if prev > max_tokens {
        return Err(DataFusionError::Execution(format!(
            "OnPair end token offset {prev} exceeds token count {max_tokens}"
        )));
    }
    Ok(Buffer::from(flat))
}

/// Reads an integer element at `idx` from a canonical [`PrimitiveArray`] as
/// `usize` with exhaustive checked conversion across all integer `PType`s.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on negative values, overflow, or
/// non-integer [`PType`].
#[inline]
fn prim_usize_at_checked(arr: &PrimitiveArray, idx: usize) -> DataFusionResult<usize> {
    let err = || {
        DataFusionError::Execution(format!(
            "OnPair integer element out of usize range for ptype {:?}",
            arr.ptype()
        ))
    };
    match arr.ptype() {
        PType::U8 => Ok(usize::from(arr.as_slice::<u8>()[idx])),
        PType::U16 => Ok(usize::from(arr.as_slice::<u16>()[idx])),
        PType::U32 => usize::try_from(arr.as_slice::<u32>()[idx]).map_err(|_| err()),
        PType::U64 => usize::try_from(arr.as_slice::<u64>()[idx]).map_err(|_| err()),
        PType::I8 => usize::try_from(arr.as_slice::<i8>()[idx]).map_err(|_| err()),
        PType::I16 => usize::try_from(arr.as_slice::<i16>()[idx]).map_err(|_| err()),
        PType::I32 => usize::try_from(arr.as_slice::<i32>()[idx]).map_err(|_| err()),
        PType::I64 => usize::try_from(arr.as_slice::<i64>()[idx]).map_err(|_| err()),
        _ => Err(err()),
    }
}

/// One shared zero-copy borrowed string dictionary registered in
/// [`SharedBorrowedDictRegistry`].
#[derive(Clone)]
pub(crate) enum BorrowedDict {
    /// Decoded `VarBinViewArray` dictionary holding raw UTF-8/binary bytes
    /// (carrying its own [`MetadataReservation`] when backed by
    /// [`DecodedOnPairCache`]).
    Decoded(Arc<CachedDecodedVarBinView>),
    /// Compressed `OnPair` dictionary holding little-endian `u16` token bytes.
    Compressed(Arc<CompressedOnPairDict>),
    /// Governed `16 B/code` front-coded fingerprint dictionary resolving
    /// surviving winner strings lazily per enclosing `<= 32`-entry restart
    /// block without expanding full `FlatDict` string payloads.
    FrontCodedFingerprints(Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>),
}

impl BorrowedDict {
    /// Returns the raw comparison/hashing byte slice for entry `idx`
    /// (UTF-8/binary bytes for [`Self::Decoded`], compressed token bytes for
    /// [`Self::Compressed`]).
    ///
    /// # Panics
    ///
    /// Panics if called directly on [`Self::FrontCodedFingerprints`], which
    /// resolves lazily through [`StrOutputDecoder::with_decoded_bytes`] or
    /// [`StrStore::with_bytes`].
    #[inline]
    pub(crate) fn bytes_at(&self, idx: usize) -> &[u8] {
        match self {
            Self::Decoded(v) => v.bytes_at(idx),
            Self::Compressed(c) => c.token_bytes_at(idx),
            Self::FrontCodedFingerprints(_) => {
                unreachable!(
                    "FrontCodedFingerprints resolves lazily via with_bytes / StrOutputDecoder"
                )
            }
        }
    }
}

/// Compressed-dictionary consistency state tracked by [`SharedBorrowedDictRegistry`].
enum CompressedDictMode {
    /// Compressed `OnPair` mode disabled for this query.
    Disabled,
    /// Enabled; no dictionary registered yet.
    Unset,
    /// All registered dictionaries so far share this single `OnPair` dictionary.
    SingleCompressed(Arc<CompressedOnPairDict>),
    /// Mixed dictionaries detected (multiple distinct `OnPair` dicts, or
    /// compressed + decoded/arena strings); Phase 1 end reconciles compressed refs.
    Mixed,
}

/// Drop guard removing a completed/panicked single-flight leader gate and
/// notifying waiting followers.
struct FlightGateGuard<'a> {
    /// Owning registry mutex guarding the in-flight gate lists.
    registry: &'a Mutex<BorrowedDictRegistryState>,
    /// Dictionary array pointer key identifying this single-flight entry.
    key: VortexArrayRef,
    /// Shared completion gate signalled when this guard drops.
    gate: Arc<crate::storage::SingleFlightGate>,
    /// Whether this gate belongs to the compressed (`true`) or decoded (`false`) slot list.
    compressed: bool,
}

impl Drop for FlightGateGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let slots = if self.compressed {
                &mut guard.in_flight_compressed
            } else {
                &mut guard.in_flight_decoded
            };
            slots.retain(|(src, g)| {
                !(VortexArrayRef::ptr_eq(src, &self.key) && Arc::ptr_eq(g, &self.gate))
            });
        }
        self.gate.complete();
    }
}

/// Drop guard removing a completed/panicked per-slot `Fp128` single-flight
/// leader gate and notifying waiting followers.
struct Fp128FlightGateGuard<'a> {
    /// Owning registry mutex guarding `in_flight_fp128`.
    registry: &'a Mutex<BorrowedDictRegistryState>,
    /// Dictionary slot index identifying this single-flight entry.
    slot: u32,
    /// Shared completion gate signalled when this guard drops.
    gate: Arc<crate::storage::SingleFlightGate>,
}

impl Drop for Fp128FlightGateGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .in_flight_fp128
                .retain(|(s, g)| !(*s == self.slot && Arc::ptr_eq(g, &self.gate)));
        }
        self.gate.complete();
    }
}

/// Mutable Phase 1 registry collecting unique borrowed string dictionaries
/// behind a single [`MemoryReservation`].
///
/// Registration happens at most once per unique dictionary per file (never per
/// row), assigning a stable `dict_slot: u32` shared across all workers and
/// Phase 2 partitions.
pub(crate) struct SharedBorrowedDictRegistry {
    /// Lock-free fast-path flag allowing compressed `OnPair` dictionary registration.
    allow_compressed_fast: AtomicBool,
    /// Task memory pool backing the registry's shared [`MemoryReservation`].
    pool: Arc<dyn MemoryPool>,
    /// Optional node-wide LRU cache of immutable unpacked [`CompressedOnPairDict`]s.
    onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Optional query-attempt cancellation token checked on single-flight waits
    /// and forwarded to [`DecodedOnPairCache`].
    cancellation: Option<CancellationToken>,
    /// Number of times a per-dictionary `Fp128` table was actually built on this
    /// registry (verifies single-flight deduplication under concurrent workers).
    #[cfg(test)]
    fp128_build_count: AtomicUsize,
    /// Mutex-protected dictionary table, single-flight gates, and reservation.
    inner: Mutex<BorrowedDictRegistryState>,
}

/// Charged per-entry 64-bit hash buffer for an uncached dictionary slot.
///
/// Retains its own [`MemoryReservation`] on the query [`MemoryPool`] until the
/// owning [`SharedBorrowedDictRegistry`] / [`SharedBorrowedDicts`] drops.
struct ChargedSlotHashes {
    /// Per-entry 64-bit semantic hashes computed with [`BYTE_HASHER_SEED`].
    hashes: Arc<[u64]>,
    /// Retained memory reservation covering `hashes.len() * size_of::<u64>()`.
    _reservation: MemoryReservation,
}

/// Borrowed or owned per-entry 64-bit semantic hashes for a decoded dictionary.
pub(crate) enum DictEntryHashes<'a> {
    /// Zero-copy slice borrowed from a cached [`crate::storage::RetainedFlatDict`].
    Borrowed(&'a [u64]),
    /// Charged query-scoped hash buffer owned by [`SharedBorrowedDictRegistry`].
    Owned(Arc<[u64]>),
}

impl DictEntryHashes<'_> {
    /// Returns the per-entry 64-bit semantic hashes indexed by dictionary code.
    #[inline]
    #[must_use]
    pub(crate) fn as_slice(&self) -> &[u64] {
        match self {
            Self::Borrowed(s) => s,
            Self::Owned(a) => a,
        }
    }
}

/// Interior mutable state of [`SharedBorrowedDictRegistry`].
struct BorrowedDictRegistryState {
    /// Registered `(optional_source_values, borrowed_dict)` entries indexed by `dict_slot`.
    ///
    /// `None` is used for owned constant entries and ad-hoc decoded segment arrays
    /// that are not deduplicated by [`VortexArrayRef::ptr_eq`].
    dicts: Vec<(Option<VortexArrayRef>, BorrowedDict)>,
    /// Deduplicated constant entries `(bytes, handle, semantic_hash)` registered
    /// via [`SharedBorrowedDictRegistry::register_constant`].
    constants: Vec<(Box<[u8]>, DictHandle, u64)>,
    /// Lazily populated charged per-entry hash buffers aligned with [`Self::dicts`]
    /// for uncached dictionaries whose `RetainedFlatDict::entry_hashes()` is `None`.
    slot_hashes: Vec<Option<ChargedSlotHashes>>,
    /// Lazily populated charged per-entry keyed 128-bit `Fp128` buffers aligned
    /// with [`Self::dicts`], computed once per dictionary for exact `Fp128`
    /// composite grouping.
    slot_fp128: Vec<Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>>,
    /// Per-key single-flight gates for compressed `OnPair` unpacking so
    /// concurrent workers never redundantly unpack the same dictionary.
    in_flight_compressed: Vec<(VortexArrayRef, Arc<crate::storage::SingleFlightGate>)>,
    /// Per-key single-flight gates for full UTF-8 dictionary decoding so
    /// concurrent workers never redundantly decompress the same `OnPair` dict.
    in_flight_decoded: Vec<(VortexArrayRef, Arc<crate::storage::SingleFlightGate>)>,
    /// Per-slot single-flight gates for `Fp128` fingerprint table construction
    /// so concurrent workers hitting the same dictionary slot build strictly once.
    in_flight_fp128: Vec<(u32, Arc<crate::storage::SingleFlightGate>)>,
    /// Tracks whether compressed `OnPair` dictionaries remain uniform or mixed.
    mode: CompressedDictMode,
    /// `true` if at least one compressed `OnPair` dictionary was registered.
    any_compressed: bool,
    /// Single shared reservation accounting for all borrowed dictionary memory.
    reservation: MemoryReservation,
    /// Optional RAII guard releasing session-level `hash_only_cols` and
    /// `hash_only_front_coded_keys` reservations when ingest completes.
    hash_only_guard: Option<crate::oracle::vortex_scan::HashOnlyColsGuard>,
}

impl SharedBorrowedDictRegistry {
    /// Creates an empty registry charging `pool` under a single shared reservation.
    ///
    /// When `allow_compressed_onpair` is `true`, `OnPair` string dictionaries
    /// sharing a single dictionary stay compressed (zero decompression) across
    /// Phase 1 and Phase 2; mixed dictionaries are automatically detected and
    /// reconciled at the Phase 1 -> Phase 2 boundary.
    #[cfg(test)]
    pub(crate) fn new(pool: &Arc<dyn MemoryPool>, allow_compressed_onpair: bool) -> Self {
        Self::with_onpair_cache(pool, allow_compressed_onpair, None)
    }

    /// Creates an empty registry charging `pool` under a single shared
    /// reservation, optionally backed by the node-wide [`DecodedOnPairCache`].
    pub(crate) fn with_onpair_cache(
        pool: &Arc<dyn MemoryPool>,
        allow_compressed_onpair: bool,
        onpair_cache: Option<Arc<DecodedOnPairCache>>,
    ) -> Self {
        let reservation = MemoryConsumer::new("VortexAggregateExec[shared_dicts]").register(pool);
        Self {
            allow_compressed_fast: AtomicBool::new(allow_compressed_onpair),
            pool: Arc::clone(pool),
            onpair_cache,
            cancellation: None,
            #[cfg(test)]
            fp128_build_count: AtomicUsize::new(0),
            inner: Mutex::new(BorrowedDictRegistryState {
                dicts: Vec::new(),
                constants: Vec::new(),
                slot_hashes: Vec::new(),
                slot_fp128: Vec::new(),
                in_flight_compressed: Vec::new(),
                in_flight_decoded: Vec::new(),
                in_flight_fp128: Vec::new(),
                mode: if allow_compressed_onpair {
                    CompressedDictMode::Unset
                } else {
                    CompressedDictMode::Disabled
                },
                any_compressed: false,
                reservation,
                hash_only_guard: None,
            }),
        }
    }

    /// Attaches the executing query attempt's [`CancellationToken`] so single-flight
    /// waiters abort promptly on cancellation without starting duplicate work.
    #[must_use]
    pub(crate) fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Returns the optional query-attempt [`CancellationToken`] attached to this
    /// registry.
    #[inline]
    pub(crate) fn cancellation(&self) -> Option<&CancellationToken> {
        self.cancellation.as_ref()
    }

    /// Returns the optional node-wide [`DecodedOnPairCache`] backing this registry.
    #[inline]
    pub(crate) fn onpair_cache(&self) -> Option<&Arc<DecodedOnPairCache>> {
        self.onpair_cache.as_ref()
    }

    /// Returns the query [`MemoryPool`] backing this registry for temporary
    /// worker allocations (such as sparse dictionary `take()` buffers).
    #[inline]
    pub(crate) fn memory_pool(&self) -> &Arc<dyn MemoryPool> {
        &self.pool
    }

    /// Lock-free check for whether workers should attempt compressed `OnPair`
    /// registration before decoding to `VarBinViewArray`.
    #[inline]
    pub(crate) fn allow_compressed(&self) -> bool {
        self.allow_compressed_fast.load(AtomicOrdering::Relaxed)
    }

    /// Notes that a non-compressed string source (e.g. `ArrowFallback` or
    /// `Constant`) was observed during Phase 1 so any earlier compressed
    /// dictionaries are reconciled to UTF-8 at the end of Phase 1.
    pub(crate) fn mark_non_compressed_seen(&self) {
        if !self.allow_compressed_fast.load(AtomicOrdering::Relaxed) {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            match guard.mode {
                CompressedDictMode::Unset => {
                    guard.mode = CompressedDictMode::Disabled;
                    self.allow_compressed_fast
                        .store(false, AtomicOrdering::Relaxed);
                }
                CompressedDictMode::SingleCompressed(_) => {
                    guard.mode = CompressedDictMode::Mixed;
                    self.allow_compressed_fast
                        .store(false, AtomicOrdering::Relaxed);
                }
                CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
            }
        }
    }

    /// Returns `true` when `source_values` is already registered (either decoded
    /// or compressed) in this registry.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is poisoned.
    pub(crate) fn contains(&self, source_values: &VortexArrayRef) -> DataFusionResult<bool> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        Ok(guard.dicts.iter().any(|(src, _)| {
            src.as_ref()
                .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
        }))
    }

    /// Looks up an already-registered decoded [`VarBinViewArray`] by
    /// [`VortexArrayRef::ptr_eq`] so `DictEvalCache` and workers never
    /// decompress the same `OnPair` dictionary twice.
    ///
    /// Looks up an already-decoded string dictionary and its registry slot by
    /// [`VortexArrayRef::ptr_eq`] without re-decoding or re-registering.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is poisoned
    /// or the slot index exceeds `u32::MAX`.
    pub(crate) fn get_decoded_with_slot(
        &self,
        source_values: &VortexArrayRef,
    ) -> DataFusionResult<Option<(u32, Arc<CachedDecodedVarBinView>)>> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Decoded(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Decoded(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok(Some((slot, Arc::clone(existing))));
        }
        Ok(None)
    }

    /// Looks up an already-registered compressed `OnPair` dictionary by
    /// [`VortexArrayRef::ptr_eq`] without constructing a new [`CompressedOnPairDict`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the registry mutex is poisoned
    /// or the slot index overflows `u32`.
    pub(crate) fn get_compressed(
        &self,
        source_values: &VortexArrayRef,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        let guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Compressed(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Compressed(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok(Some((slot, Arc::clone(existing))));
        }
        Ok(None)
    }

    /// Attempts to register a compressed `OnPair` dictionary `comp`.
    ///
    /// Returns `Ok(Some((slot, registered_comp)))` if `comp` is accepted in
    /// single-dictionary compressed mode (reusing an already-registered `Arc` on
    /// hit so workers never retain duplicate uncharged copies), or `Ok(None)` if
    /// compressed mode is disabled or `comp` has a different `OnPair` dictionary
    /// than previously registered chunks (transitioning the registry to `Mixed`
    /// so the caller decodes normally).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory fails,
    /// or [`DataFusionError::Execution`] if the mutex is poisoned.
    pub(crate) fn try_register_compressed(
        &self,
        source_values: &VortexArrayRef,
        comp: &Arc<CompressedOnPairDict>,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Compressed(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Compressed(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok(Some((slot, Arc::clone(existing))));
        }
        match &guard.mode {
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => return Ok(None),
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::SingleCompressed(Arc::clone(comp));
            }
            CompressedDictMode::SingleCompressed(first) => {
                if !first.shares_dictionary_with(comp) {
                    guard.mode = CompressedDictMode::Mixed;
                    self.allow_compressed_fast
                        .store(false, AtomicOrdering::Relaxed);
                    return Ok(None);
                }
            }
        }
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit GermanStr limit".to_owned(),
            ));
        }
        if !comp.is_cache_charged() {
            guard.reservation.try_grow(comp.allocated_bytes())?;
        }
        guard.any_compressed = true;
        guard.dicts.push((
            Some(source_values.clone()),
            BorrowedDict::Compressed(Arc::clone(comp)),
        ));
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        guard
            .in_flight_compressed
            .retain(|(src, _)| !VortexArrayRef::ptr_eq(src, source_values));
        Ok(Some((
            u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT"),
            Arc::clone(comp),
        )))
    }

    /// Single-flight lookup-or-build for a compressed `OnPair` dictionary.
    ///
    /// At most one concurrent worker unpacks `source_values` while peers wait on
    /// a per-key gate (never holding the registry mutex during `build`), then
    /// reuse the registered `Arc<CompressedOnPairDict>`.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `build`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on lock poisoning.
    pub(crate) fn get_or_try_register_compressed(
        &self,
        source_values: &VortexArrayRef,
        build: impl FnOnce() -> DataFusionResult<Option<Arc<CompressedOnPairDict>>>,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        if !self.allow_compressed() {
            return Ok(None);
        }
        loop {
            /// Single-flight coordination outcome for compressed dictionary registration.
            enum FlightRole {
                /// Registry already resolved this key or compressed mode is disabled or mixed.
                Existing(Option<(u32, Arc<CompressedOnPairDict>)>),
                /// Another worker is currently building this key; wait on its gate.
                Wait(Arc<crate::storage::SingleFlightGate>),
                /// This caller owns building and registering the key and must signal the gate.
                Lead(Arc<crate::storage::SingleFlightGate>),
            }
            let role = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution(
                        "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                    )
                })?;
                if let Some((pos, (_, BorrowedDict::Compressed(existing)))) =
                    guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                        matches!(d, BorrowedDict::Compressed(_))
                            && src
                                .as_ref()
                                .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
                    })
                {
                    let slot = u32::try_from(pos).map_err(|_| {
                        DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
                    })?;
                    FlightRole::Existing(Some((slot, Arc::clone(existing))))
                } else if matches!(
                    guard.mode,
                    CompressedDictMode::Disabled | CompressedDictMode::Mixed
                ) {
                    FlightRole::Existing(None)
                } else if let Some((_, existing_gate)) = guard
                    .in_flight_compressed
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if self
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution(
                            "dictionary preparation cancelled".to_owned(),
                        ));
                    }
                    let g = Arc::new(crate::storage::SingleFlightGate::new());
                    guard
                        .in_flight_compressed
                        .push((source_values.clone(), Arc::clone(&g)));
                    FlightRole::Lead(g)
                }
            };
            match role {
                FlightRole::Existing(res) => return Ok(res),
                FlightRole::Wait(gate) => {
                    gate.wait(self.cancellation.as_ref()).map_err(|_| {
                        DataFusionError::Execution("dictionary preparation cancelled".to_owned())
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = FlightGateGuard {
                        registry: &self.inner,
                        key: source_values.clone(),
                        gate,
                        compressed: true,
                    };
                    if let Some(hit) = self.get_compressed(source_values)? {
                        return Ok(Some(hit));
                    }
                    if !self.allow_compressed() {
                        return Ok(None);
                    }
                    return match build()? {
                        Some(comp) => self.try_register_compressed(source_values, &comp),
                        None => Ok(None),
                    };
                }
            }
        }
    }

    /// Single-flight lookup-or-unpack for a compressed `OnPair` dictionary,
    /// consulting the node-wide [`DecodedOnPairCache`] before unpacking.
    ///
    /// When [`DecodedOnPairCache`] already holds a canonical decoded
    /// [`VarBinViewArray`] for `source_values` (from a prior heterogeneous
    /// query), immediately switches the registry out of compressed mode and
    /// returns `Ok(None)` so workers use the cached decoded dictionary without
    /// triggering retroactive `redecode_dirty_workers` passes.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if unpacking `OnPair` buffers fails,
    /// reserving memory fails, or the registry mutex is poisoned.
    pub(crate) fn get_or_try_build_compressed(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<(u32, Arc<CompressedOnPairDict>)>> {
        if !self.allow_compressed() {
            return Ok(None);
        }
        if let Some(cache) = &self.onpair_cache
            && cache.peek_decoded(source_values)
        {
            self.mark_non_compressed_seen();
            return Ok(None);
        }
        self.get_or_try_register_compressed(source_values, || {
            if let Some(cache) = &self.onpair_cache {
                cache.get_or_try_build(source_values, ctx)
            } else {
                CompressedOnPairDict::try_new(source_values, ctx).map(|o| o.map(Arc::new))
            }
        })
    }

    /// Single-flight lookup-or-decode for a canonical UTF-8 `VarBinViewArray`
    /// dictionary, consulting the node-wide [`DecodedOnPairCache`] before
    /// decompressing `OnPair`/`FSST` arrays.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex decoding, memory reservation, or
    /// registry locking fails.
    pub(crate) fn get_or_decode_varbinview(
        &self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(u32, Arc<CachedDecodedVarBinView>)> {
        self.get_or_register_decoded(source_values, || {
            if let Some(cache) = &self.onpair_cache {
                cache.get_or_decode_varbinview_with_context(
                    source_values,
                    ctx,
                    None,
                    self.cancellation.as_ref(),
                )
            } else if let Some(retained) =
                crate::storage::file_cache::extract_retained_flat_dict_any(source_values)
            {
                Ok(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                    retained,
                )))
            } else {
                let decoded = source_values
                    .clone()
                    .execute::<VarBinViewArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                Ok(Arc::new(CachedDecodedVarBinView::new_uncached(decoded)))
            }
        })
    }

    /// Single-flight lookup-or-decode for a UTF-8 [`CachedDecodedVarBinView`]
    /// dictionary.
    ///
    /// At most one concurrent worker decompresses `source_values` while peers
    /// wait on a cancellable per-key condition-variable gate (never holding the
    /// registry mutex during `decode`), then reuse the registered
    /// `(dict_slot, Arc<CachedDecodedVarBinView>)`.
    ///
    /// # Errors
    ///
    /// Returns any error produced by `decode`, [`DataFusionError::ResourcesExhausted`]
    /// if reserving memory fails, or [`DataFusionError::Execution`] on
    /// cancellation or lock poisoning.
    pub(crate) fn get_or_register_decoded(
        &self,
        source_values: &VortexArrayRef,
        decode: impl FnOnce() -> DataFusionResult<Arc<CachedDecodedVarBinView>>,
    ) -> DataFusionResult<(u32, Arc<CachedDecodedVarBinView>)> {
        let mut decode = Some(decode);
        loop {
            /// Single-flight coordination outcome for decoded dictionary registration.
            enum FlightRole {
                /// Registry already holds a decoded dictionary for this source array.
                Hit(u32, Arc<CachedDecodedVarBinView>),
                /// Another worker is currently decoding this key; wait on its gate.
                Wait(Arc<crate::storage::SingleFlightGate>),
                /// This caller owns decoding and registering the key and must signal the gate.
                Lead(Arc<crate::storage::SingleFlightGate>),
            }
            let role = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution(
                        "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                    )
                })?;
                if let Some((pos, (_, BorrowedDict::Decoded(existing)))) =
                    guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                        matches!(d, BorrowedDict::Decoded(_))
                            && src
                                .as_ref()
                                .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
                    })
                {
                    let slot = u32::try_from(pos).map_err(|_| {
                        DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
                    })?;
                    FlightRole::Hit(slot, Arc::clone(existing))
                } else if let Some((_, existing_gate)) = guard
                    .in_flight_decoded
                    .iter()
                    .find(|(src, _)| VortexArrayRef::ptr_eq(src, source_values))
                {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if self
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution(
                            "dictionary preparation cancelled".to_owned(),
                        ));
                    }
                    let g = Arc::new(crate::storage::SingleFlightGate::new());
                    guard
                        .in_flight_decoded
                        .push((source_values.clone(), Arc::clone(&g)));
                    FlightRole::Lead(g)
                }
            };
            match role {
                FlightRole::Hit(slot, existing) => return Ok((slot, existing)),
                FlightRole::Wait(gate) => {
                    gate.wait(self.cancellation.as_ref()).map_err(|_| {
                        DataFusionError::Execution("dictionary preparation cancelled".to_owned())
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = FlightGateGuard {
                        registry: &self.inner,
                        key: source_values.clone(),
                        gate,
                        compressed: false,
                    };
                    if let Some(hit) = self.get_decoded_with_slot(source_values)? {
                        return Ok(hit);
                    }
                    let decoded = decode
                        .take()
                        .expect("leader decode closure consumed at most once")(
                    )?;
                    return self.register(source_values, &decoded);
                }
            }
        }
    }

    /// Registers a decoded `(source_values, values)` dictionary if absent (by
    /// [`VortexArrayRef::ptr_eq`] among [`BorrowedDict::Decoded`] slots only)
    /// and returns `(dict_slot, registered_values)`.
    ///
    /// When `values` is already charged against [`crate::resources::OracleMetadataResources`] via
    /// [`DecodedOnPairCache`] (`values.is_cache_charged()`), skips charging the
    /// query [`MemoryPool`] so the allocation is accounted once across its full
    /// lifetime without double-charging.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving uncached
    /// `values.retained_bytes()` exceeds the query memory pool, or
    /// [`DataFusionError::Execution`] if the internal mutex is poisoned.
    pub(crate) fn register(
        &self,
        source_values: &VortexArrayRef,
        values: &Arc<CachedDecodedVarBinView>,
    ) -> DataFusionResult<(u32, Arc<CachedDecodedVarBinView>)> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((pos, (_, BorrowedDict::Decoded(existing)))) =
            guard.dicts.iter().enumerate().find(|(_, (src, d))| {
                matches!(d, BorrowedDict::Decoded(_))
                    && src
                        .as_ref()
                        .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            })
        {
            let slot = u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            })?;
            return Ok((slot, Arc::clone(existing)));
        }
        match guard.mode {
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::Disabled;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::SingleCompressed(_) => {
                guard.mode = CompressedDictMode::Mixed;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
        }
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit GermanStr limit".to_owned(),
            ));
        }
        if u32::try_from(values.len()).is_err() {
            return Err(DataFusionError::Execution(
                "shared dictionary entry count exceeds 32-bit DictHandle code limit".to_owned(),
            ));
        }
        if !values.is_cache_charged() {
            guard.reservation.try_grow(values.retained_bytes())?;
        }
        guard.dicts.push((
            Some(source_values.clone()),
            BorrowedDict::Decoded(Arc::clone(values)),
        ));
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        guard
            .in_flight_decoded
            .retain(|(src, _)| !VortexArrayRef::ptr_eq(src, source_values));
        Ok((
            u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT"),
            Arc::clone(values),
        ))
    }

    /// Registers a governed `16 B/code` front-coded fingerprint dictionary
    /// (deduplicated by `source_values` pointer or shared fingerprint table
    /// identity) for lazy survivor string resolution without expanding full
    /// `FlatDict` payloads.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the slot
    /// metadata exceeds the query memory pool, or [`DataFusionError::Execution`]
    /// if the dictionary slot or entry count exceeds `GermanStr` limits or the
    /// internal mutex is poisoned.
    pub(crate) fn register_front_coded_fingerprints(
        &self,
        source_values: &VortexArrayRef,
        entry: Arc<crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry>,
        session: &vortex::session::VortexSession,
    ) -> DataFusionResult<u32> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if guard.hash_only_guard.is_none() {
            guard.hash_only_guard =
                Some(crate::oracle::vortex_scan::scoped_hash_only_guard_from_session(session));
        }
        if let Some((pos, _)) = guard.dicts.iter().enumerate().find(|(_, (src, d))| {
            matches!(
                d,
                BorrowedDict::FrontCodedFingerprints(existing)
                    if Arc::ptr_eq(&existing.table, &entry.table)
                        || src
                            .as_ref()
                            .is_some_and(|s| VortexArrayRef::ptr_eq(s, source_values))
            )
        }) {
            return u32::try_from(pos).map_err(|_| {
                DataFusionError::Execution("shared dictionary count exceeds u32".to_owned())
            });
        }
        let slot = guard.dicts.len();
        if slot > MAX_FP128_DICT_SLOT as usize {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 30-bit Fp128 GermanStr limit".to_owned(),
            ));
        }
        if u32::try_from(entry.table.len()).is_err() {
            return Err(DataFusionError::Execution(
                "front-coded fingerprint dictionary entry count exceeds u32".to_owned(),
            ));
        }
        let need_dicts_grow = guard.dicts.len() == guard.dicts.capacity();
        let need_hashes_grow = guard.slot_hashes.len() == guard.slot_hashes.capacity();
        let need_fp128_grow = guard.slot_fp128.len() == guard.slot_fp128.capacity();
        let old_dicts_bytes = guard
            .dicts
            .capacity()
            .saturating_mul(size_of::<(Option<VortexArrayRef>, BorrowedDict)>());
        let old_hashes_bytes = guard
            .slot_hashes
            .capacity()
            .saturating_mul(size_of::<Option<ChargedSlotHashes>>());
        let old_fp128_bytes = guard.slot_fp128.capacity().saturating_mul(size_of::<
            Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>,
        >());
        let next_dicts_cap = if need_dicts_grow {
            guard.dicts.len().saturating_add(1)
        } else {
            guard.dicts.capacity()
        };
        let next_hashes_cap = if need_hashes_grow {
            guard.slot_hashes.len().saturating_add(1)
        } else {
            guard.slot_hashes.capacity()
        };
        let next_fp128_cap = if need_fp128_grow {
            guard.slot_fp128.len().saturating_add(1)
        } else {
            guard.slot_fp128.capacity()
        };
        let next_dicts_bytes =
            next_dicts_cap.saturating_mul(size_of::<(Option<VortexArrayRef>, BorrowedDict)>());
        let next_hashes_bytes =
            next_hashes_cap.saturating_mul(size_of::<Option<ChargedSlotHashes>>());
        let next_fp128_bytes = next_fp128_cap.saturating_mul(size_of::<
            Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>,
        >());
        // Pre-admit full `old + next` reallocation overlap across all 3 internal
        // vectors BEFORE calling fallible `try_reserve_exact(1)`.
        let peak_growth = (if need_dicts_grow { next_dicts_bytes } else { 0 })
            .saturating_add(if need_hashes_grow {
                next_hashes_bytes
            } else {
                0
            })
            .saturating_add(if need_fp128_grow { next_fp128_bytes } else { 0 });
        if peak_growth > 0 {
            guard.reservation.try_grow(peak_growth)?;
        }
        let reserve_ok = (!need_dicts_grow || guard.dicts.try_reserve_exact(1).is_ok())
            && (!need_hashes_grow || guard.slot_hashes.try_reserve_exact(1).is_ok())
            && (!need_fp128_grow || guard.slot_fp128.try_reserve_exact(1).is_ok());
        if !reserve_ok {
            if peak_growth > 0 {
                let actual_delta = guard
                    .dicts
                    .capacity()
                    .saturating_mul(size_of::<(Option<VortexArrayRef>, BorrowedDict)>())
                    .saturating_sub(old_dicts_bytes)
                    .saturating_add(
                        guard
                            .slot_hashes
                            .capacity()
                            .saturating_mul(size_of::<Option<ChargedSlotHashes>>())
                            .saturating_sub(old_hashes_bytes),
                    )
                    .saturating_add(
                        guard
                            .slot_fp128
                            .capacity()
                            .saturating_mul(size_of::<
                                Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>,
                            >())
                            .saturating_sub(old_fp128_bytes),
                    );
                let release = peak_growth.saturating_sub(actual_delta);
                if release > 0 {
                    guard
                        .reservation
                        .shrink(release.min(guard.reservation.size()));
                }
            }
            return Err(DataFusionError::ResourcesExhausted(
                "allocator refused growing SharedBorrowedDictRegistry slot vectors".to_owned(),
            ));
        }
        if peak_growth > 0 {
            let actual_delta = guard
                .dicts
                .capacity()
                .saturating_mul(size_of::<(Option<VortexArrayRef>, BorrowedDict)>())
                .saturating_sub(old_dicts_bytes)
                .saturating_add(
                    guard
                        .slot_hashes
                        .capacity()
                        .saturating_mul(size_of::<Option<ChargedSlotHashes>>())
                        .saturating_sub(old_hashes_bytes),
                )
                .saturating_add(
                    guard
                        .slot_fp128
                        .capacity()
                        .saturating_mul(size_of::<
                            Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>,
                        >())
                        .saturating_sub(old_fp128_bytes),
                );
            if peak_growth > actual_delta {
                guard
                    .reservation
                    .shrink((peak_growth - actual_delta).min(guard.reservation.size()));
            } else if actual_delta > peak_growth {
                guard.reservation.try_grow(actual_delta - peak_growth)?;
            }
        }
        guard.dicts.push((
            Some(source_values.clone()),
            BorrowedDict::FrontCodedFingerprints(entry),
        ));
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        Ok(u32::try_from(slot).expect("slot bounded by MAX_FP128_DICT_SLOT"))
    }

    /// Registers an owned constant string/binary value (deduplicated by exact
    /// bytes) as a valid single-entry dictionary slot (`code = 0`) and returns
    /// `(DictHandle, semantic_hash)`.
    ///
    /// Constant bytes and backing dictionary storage are charged against this
    /// registry's shared [`MemoryReservation`] until the last consumer releases
    /// [`SharedBorrowedDicts`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory fails,
    /// or [`DataFusionError::Execution`] if the registry mutex is poisoned or
    /// the slot count exceeds [`MAX_DICT_SLOT`].
    pub(crate) fn register_constant(&self, bytes: &[u8]) -> DataFusionResult<(DictHandle, u64)> {
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some((_, handle, hash)) = guard
            .constants
            .iter()
            .find(|(existing, _, _)| existing.as_ref() == bytes)
        {
            return Ok((*handle, *hash));
        }
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit DictHandle slot limit".to_owned(),
            ));
        }
        match guard.mode {
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::Disabled;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::SingleCompressed(_) => {
                guard.mode = CompressedDictMode::Mixed;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
        }
        let vbv = VarBinViewArray::from_iter_bin([bytes]);
        let cached = Arc::new(CachedDecodedVarBinView::new_uncached(vbv));
        let charge = cached.retained_bytes().saturating_add(bytes.len());
        guard.reservation.try_grow(charge)?;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let hash = hasher.hash_bytes(bytes);
        let slot_u32 = u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT");
        let handle = DictHandle::new(slot_u32, 0);
        guard.dicts.push((None, BorrowedDict::Decoded(cached)));
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        guard
            .constants
            .push((bytes.to_vec().into_boxed_slice(), handle, hash));
        Ok((handle, hash))
    }

    /// Registers an owned decoded [`CachedDecodedVarBinView`] (for example a
    /// non-dictionary segment array in a composite key) without `ptr_eq`
    /// deduplication, charging its retained bytes on this registry's shared
    /// [`MemoryReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving memory fails,
    /// or [`DataFusionError::Execution`] if the registry mutex is poisoned,
    /// `values.len()` exceeds `u32::MAX`, or the slot count exceeds
    /// [`MAX_DICT_SLOT`].
    pub(crate) fn register_owned_decoded(
        &self,
        values: Arc<CachedDecodedVarBinView>,
    ) -> DataFusionResult<u32> {
        if u32::try_from(values.len()).is_err() {
            return Err(DataFusionError::Execution(
                "shared dictionary entry count exceeds 32-bit DictHandle code limit".to_owned(),
            ));
        }
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        let slot = guard.dicts.len();
        if slot > MAX_DICT_SLOT {
            return Err(DataFusionError::Execution(
                "shared dictionary count exceeds 31-bit DictHandle slot limit".to_owned(),
            ));
        }
        match guard.mode {
            CompressedDictMode::Unset => {
                guard.mode = CompressedDictMode::Disabled;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::SingleCompressed(_) => {
                guard.mode = CompressedDictMode::Mixed;
                self.allow_compressed_fast
                    .store(false, AtomicOrdering::Relaxed);
            }
            CompressedDictMode::Disabled | CompressedDictMode::Mixed => {}
        }
        if !values.is_cache_charged() {
            guard.reservation.try_grow(values.retained_bytes())?;
        }
        guard.dicts.push((None, BorrowedDict::Decoded(values)));
        guard.slot_hashes.push(None);
        guard.slot_fp128.push(None);
        Ok(u32::try_from(slot).expect("slot bounded by MAX_DICT_SLOT"))
    }

    /// Returns per-entry 64-bit semantic hashes (seeded with [`BYTE_HASHER_SEED`])
    /// for decoded dictionary `slot`, borrowing cached [`crate::storage::RetainedFlatDict::entry_hashes`]
    /// when available or computing and charging a query-scoped hash buffer on
    /// [`Self::memory_pool`] for uncached dictionaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the hash
    /// buffer exceeds the query memory pool, or [`DataFusionError::Execution`]
    /// if cancelled, lock-poisoned, or `slot` is out of bounds / non-decoded.
    pub(crate) fn entry_hashes_for_decoded<'a>(
        &self,
        slot: u32,
        values: &'a CachedDecodedVarBinView,
    ) -> DataFusionResult<DictEntryHashes<'a>> {
        if let Some(cached_hashes) = values
            .retained_flat_dict()
            .and_then(crate::storage::file_cache::RetainedFlatDict::entry_hashes)
        {
            return Ok(DictEntryHashes::Borrowed(cached_hashes));
        }
        let slot_idx = slot as usize;
        {
            let guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
            })?;
            if let Some(Some(existing)) = guard.slot_hashes.get(slot_idx) {
                return Ok(DictEntryHashes::Owned(Arc::clone(&existing.hashes)));
            }
            if slot_idx >= guard.dicts.len() {
                return Err(DataFusionError::Execution(format!(
                    "shared dictionary slot {slot} out of bounds"
                )));
            }
        }
        if self
            .cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution(
                "dictionary hash computation cancelled".to_owned(),
            ));
        }
        let len = values.len();
        let hash_bytes = len.checked_mul(size_of::<u64>()).ok_or_else(|| {
            DataFusionError::Execution("dictionary hash buffer size overflow".to_owned())
        })?;
        let hash_res =
            MemoryConsumer::new("VortexAggregateExec[dict_entry_hashes]").register(&self.pool);
        hash_res.try_grow(hash_bytes)?;
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut buf = Vec::with_capacity(len);
        for idx in 0..len {
            if idx.trailing_zeros() >= 12
                && self
                    .cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution(
                    "dictionary hash computation cancelled".to_owned(),
                ));
            }
            buf.push(hasher.hash_bytes(values.bytes_at(idx)));
        }
        let hashes: Arc<[u64]> = Arc::from(buf.into_boxed_slice());
        let mut guard = self.inner.lock().map_err(|_| {
            DataFusionError::Execution("SharedBorrowedDictRegistry lock poisoned".to_owned())
        })?;
        if let Some(Some(existing)) = guard.slot_hashes.get(slot_idx) {
            return Ok(DictEntryHashes::Owned(Arc::clone(&existing.hashes)));
        }
        if slot_idx >= guard.slot_hashes.len() {
            return Err(DataFusionError::Execution(format!(
                "shared dictionary slot {slot} out of bounds"
            )));
        }
        guard.slot_hashes[slot_idx] = Some(ChargedSlotHashes {
            hashes: Arc::clone(&hashes),
            _reservation: hash_res,
        });
        Ok(DictEntryHashes::Owned(hashes))
    }

    /// Returns the number of per-dictionary `Fp128` table builds executed on
    /// this registry.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn fp128_build_count(&self) -> usize {
        self.fp128_build_count.load(AtomicOrdering::Relaxed)
    }

    /// Returns the memory-governed per-entry keyed 128-bit fingerprint table
    /// (`Arc<FlatDictFp128Table>`, `[lo, hi]` per code) for decoded dictionary
    /// `slot`.
    ///
    /// - When `values` is backed by a cache-resident [`crate::storage::RetainedFlatDict`]
    ///   (`Cached` or `CachedNullable`), reads or lazily builds the table
    ///   directly on the owning [`crate::storage::ImmutableFileCache`] entry
    ///   via single-flight coordination, charging the cache's unified byte
    ///   ceiling (with CLOCK eviction) and [`crate::resources::OracleMetadataResources`]
    ///   instead of [`Self::memory_pool`], and bypassing registry slot lookup.
    /// - When `values` is an uncached [`crate::storage::RetainedFlatDict`] or
    ///   a plain `VarBinViewArray`, validates that `slot` is in bounds and
    ///   computes the exact-capacity table once per query via per-slot
    ///   single-flight coordination and [`crate::oracle::vortex_scan::fp128_bytes`]
    ///   (zero 2× conversion copy peak), charging [`Self::memory_pool`] and
    ///   coupling the [`MemoryReservation`] inside the returned `Arc`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving or
    /// allocating the fingerprint table exceeds the governing cache ceiling or
    /// memory pool, or [`DataFusionError::Execution`] if cancelled,
    /// lock-poisoned, or `slot` is out of bounds on the uncached path.
    pub(crate) fn entry_fp128_for_decoded(
        &self,
        slot: u32,
        values: &CachedDecodedVarBinView,
    ) -> DataFusionResult<Arc<crate::storage::file_cache::FlatDictFp128Table>> {
        if let Some(retained) = values.retained_flat_dict()
            && retained.is_cached()
        {
            return retained.entry_fp128(&self.pool, self.cancellation.as_ref());
        }
        let slot_idx = slot as usize;
        loop {
            /// Per-slot single-flight coordination outcome for `Fp128` table construction.
            enum FlightRole {
                /// Registry already holds a cached `Fp128` table for `slot`.
                Hit(Arc<crate::storage::file_cache::FlatDictFp128Table>),
                /// Another worker is currently building `slot`; wait on its gate.
                Wait(Arc<crate::storage::SingleFlightGate>),
                /// This caller owns building and caching `slot` and must signal the gate.
                Lead(Arc<crate::storage::SingleFlightGate>),
            }
            let role = {
                let mut guard = self.inner.lock().map_err(|_| {
                    DataFusionError::Execution(
                        "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                    )
                })?;
                if let Some(Some(existing)) = guard.slot_fp128.get(slot_idx) {
                    FlightRole::Hit(Arc::clone(existing))
                } else if slot_idx >= guard.dicts.len() {
                    return Err(DataFusionError::Execution(format!(
                        "shared dictionary slot {slot} out of bounds"
                    )));
                } else if let Some((_, existing_gate)) =
                    guard.in_flight_fp128.iter().find(|(s, _)| *s == slot)
                {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if self
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        ));
                    }
                    let g = Arc::new(crate::storage::SingleFlightGate::new());
                    guard.in_flight_fp128.push((slot, Arc::clone(&g)));
                    FlightRole::Lead(g)
                }
            };
            match role {
                FlightRole::Hit(fps) => return Ok(fps),
                FlightRole::Wait(gate) => {
                    gate.wait(self.cancellation.as_ref()).map_err(|_| {
                        DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        )
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = Fp128FlightGateGuard {
                        registry: &self.inner,
                        slot,
                        gate,
                    };
                    let fps = if let Some(retained) = values.retained_flat_dict() {
                        let table = retained.entry_fp128(&self.pool, self.cancellation.as_ref())?;
                        #[cfg(test)]
                        self.fp128_build_count.fetch_add(1, AtomicOrdering::Relaxed);
                        table
                    } else {
                        let len = values.len();
                        let fp_bytes = len
                            .checked_mul(size_of::<[u64; 2]>())
                            .and_then(|b| b.checked_add(size_of::<Vec<[u64; 2]>>()))
                            .ok_or_else(|| {
                                DataFusionError::Execution(
                                    "dictionary fp128 buffer size overflow".to_owned(),
                                )
                            })?;
                        let fp_res = MemoryConsumer::new("VortexAggregateExec[dict_entry_fp128]")
                            .register(&self.pool);
                        fp_res.try_grow(fp_bytes)?;
                        let mut buf: Vec<[u64; 2]> = Vec::new();
                        buf.try_reserve_exact(len).map_err(|_| {
                            DataFusionError::ResourcesExhausted(
                                "failed to allocate dictionary fp128 buffer".to_owned(),
                            )
                        })?;
                        #[cfg(test)]
                        self.fp128_build_count.fetch_add(1, AtomicOrdering::Relaxed);
                        for idx in 0..len {
                            if idx.trailing_zeros() >= 12
                                && self
                                    .cancellation
                                    .as_ref()
                                    .is_some_and(CancellationToken::is_cancelled)
                            {
                                return Err(DataFusionError::Execution(
                                    "dictionary fp128 computation cancelled".to_owned(),
                                ));
                            }
                            buf.push(crate::oracle::vortex_scan::fp128_bytes(
                                values.bytes_at(idx),
                            ));
                        }
                        Arc::new(
                            crate::storage::file_cache::FlatDictFp128Table::from_query_pool(
                                buf, fp_bytes, fp_res,
                            ),
                        )
                    };
                    let mut guard = self.inner.lock().map_err(|_| {
                        DataFusionError::Execution(
                            "SharedBorrowedDictRegistry lock poisoned".to_owned(),
                        )
                    })?;
                    if slot_idx >= guard.slot_fp128.len() {
                        return Err(DataFusionError::Execution(format!(
                            "shared dictionary slot {slot} out of bounds"
                        )));
                    }
                    guard.slot_fp128[slot_idx] = Some(Arc::clone(&fps));
                    return Ok(fps);
                }
            }
        }
    }

    /// Returns a cloned snapshot of all currently registered dictionaries.
    ///
    /// Called only on worker dictionary-cache misses (a handful of times per
    /// file, never per row) so workers can resolve borrowed dictionary strings
    /// lock-free during Phase 1.
    pub(crate) fn snapshot(&self) -> Vec<BorrowedDict> {
        self.inner
            .lock()
            .map(|g| g.dicts.iter().map(|(_, v)| v.clone()).collect())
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
        let mixed_compressed =
            state.any_compressed && matches!(state.mode, CompressedDictMode::Mixed);
        let dicts = state.dicts.into_iter().map(|(_, v)| v).collect();
        Ok(Arc::new(SharedBorrowedDicts {
            dicts,
            mixed_compressed,
            #[cfg(test)]
            any_compressed: state.any_compressed,
            _slot_hashes: state.slot_hashes,
            _slot_fp128: state.slot_fp128,
            _reservation: state.reservation,
        }))
    }
}

/// Lock-free Phase 2 holder of all zero-copy borrowed string dictionaries,
/// backed by a single [`MemoryReservation`].
pub(crate) struct SharedBorrowedDicts {
    /// Frozen borrowed dictionaries indexed by `dict_slot`.
    dicts: Vec<BorrowedDict>,
    /// `true` when ingest mixed compressed `OnPair` dictionaries with another
    /// dictionary or non-compressed strings, requiring reconciliation before merge.
    mixed_compressed: bool,
    /// `true` when at least one compressed `OnPair` dictionary was registered.
    #[cfg(test)]
    any_compressed: bool,
    /// Retained charged hash buffers for uncached dictionaries, released when
    /// the last consumer drops [`SharedBorrowedDicts`].
    _slot_hashes: Vec<Option<ChargedSlotHashes>>,
    /// Retained charged keyed 128-bit `Fp128` buffers, released when the last
    /// consumer drops [`SharedBorrowedDicts`].
    _slot_fp128: Vec<Option<Arc<crate::storage::file_cache::FlatDictFp128Table>>>,
    /// Retained memory reservation released when `SharedBorrowedDicts` drops.
    _reservation: MemoryReservation,
}

impl SharedBorrowedDicts {
    /// Returns the slice of borrowed dictionaries indexed by `dict_slot`.
    #[inline]
    pub(crate) fn as_slice(&self) -> &[BorrowedDict] {
        &self.dicts
    }

    /// Returns `true` when Phase 1 mixed compressed `OnPair` dictionaries with
    /// another dictionary or non-compressed strings, requiring reconciliation
    /// before Phase 2.
    #[inline]
    pub(crate) fn has_mixed_compressed(&self) -> bool {
        self.mixed_compressed
    }

    /// Returns `true` when at least one compressed `OnPair` dictionary was registered.
    #[cfg(test)]
    #[inline]
    pub(crate) fn has_any_compressed(&self) -> bool {
        self.any_compressed
    }

    /// Returns the number of registered shared dictionaries.
    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.dicts.len()
    }
}

/// Lazy single-row decoder for materializing compressed `OnPair` [`GermanStr`]
/// keys at output time (or during mixed-dictionary reconciliation).
///
/// Decodes surviving output rows directly from [`CompressedOnPairDict`]'s
/// already-unpacked `(codes, codes_offsets, dict_bytes, dict_offsets)` using a
/// single reusable `Vec<u8>` scratch buffer, with zero `OnPair` re-unpacking.
pub(crate) struct StrOutputDecoder {
    /// First compressed dictionary slot encountered (fast-path lookup hint).
    first_compressed_slot: Option<usize>,
    /// Reusable output scratch buffer for single-entry decompression.
    scratch: Vec<u8>,
}

impl StrOutputDecoder {
    /// Creates a new lazy single-row decoder.
    pub(crate) fn new() -> Self {
        Self::with_capacity(0)
    }

    /// Preallocates the largest decoded entry so token appends never grow
    /// the output scratch beyond its admitted capacity.
    pub(super) fn with_capacity(bytes: usize) -> Self {
        Self {
            first_compressed_slot: None,
            scratch: Vec::with_capacity(bytes),
        }
    }

    /// Resolves `s` to its canonical UTF-8/binary byte slice and passes it to `f`.
    ///
    /// Decoded and inline strings incur zero extra work; inline compressed `OnPair`
    /// handles decode directly from the shared dictionary's `(dict_bytes, dict_offsets)`;
    /// out-of-line compressed `OnPair` references decode only the single referenced
    /// dictionary entry directly from [`CompressedOnPairDict`].
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if a compressed reference points to a
    /// non-compressed slot or contains malformed inline token bytes.
    #[inline]
    pub(crate) fn with_decoded_bytes<R>(
        &mut self,
        store: &StrStore<'_>,
        s: GermanStr,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        if s.is_fp128() && !s.is_fp128_null() {
            let (slot, code) = s.fp128_coords();
            if let BorrowedDict::FrontCodedFingerprints(entry) = &store.dicts[slot] {
                let code_u32 = u32::try_from(code).map_err(|_| {
                    DataFusionError::Execution("fp128 dict code exceeds u32".to_owned())
                })?;
                return entry.with_resolved_entry_bytes(code_u32, f).map_err(|err| {
                    let msg = err.to_string();
                    if msg.contains("ResourcesExhausted")
                        || msg.contains("memory pool exhausted")
                        || msg.contains("Failed to allocate additional")
                    {
                        DataFusionError::ResourcesExhausted(msg)
                    } else {
                        DataFusionError::External(Box::new(err))
                    }
                });
            }
        }
        if !s.is_compressed_ref() {
            return store.try_with_bytes(s, f);
        }
        if s.is_compressed_inline() {
            let slot = if let Some(slot) = self.first_compressed_slot {
                slot
            } else {
                let found = store
                    .dicts
                    .iter()
                    .position(|d| matches!(d, BorrowedDict::Compressed(_)))
                    .ok_or_else(|| {
                        DataFusionError::Execution(
                            "inline compressed GermanStr without any compressed dict in store"
                                .to_owned(),
                        )
                    })?;
                self.first_compressed_slot = Some(found);
                found
            };
            let BorrowedDict::Compressed(comp) = &store.dicts[slot] else {
                unreachable!("first_compressed_slot always points to BorrowedDict::Compressed");
            };
            let (buf, len) = s.inline_bytes();
            self.scratch.clear();
            comp.decode_token_bytes_into(&buf[..len], &mut self.scratch)?;
            return Ok(f(Some(&self.scratch)));
        }
        let (slot, idx) = s.dict_coords();
        let BorrowedDict::Compressed(comp) = &store.dicts[slot] else {
            return Err(DataFusionError::Execution(
                "compressed GermanStr points to non-compressed dict slot".to_owned(),
            ));
        };
        self.scratch.clear();
        comp.decode_row_into(idx, &mut self.scratch);
        Ok(f(Some(&self.scratch)))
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
    /// Frozen or snapshotted borrowed dictionaries indexed by `dict_slot`.
    dicts: &'a [BorrowedDict],
    /// Worker string arena(s) backing arena-allocated `> 12 B` [`GermanStr`]s.
    arenas: StrArenas<'a>,
}

impl<'a> StrStore<'a> {
    /// Creates a Phase 2 store referencing `dicts` and all workers' `arenas`.
    #[inline]
    pub(crate) const fn new(dicts: &'a [BorrowedDict], arenas: &'a [Vec<u8>]) -> Self {
        Self {
            dicts,
            arenas: StrArenas::Multi(arenas),
        }
    }

    /// Creates a zero-allocation Phase 1 store referencing `dicts` and one worker's `arena`.
    #[inline]
    pub(crate) const fn single(dicts: &'a [BorrowedDict], arena: &'a [u8]) -> Self {
        Self {
            dicts,
            arenas: StrArenas::Single(arena),
        }
    }

    /// Visits each non-null composite string in dictionary column order so
    /// output admission can track independent builder capacities.
    ///
    /// # Panics
    /// Composite records must contain the encoded validity mask and all handles.
    pub(super) fn visit_composite_lengths(
        &self,
        key: GermanStr,
        mut visit: impl FnMut(usize, usize),
    ) {
        let (fixed, columns, _) = key.composite_meta();
        let record = self.resolve_out_of_line(key);
        let mask_bytes = if columns <= 8 { 1 } else { 8 };
        let (mask, handles) = record[fixed..].split_at(mask_bytes);
        for (i, handle) in handles.as_chunks::<8>().0.iter().take(columns).enumerate() {
            if mask[i / 8] & (1 << (i % 8)) != 0 {
                visit(
                    i,
                    self.dict_handle_bytes(DictHandle::from_le_bytes(*handle))
                        .len(),
                );
            }
        }
    }

    /// Counts one scalar string's decoded bytes without expanding its payload.
    ///
    /// # Errors
    /// Propagates dictionary resolution failures and malformed compressed references.
    pub(super) fn output_len(&self, key: GermanStr) -> DataFusionResult<usize> {
        if key.is_null() {
            return Ok(0);
        }
        if key.is_compressed_ref() {
            if key.is_compressed_inline() {
                let (buf, len) = key.inline_bytes();
                let dict = self
                    .dicts
                    .iter()
                    .find_map(|d| match d {
                        BorrowedDict::Compressed(dict) => Some(dict),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        DataFusionError::Execution("missing compressed dictionary".into())
                    })?;
                let mut bytes = 0usize;
                dict.visit_tokens(&buf[..len], |token| {
                    bytes = bytes.saturating_add(token.len());
                })?;
                return Ok(bytes);
            }
            let (slot, row) = key.dict_coords();
            let BorrowedDict::Compressed(dict) = &self.dicts[slot] else {
                return Err(DataFusionError::Execution(
                    "missing compressed dictionary".into(),
                ));
            };
            return Ok(dict.decoded_row_len(row));
        }
        if key.is_fp128() {
            return self.try_with_bytes(key, |bytes| bytes.map_or(0, <[u8]>::len));
        }
        Ok(key.len as usize)
    }

    /// Resolves an out-of-line [`GermanStr`] (`len > 12`, keyed `Fp128` dict
    /// ref, compressed token ref, or composite key record) to its backing byte slice.
    #[inline]
    pub(crate) fn resolve_out_of_line(&self, s: GermanStr) -> &'a [u8] {
        debug_assert!(!s.is_inline_or_null());
        if s.is_fp128() {
            let (slot, code) = s.fp128_coords();
            self.dicts[slot].bytes_at(code)
        } else if s.is_dict_ref() {
            let (slot, idx) = s.dict_coords();
            self.dicts[slot].bytes_at(idx)
        } else {
            let (arena_id, offset) = s.arena_coords();
            let len = if s.is_composite_key() {
                s.composite_meta().2
            } else {
                s.len as usize
            };
            match self.arenas {
                StrArenas::Single(buf) => &buf[offset..offset + len],
                StrArenas::Multi(bufs) => &bufs[arena_id][offset..offset + len],
            }
        }
    }

    /// Resolves a non-null [`DictHandle`] to its underlying byte slice.
    #[inline]
    pub(crate) fn dict_handle_bytes(&self, h: DictHandle) -> &'a [u8] {
        self.dicts[h.slot() as usize].bytes_at(h.code() as usize)
    }

    /// Compares two non-null [`DictHandle`] values by semantic string equality.
    ///
    /// Identical `(slot, code)` handles are always equal; distinct handles
    /// always compare exact underlying bytes (never using cross-dictionary
    /// handle inequality, and never assuming same-dictionary uniqueness unless
    /// proven).
    #[inline]
    pub(crate) fn eq_dict_handles(&self, a: DictHandle, b: DictHandle) -> bool {
        if a == b {
            return true;
        }
        self.dict_handle_bytes(a) == self.dict_handle_bytes(b)
    }

    /// Compares two non-null [`DictHandle`] values, allowing O(1) same-slot
    /// inequality ONLY when `unique_same_dict` proves the shared dictionary has
    /// no duplicate entries.
    #[cfg(test)]
    #[inline]
    pub(crate) fn eq_dict_handles_unique(
        &self,
        a: DictHandle,
        b: DictHandle,
        unique_same_dict: bool,
    ) -> bool {
        if a == b {
            return true;
        }
        if unique_same_dict && a.slot() == b.slot() {
            return false;
        }
        self.dict_handle_bytes(a) == self.dict_handle_bytes(b)
    }

    /// Compares two arena-backed composite key [`GermanStr`] records by exact
    /// fixed-field bits, string null-validity mask, and semantic byte equality
    /// of each non-null [`DictHandle`].
    #[inline]
    fn eq_composite(&self, a: GermanStr, b: GermanStr) -> bool {
        let (fixed_bytes, num_strs, _) = a.composite_meta();
        let valid_bytes = if num_strs <= 8 { 1 } else { 8 };
        let header_bytes = fixed_bytes + valid_bytes;
        let ab = self.resolve_out_of_line(a);
        let bb = self.resolve_out_of_line(b);
        if ab[..header_bytes] != bb[..header_bytes] {
            return false;
        }
        let valid_mask = if valid_bytes == 1 {
            u64::from(ab[fixed_bytes])
        } else {
            u64::from_le_bytes([
                ab[fixed_bytes],
                ab[fixed_bytes + 1],
                ab[fixed_bytes + 2],
                ab[fixed_bytes + 3],
                ab[fixed_bytes + 4],
                ab[fixed_bytes + 5],
                ab[fixed_bytes + 6],
                ab[fixed_bytes + 7],
            ])
        };
        for i in 0..num_strs {
            if ((valid_mask >> i) & 1) == 0 {
                continue;
            }
            let off = header_bytes + i * 8;
            let ha = DictHandle::from_le_bytes([
                ab[off],
                ab[off + 1],
                ab[off + 2],
                ab[off + 3],
                ab[off + 4],
                ab[off + 5],
                ab[off + 6],
                ab[off + 7],
            ]);
            let hb = DictHandle::from_le_bytes([
                bb[off],
                bb[off + 1],
                bb[off + 2],
                bb[off + 3],
                bb[off + 4],
                bb[off + 5],
                bb[off + 6],
                bb[off + 7],
            ]);
            if !self.eq_dict_handles(ha, hb) {
                return false;
            }
        }
        true
    }

    /// Fallibly resolves `s` to its `Option<&[u8]>` slice and invokes `f`,
    /// propagating memory-pool exhaustion or corrupt front-coded block errors
    /// instead of suppressing them into `None`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy restart-block
    /// scratch reservation is refused, or [`DataFusionError::External`] if
    /// decoding a front-coded restart block fails.
    #[inline]
    pub(crate) fn try_with_bytes<R>(
        &self,
        s: GermanStr,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        if s.is_null() {
            Ok(f(None))
        } else if s.is_inline_or_null() {
            let (buf, len) = s.inline_bytes();
            Ok(f(Some(&buf[..len])))
        } else if s.is_fp128() {
            let (slot, code) = s.fp128_coords();
            if let BorrowedDict::FrontCodedFingerprints(entry) = &self.dicts[slot] {
                let code_u32 = u32::try_from(code).map_err(|_| {
                    DataFusionError::Execution("fp128 dict code exceeds u32".to_owned())
                })?;
                entry.with_resolved_entry_bytes(code_u32, f).map_err(|err| {
                    let msg = err.to_string();
                    if msg.contains("ResourcesExhausted")
                        || msg.contains("memory pool exhausted")
                        || msg.contains("Failed to allocate additional")
                    {
                        DataFusionError::ResourcesExhausted(msg)
                    } else {
                        DataFusionError::External(Box::new(err))
                    }
                })
            } else {
                Ok(f(Some(self.dicts[slot].bytes_at(code))))
            }
        } else {
            Ok(f(Some(self.resolve_out_of_line(s))))
        }
    }

    /// Invokes `f` with the resolved `Option<&[u8]>` of `s` without heap allocation
    /// for resident dictionaries, or lazily decodes the enclosing restart block for
    /// [`BorrowedDict::FrontCodedFingerprints`].
    ///
    /// # Panics
    ///
    /// Panics if lazy front-coded restart-block resolution fails (corrupt data
    /// or memory-pool refusal), never silently coercing a decode fault into
    /// SQL `NULL`.
    #[inline]
    pub(crate) fn with_bytes<R>(&self, s: GermanStr, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        self.try_with_bytes(s, f)
            .expect("front-coded dictionary entry resolution must not fail silently")
    }

    /// Fallibly returns `true` when `a` and `b` represent identical SQL string
    /// values (treating `NULL == NULL` for grouping equality), propagating
    /// front-coded restart-block decode or memory-pool errors instead of
    /// panicking.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy front-coded
    /// restart-block resolution exceeds the query memory pool, or
    /// [`DataFusionError::External`] if the underlying front-coded block is
    /// corrupt.
    #[inline]
    pub(crate) fn try_eq(&self, a: GermanStr, b: GermanStr) -> DataFusionResult<bool> {
        #[cfg(test)]
        super::partitions::record_str_store_eq_call();
        if a.is_fp128() || b.is_fp128() {
            return self.try_with_bytes(a, |ab| self.try_with_bytes(b, |bb| ab == bb))?;
        }
        if a.len != b.len || a.prefix4 != b.prefix4 {
            return Ok(false);
        }
        if a.is_inline_or_null() {
            return Ok(a.payload == b.payload);
        }
        if a.payload == b.payload {
            return Ok(true);
        }
        if a.is_composite_key() {
            return Ok(self.eq_composite(a, b));
        }
        Ok(self.resolve_out_of_line(a) == self.resolve_out_of_line(b))
    }

    /// Returns `true` when `a` and `b` represent identical SQL string values
    /// (treating `NULL == NULL` for grouping equality).
    ///
    /// # Panics
    ///
    /// Panics if lazy front-coded restart-block resolution fails; fallible
    /// callers should prefer [`Self::try_eq`].
    #[inline]
    pub(crate) fn eq(&self, a: GermanStr, b: GermanStr) -> bool {
        self.try_eq(a, b)
            .expect("front-coded dictionary entry equality resolution must not fail silently")
    }

    /// Fallibly compares two non-null [`GermanStr`] values lexicographically,
    /// checking `prefix4` first, then bytes `4..12` in registers before falling
    /// back to full slice comparison, propagating any lazy front-coded
    /// restart-block decode or memory-pool errors.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy front-coded
    /// restart-block resolution exceeds the query memory pool, or
    /// [`DataFusionError::External`] if the underlying front-coded block is
    /// corrupt.
    #[inline]
    pub(crate) fn try_cmp_non_null(
        &self,
        a: GermanStr,
        b: GermanStr,
    ) -> DataFusionResult<Ordering> {
        debug_assert!(!a.is_null() && !b.is_null());
        if a.is_fp128() || b.is_fp128() {
            if a.is_fp128() && b.is_fp128() && a.len == b.len && a.prefix4 == b.prefix4 {
                return Ok(Ordering::Equal);
            }
            return self.try_with_bytes(a, |ab| {
                self.try_with_bytes(b, |bb| ab.unwrap_or_default().cmp(bb.unwrap_or_default()))
            })?;
        }
        let min_prefix = (a.len.min(b.len) as usize).min(4);
        let p_ord = a.prefix4[..min_prefix].cmp(&b.prefix4[..min_prefix]);
        if p_ord != Ordering::Equal {
            return Ok(p_ord);
        }
        if a.len <= 4 || b.len <= 4 {
            return Ok(a.len.cmp(&b.len));
        }
        if !a.is_inline_or_null() && !b.is_inline_or_null() && a.payload == b.payload {
            return Ok(Ordering::Equal);
        }
        self.try_with_bytes(a, |ab| {
            self.try_with_bytes(b, |bb| {
                let ab = ab.unwrap_or_default();
                let bb = bb.unwrap_or_default();
                let b4 = ab[4].cmp(&bb[4]);
                if b4 != Ordering::Equal {
                    return b4;
                }
                if ab.len() >= 12 && bb.len() >= 12 {
                    let w_a = u64::from_be_bytes([
                        ab[4], ab[5], ab[6], ab[7], ab[8], ab[9], ab[10], ab[11],
                    ]);
                    let w_b = u64::from_be_bytes([
                        bb[4], bb[5], bb[6], bb[7], bb[8], bb[9], bb[10], bb[11],
                    ]);
                    let w_ord = w_a.cmp(&w_b);
                    if w_ord != Ordering::Equal {
                        return w_ord;
                    }
                    return ab[12..].cmp(&bb[12..]);
                }
                ab[4..].cmp(&bb[4..])
            })
        })?
    }

    /// Compares two non-null [`GermanStr`] values lexicographically, checking
    /// `prefix4` first, then bytes `4..12` in registers before falling back to
    /// full slice comparison so common-prefix URLs (`"http://"`, `"https://"`)
    /// diverge without a `libc::memcmp` call.
    ///
    /// # Panics
    ///
    /// Panics if lazy front-coded restart-block resolution fails; fallible
    /// callers should prefer [`Self::try_cmp_non_null`].
    #[inline]
    pub(crate) fn cmp_non_null(&self, a: GermanStr, b: GermanStr) -> Ordering {
        self.try_cmp_non_null(a, b)
            .expect("front-coded dictionary entry comparison resolution must not fail silently")
    }

    /// Hashes `s` with `hasher`, returning [`STR_NULL_HASH`] for SQL `NULL`.
    #[inline]
    pub(crate) fn hash_with(&self, s: GermanStr, hasher: &LocalByteHasher) -> u64 {
        self.with_bytes(s, |opt| {
            #[cfg(test)]
            if let Some(b) = opt {
                super::partitions::record_merge_string_bytes_hashed(b.len());
            }
            hash_opt_bytes(hasher, opt)
        })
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

/// Computes the low 64 bits of the canonical keyed 128-bit `Fp128` fingerprint
/// for `bytes`, returning [`STR_NULL_HASH`] for `None` so non-dictionary and
/// re-decoded `FixedPlusStr` strings route identically to dictionary-encoded
/// `Fp128` keys.
#[inline]
#[must_use]
pub(crate) fn fp128_opt_lo(bytes: Option<&[u8]>) -> u64 {
    match bytes {
        Some(b) => crate::oracle::vortex_scan::fp128_bytes(b)[0],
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

pub(crate) use crate::oracle::hash_partition::table_hash;

#[cfg(test)]
pub(super) mod tests {
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::session::VortexSession;

    use super::*;

    /// Compresses `vals` into an `OnPair` array and unpacks it as a
    /// [`CompressedOnPairDict`] fixture for unit tests.
    ///
    /// # Panics
    ///
    /// Panics if `OnPair` compression or [`CompressedOnPairDict::try_new`] fails.
    pub(in super::super) fn make_onpair_dict(vals: &[Option<&str>]) -> CompressedOnPairDict {
        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();
        let vbv = VarBinViewArray::from_iter_nullable_str(vals.iter().copied()).into_array();
        let onpair =
            vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
                .expect("onpair compress");
        CompressedOnPairDict::try_new(&onpair, &mut ctx)
            .expect("try_new succeeds")
            .expect("array is OnPair")
    }

    /// Verifies [`CompressedOnPairDict::decode_row_into_arena`] matches
    /// [`CompressedOnPairDict::decode_row_into`] across empty, inline (`<= 12 B`),
    /// and out-of-line (`> 12 B`) strings without reallocating a pre-reserved arena.
    ///
    /// # Panics
    ///
    /// Panics if any decoded byte slice or arena capacity invariant fails.
    #[test]
    fn decode_row_into_arena_matches_decode_row_into_without_realloc() {
        let mut owned: Vec<String> = vec![
            String::new(),
            "a".to_owned(),
            "short-12byte".to_owned(),
            "thirteen-byte".to_owned(),
            "https://www.example.org/articles/2026/04/deep-path?query=1&lang=en".to_owned(),
        ];
        for i in 0..64 {
            owned.push(format!(
                "https://www.domain-{:02}.example.org/items/{i:04}/detail?src=home",
                i % 7
            ));
        }
        let refs: Vec<Option<&str>> = owned.iter().map(|s| Some(s.as_str())).collect();
        let dict = make_onpair_dict(&refs);

        let mut reserve_bytes = 0usize;
        let mut has_inline = false;
        for (row, expected) in owned.iter().enumerate() {
            let len = dict.decoded_row_len(row);
            assert_eq!(len, expected.len(), "decoded_row_len mismatch at row {row}");
            if len > INLINE_STR_MAX {
                reserve_bytes = reserve_bytes.saturating_add(len);
            } else if len > 0 {
                has_inline = true;
            }
        }
        if has_inline {
            reserve_bytes = reserve_bytes.saturating_add(INLINE_STR_MAX);
        }

        let mut arena = StrArena::new();
        arena.reserve(reserve_bytes);
        let initial_cap = arena.allocated_bytes();
        let mut handles = Vec::with_capacity(dict.len());

        for (row, expected) in owned.iter().enumerate() {
            let before_len = arena.len();
            let gs = dict.decode_row_into_arena(row, &mut arena);
            if expected.is_empty() {
                assert!(gs.is_empty_non_null());
                assert_eq!(arena.len(), before_len);
            } else if expected.len() <= INLINE_STR_MAX {
                assert!(gs.is_inline_or_null());
                assert_eq!(arena.len(), before_len);
            } else {
                assert!(!gs.is_inline_or_null());
                assert_eq!(arena.len(), before_len + expected.len());
            }
            handles.push(gs);
        }
        assert_eq!(
            arena.allocated_bytes(),
            initial_cap,
            "pre-reserved arena must not reallocate during decode_row_into_arena"
        );

        let store = StrStore::single(&[], arena.as_slice());
        let mut scratch = Vec::new();
        for (row, &gs) in handles.iter().enumerate() {
            scratch.clear();
            dict.decode_row_into(row, &mut scratch);
            store.with_bytes(gs, |resolved| {
                assert_eq!(
                    resolved,
                    Some(scratch.as_slice()),
                    "arena-decoded string must match decode_row_into at row {row}"
                );
            });
        }
    }

    /// Verifies that heterogeneous local `OnPair` dictionaries sharing equal
    /// strings merge accurately, skip speculative compressed registration
    /// (zero `redecode_dirty_workers`) on hot queries once canonical decoded
    /// [`CachedDecodedVarBinView`] entries are cached in [`DecodedOnPairCache`],
    /// and do not double-charge the query [`MemoryPool`] when cache-charged.
    ///
    /// # Panics
    ///
    /// Panics if `OnPair` compression, dictionary registration, pool charge
    /// checks, or string equality checks fail.
    #[test]
    fn shared_borrowed_dict_registry_cached_decoded_skips_redecode_on_heterogeneous_onpair() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;
        use vortex::array::buffer::BufferHandle;
        use vortex::array::validity::Validity;
        use vortex_onpair::OnPairArraySlotsExt as _;

        let session = VortexSession::empty();
        vortex_onpair::initialize(&session);
        let mut ctx = session.create_execution_ctx();

        let tag_onpair = |source: &VortexArrayRef,
                          path_hash: [u8; 32],
                          base_offset: u64,
                          ctx: &mut ExecutionCtx| {
            let view = source.as_opt::<OnPair>().expect("onpair");
            let mut cursor = base_offset;
            let mut next_tagged = |bytes: &[u8]| -> ByteBuffer {
                let owned = ByteBuffer::copy_from(bytes);
                let alignment = owned.alignment();
                let off = cursor;
                cursor = cursor.saturating_add(bytes.len() as u64 + 64);
                let origin = crate::storage::StorageOrigin {
                    path_hash,
                    file_offset: off,
                    base_ptr: owned.as_ptr().addr(),
                    base_len: owned.len(),
                };
                ByteBuffer::from_external_owner(
                    crate::storage::SegmentExternalOwner::from_byte_buffer(owned, origin),
                    alignment,
                )
            };
            let dict_bytes = BufferHandle::new_host(next_tagged(view.dict_bytes().as_slice()));
            let mut tag_prim = |child: &VortexArrayRef| -> VortexArrayRef {
                let prim = child
                    .clone()
                    .execute::<PrimitiveArray>(ctx)
                    .expect("prim child");
                let tagged = next_tagged(prim.buffer_handle().as_host().as_slice());
                PrimitiveArray::from_byte_buffer(tagged, prim.ptype(), Validity::NonNullable)
                    .into_array()
            };
            OnPair::try_new(
                view.dtype().clone(),
                dict_bytes,
                tag_prim(view.dict_offsets()),
                tag_prim(view.codes()),
                tag_prim(view.codes_offsets()),
                tag_prim(view.uncompressed_lengths()),
                Validity::NonNullable,
            )
            .expect("rebuild tagged onpair")
            .into_array()
        };

        let shared_url = "https://common.wyrd.example.com/shared/analytics/path?id=42";
        let mut rows_a: Vec<String> = (0..64)
            .map(|i| format!("https://alpha-corpus-{i:02}.example.org/segment/alpha/{i}"))
            .collect();
        rows_a.push(shared_url.to_owned());

        let mut rows_b: Vec<String> = (0..64)
            .map(|i| format!("https://omega-corpus-{i:02}.different.net/bucket/omega/{i}"))
            .collect();
        rows_b.push(shared_url.to_owned());

        let vbv_a = VarBinViewArray::from_iter_str(rows_a.iter().map(String::as_str)).into_array();
        let vbv_b = VarBinViewArray::from_iter_str(rows_b.iter().map(String::as_str)).into_array();
        let raw_a =
            vortex_onpair::onpair_compress(&vbv_a, vortex_onpair::Config::default(), &mut ctx)
                .expect("compress onpair_a");
        let raw_b =
            vortex_onpair::onpair_compress(&vbv_b, vortex_onpair::Config::default(), &mut ctx)
                .expect("compress onpair_b");

        let tenant = *blake3::hash(b"tenants/t1/hits/00001.vortex").as_bytes();
        let onpair_a = tag_onpair(&raw_a, tenant, 4096, &mut ctx);
        let onpair_b = tag_onpair(&raw_b, tenant, 1_048_576, &mut ctx);

        let oracle = crate::resources::OracleResources::for_test();
        let cache = Arc::new(DecodedOnPairCache::new(
            16 * 1024 * 1024,
            Some(oracle.metadata()),
        ));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));

        // Cold query: onpair_a registers compressed, onpair_b forces Mixed and
        // populates Decoded entries in DecodedOnPairCache.
        let reg_cold =
            SharedBorrowedDictRegistry::with_onpair_cache(&pool, true, Some(Arc::clone(&cache)));
        assert!(
            reg_cold
                .get_or_try_build_compressed(&onpair_a, &mut ctx)
                .expect("cold comp a")
                .is_some()
        );
        assert!(
            reg_cold
                .get_or_try_build_compressed(&onpair_b, &mut ctx)
                .expect("cold comp b")
                .is_none(),
            "heterogeneous onpair_b must reject compressed mode"
        );
        let (_, dec_b_cold) = reg_cold
            .get_or_decode_varbinview(&onpair_b, &mut ctx)
            .expect("cold decode b");
        let (_, dec_a_cold) = reg_cold
            .get_or_decode_varbinview(&onpair_a, &mut ctx)
            .expect("cold decode a");
        assert!(dec_a_cold.is_cache_charged());
        assert!(dec_b_cold.is_cache_charged());
        assert_eq!(
            pool.reserved(),
            0,
            "cache-charged decoded dicts must not double-charge query MemoryPool"
        );
        let frozen_cold = reg_cold.freeze().expect("freeze cold registry");
        assert!(
            frozen_cold.has_mixed_compressed(),
            "cold query had dirty compressed slot"
        );
        assert!(cache.peek_decoded(&onpair_a));
        assert!(cache.peek_decoded(&onpair_b));

        // Hot query: fresh registry with allow_compressed_onpair = true sees
        // peek_decoded == true on first access, skips compressed mode entirely,
        // hits cached Arc<CachedDecodedVarBinView>s, and requires zero redecode_dirty_workers.
        let reg_hot =
            SharedBorrowedDictRegistry::with_onpair_cache(&pool, true, Some(Arc::clone(&cache)));
        assert!(
            reg_hot
                .get_or_try_build_compressed(&onpair_a, &mut ctx)
                .expect("hot comp a")
                .is_none(),
            "cached decoded entry must fast-skip compressed registration"
        );
        assert!(
            !reg_hot.allow_compressed(),
            "registry must immediately disable compressed mode"
        );
        let (slot_a, dec_a_hot) = reg_hot
            .get_or_decode_varbinview(&onpair_a, &mut ctx)
            .expect("hot decode a");
        let (slot_b, dec_b_hot) = reg_hot
            .get_or_decode_varbinview(&onpair_b, &mut ctx)
            .expect("hot decode b");
        assert!(
            Arc::ptr_eq(&dec_a_cold, &dec_a_hot),
            "onpair_a must hit Decoded cache"
        );
        assert!(
            Arc::ptr_eq(&dec_b_cold, &dec_b_hot),
            "onpair_b must hit Decoded cache"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "hot query borrowing cache-charged decoded dicts must not double-charge query MemoryPool"
        );

        let frozen = reg_hot.freeze().expect("freeze hot registry");
        assert!(
            !frozen.has_mixed_compressed(),
            "hot query must require zero redecode_dirty_workers"
        );
        assert!(
            !frozen.has_any_compressed(),
            "hot query must register zero compressed slots"
        );
        let store = StrStore::single(frozen.as_slice(), &[]);
        let shared_idx = rows_a.len() - 1;
        let gs_a = GermanStr::from_dict_entry(
            varbinview_bytes_at(&dec_a_hot, shared_idx),
            slot_a,
            u32::try_from(shared_idx).expect("fits u32"),
        );
        let gs_b = GermanStr::from_dict_entry(
            varbinview_bytes_at(&dec_b_hot, shared_idx),
            slot_b,
            u32::try_from(shared_idx).expect("fits u32"),
        );
        assert!(
            store.eq(gs_a, gs_b),
            "equal strings across heterogeneous OnPair dicts must compare equal"
        );

        // Uncached origin-free dictionary MUST charge the query MemoryPool.
        let reg_uncached =
            SharedBorrowedDictRegistry::with_onpair_cache(&pool, false, Some(Arc::clone(&cache)));
        let (_, dec_uncached) = reg_uncached
            .get_or_decode_varbinview(&raw_a, &mut ctx)
            .expect("uncached decode");
        assert!(!dec_uncached.is_cache_charged());
        assert_eq!(
            pool.reserved(),
            dec_uncached.retained_bytes(),
            "uncached decoded dict must charge query MemoryPool"
        );
    }
}
