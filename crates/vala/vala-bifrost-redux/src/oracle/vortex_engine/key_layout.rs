//! Seven orthogonal width-driven physical key layouts for `GROUP BY` execution.
//!
//! [`KeyLayout`] selects the narrowest physical key representation strictly
//! from the key columns' types and bit widths:
//!
//! 1. [`KeyLayout::Empty`] — global aggregation (0 keys).
//! 2. [`KeyLayout::FixedU32`] — packed fixed-width keys fitting in `<= 32` bits.
//! 3. [`KeyLayout::FixedU64`] — packed fixed-width keys fitting in `33..=64` bits.
//! 4. [`KeyLayout::FixedU128`] — packed fixed-width keys fitting in `65..=128` bits.
//! 5. [`KeyLayout::GermanStr`] — single UTF-8/binary key as 16-byte [`GermanStr`].
//! 6. [`KeyLayout::FixedPlusStr`] — fixed-width key(s) fitting in `u64`
//!    (32-byte carried-hash [`CompactFixed64StrKey`]) or `u128` (48-byte
//!    `(u128, HashedGermanStr)`) plus one [`GermanStr`] key, with column-order
//!    normalization and structural separation of `NULL` vs `""`.
//! 7. [`KeyLayout::RowBytes`] — arbitrary multi-column or wide fallback encoded
//!    via Arrow [`RowConverter`] into [`GermanStr`].

use std::sync::Arc;

use arrow::array::{
    Array as _, ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanBuilder, LargeBinaryBuilder,
    LargeStringBuilder, PrimitiveBuilder, StringBuilder, StringViewBuilder,
};
use arrow::datatypes::{
    ArrowPrimitiveType, DataType, Date32Type, Date64Type, FieldRef, Float32Type, Float64Type,
    Int8Type, Int16Type, Int32Type, Int64Type, TimeUnit, TimestampMicrosecondType,
    TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use arrow::row::{RowConverter, SortField};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use vortex::array::IntoArray as _;
use vortex::array::arrays::ConstantArray;
use vortex::arrow::ExecuteArrowExt as _;

use super::german_str::{
    DictHandle, GermanStr, HashedGermanStr, StrArena, StrComparisonScratch, StrOutputDecoder,
    StrStore, fp128_opt_lo, hash_opt_bytes, mix_u128,
};
use super::top_k::BorrowedSortVal;
use super::vector::{
    DecodedSegment, DictValuesCache, PackColMode, VortexColumn, pack_fixed_col_into_u128,
};
use crate::storage::dictionary::hash::mix_u64;

/// Orthogonal group-key trait shared by ingest, merge, and `COUNT(DISTINCT)`
/// engines.
pub trait GroupKey: Copy + Send + Sync + 'static {
    /// Whether `MergeTable<Self>` should store a side `hashes: Vec<u64>` array
    /// for hash-guarded key equality checks.
    ///
    /// `false` for fixed-width integer keys (`u32`, `u64`, `u128`) and keys
    /// carrying their 64-bit hash inline. `true` for unhashed variable-length
    /// string keys.
    const STORES_HASH: bool = false;

    /// Whether recomputing [`Self::hash_key`] in registers (or reading an
    /// inline-stored hash field) is cheaper than allocating, writing, and
    /// reading side `Vec<u64>` hash buffers across radix scatter and merge
    /// table growth.
    ///
    /// `true` for fixed-width integer keys (`()`, `u32`, `u64`, `u128`) and
    /// keys that embed their 64-bit hash inline (`HashedGermanStr`,
    /// `(u128, HashedGermanStr)`). `false` for variable-length byte keys whose
    /// `hash_key` hashes byte slices in memory.
    const CHEAP_REHASH: bool = false;

    /// Zero/placeholder key value used to initialize fixed-size stack SWWC
    /// staging buffers without `unsafe`.
    const ZERO: Self;

    /// Variable-width payload whose decoded size must be admitted before emission.
    fn output_string(self) -> Option<GermanStr> {
        None
    }

    /// Computes the 64-bit hash of `self` using `store` and `hasher`.
    fn hash_key(self, store: &StrStore<'_>, hasher: &LocalByteHasher) -> u64;

    /// Fallibly returns `true` when `self` and `other` represent the same SQL
    /// group key, reusing `scratch` across repeated comparisons.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy front-coded
    /// restart-block scratch reservation is refused, or
    /// [`DataFusionError::External`] if decoding a front-coded block fails.
    fn try_eq_key(
        self,
        other: Self,
        store: &StrStore<'_>,
        scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool>;

    /// Tags any ingest local arena reference inside `self` with `worker_idx`.
    #[must_use]
    fn tag_arena_id(self, worker_idx: u16) -> Self;

    /// Masks off any inline aggregate payload bits packed into the unused high
    /// bits of `self`.
    ///
    /// Identity for all key types except `u128` when inline payload packing is
    /// active (`key_mask != u128::MAX`).
    #[inline]
    #[must_use]
    fn mask_key(self, _key_mask: u128) -> Self {
        self
    }

    /// Returns the raw 128-bit representation of `self` for extracting inline
    /// aggregate payload bits when `Self = u128`, or `0` for all other key types.
    #[inline]
    fn as_u128_raw(self) -> u128 {
        0
    }

    /// Writes this key in fixed-width little-endian binary form to a spill run.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error returned by `out`.
    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()>;

    /// Reads one key in fixed-width little-endian binary form from a spill run.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error returned by `inp`.
    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self>;

    /// Decodes any compressed `OnPair` [`GermanStr`] inside `self` to canonical
    /// UTF-8 in `arena` (tagged with `arena_id`) and recomputes its 64-bit hash.
    ///
    /// Returns `(redecoded_key, new_hash, was_compressed)`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if single-row `OnPair` decoding fails.
    #[inline]
    fn redecode_compressed(
        self,
        _store: &StrStore<'_>,
        _decoder: &mut StrOutputDecoder,
        _arena: &mut StrArena,
        _arena_id: u16,
        _hasher: &LocalByteHasher,
    ) -> DataFusionResult<(Self, u64, bool)> {
        Ok((self, 0, false))
    }
}

/// Fallibly probes `table` at `th` for `key` matching `hashes` (when provided)
/// and [`GroupKey::try_eq_key`], reusing `scratch` across repeated probes and
/// returning any front-coded resolution error before insertion.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if lazy front-coded
/// restart-block scratch reservation is refused, or
/// [`DataFusionError::External`] if decoding a front-coded block fails.
#[inline]
pub(crate) fn try_find_group_key<K: GroupKey>(
    table: &FlatTagTable<u32>,
    th: u64,
    key: K,
    keys: &[K],
    hashes: Option<(&[u64], u64)>,
    store: &StrStore<'_>,
    scratch: &mut StrComparisonScratch,
) -> DataFusionResult<Option<usize>> {
    let mut eq_err: Option<DataFusionError> = None;
    let found = table.find(th, |&slot| {
        if eq_err.is_some() {
            return false;
        }
        let s = slot as usize;
        if let Some((hashes_ref, hash)) = hashes
            && hashes_ref[s] != hash
        {
            return false;
        }
        match keys[s].try_eq_key(key, store, scratch) {
            Ok(eq) => eq,
            Err(err) => {
                eq_err = Some(err);
                false
            }
        }
    });
    if let Some(err) = eq_err {
        return Err(err);
    }
    Ok(found.map(|&slot| slot as usize))
}

/// Decodes a single [`HashedGermanStr`] to canonical UTF-8 in `arena` when it
/// references a compressed `OnPair` dictionary entry.
///
/// Returns `(redecoded, was_compressed)`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if single-row `OnPair` decoding fails.
#[inline]
pub(crate) fn redecode_hashed_german_str(
    v: HashedGermanStr,
    store: &StrStore<'_>,
    decoder: &mut StrOutputDecoder,
    arena: &mut StrArena,
    arena_id: u16,
    hasher: &LocalByteHasher,
) -> DataFusionResult<(HashedGermanStr, bool)> {
    if !v.str.is_compressed_ref() {
        return Ok((v, false));
    }
    let (new_gs, new_hash) = decoder.with_decoded_bytes(store, v.str, |opt| {
        let gs = GermanStr::from_opt_bytes_in_arena(opt, arena).with_arena_id(arena_id);
        let h = hash_opt_bytes(hasher, opt);
        (gs, h)
    })?;
    Ok((HashedGermanStr::new(new_gs, new_hash), true))
}

impl GroupKey for () {
    const CHEAP_REHASH: bool = true;
    const ZERO: Self = ();
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        0
    }
    #[inline]
    fn try_eq_key(
        self,
        _other: Self,
        _store: &StrStore<'_>,
        _scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        Ok(true)
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {}
    #[inline]
    fn write_spill_bytes(self, _out: &mut impl std::io::Write) -> std::io::Result<()> {
        Ok(())
    }
    #[inline]
    fn read_spill_bytes(_inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        Ok(())
    }
}

impl GroupKey for u32 {
    const CHEAP_REHASH: bool = true;
    const ZERO: Self = 0;
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(u64::from(self))
    }
    #[inline]
    fn try_eq_key(
        self,
        other: Self,
        _store: &StrStore<'_>,
        _scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        Ok(self == other)
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
    #[inline]
    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.to_le_bytes())
    }
    #[inline]
    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut buf = [0u8; 4];
        inp.read_exact(&mut buf)?;
        Ok(Self::from_le_bytes(buf))
    }
}

impl GroupKey for u64 {
    const CHEAP_REHASH: bool = true;
    const ZERO: Self = 0;
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self)
    }
    #[inline]
    fn try_eq_key(
        self,
        other: Self,
        _store: &StrStore<'_>,
        _scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        Ok(self == other)
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
    #[inline]
    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.to_le_bytes())
    }
    #[inline]
    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut buf = [0u8; 8];
        inp.read_exact(&mut buf)?;
        Ok(Self::from_le_bytes(buf))
    }
}

impl GroupKey for u128 {
    const CHEAP_REHASH: bool = true;
    const ZERO: Self = 0;
    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u128(self)
    }
    #[inline]
    fn try_eq_key(
        self,
        other: Self,
        _store: &StrStore<'_>,
        _scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        Ok(self == other)
    }
    #[inline]
    fn tag_arena_id(self, _worker_idx: u16) -> Self {
        self
    }
    #[inline]
    fn mask_key(self, key_mask: u128) -> Self {
        self & key_mask
    }
    #[inline]
    fn as_u128_raw(self) -> u128 {
        self
    }
    #[inline]
    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.to_le_bytes())
    }
    #[inline]
    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut buf = [0u8; 16];
        inp.read_exact(&mut buf)?;
        Ok(Self::from_le_bytes(buf))
    }
}

impl GroupKey for HashedGermanStr {
    /// Exposes the borrowed string without constructing output keys.
    fn output_string(self) -> Option<GermanStr> {
        Some(self.str)
    }

    const STORES_HASH: bool = false;
    const CHEAP_REHASH: bool = true;
    const ZERO: Self = Self {
        str: GermanStr::NULL,
        hash: 0,
    };

    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        self.hash
    }
    #[inline]
    fn try_eq_key(
        self,
        other: Self,
        store: &StrStore<'_>,
        scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        if self.hash != other.hash {
            return Ok(false);
        }
        store.try_eq_with_scratch(self.str, other.str, &mut scratch.left, &mut scratch.right)
    }
    #[inline]
    fn tag_arena_id(self, worker_idx: u16) -> Self {
        self.with_arena_id(worker_idx)
    }
    #[inline]
    fn redecode_compressed(
        self,
        store: &StrStore<'_>,
        decoder: &mut StrOutputDecoder,
        arena: &mut StrArena,
        arena_id: u16,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<(Self, u64, bool)> {
        let (new_v, changed) =
            redecode_hashed_german_str(self, store, decoder, arena, arena_id, hasher)?;
        Ok((new_v, new_v.hash, changed))
    }
    #[inline]
    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let (lo, hi) = self.str.to_u64_pair();
        out.write_all(&lo.to_le_bytes())?;
        out.write_all(&hi.to_le_bytes())?;
        out.write_all(&self.hash.to_le_bytes())
    }
    #[inline]
    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut buf = [0u8; 24];
        inp.read_exact(&mut buf)?;
        let lo = u64::from_le_bytes(buf[0..8].try_into().expect("8 bytes"));
        let hi = u64::from_le_bytes(buf[8..16].try_into().expect("8 bytes"));
        let hash = u64::from_le_bytes(buf[16..24].try_into().expect("8 bytes"));
        Ok(Self {
            str: GermanStr::from_u64_pair(lo, hi),
            hash,
        })
    }
}

/// Compact 32-byte `FixedPlusStr` scatter/merge key for fixed-width key(s)
/// fitting in `<= 64` bits (such as `CounterID` or non-null `UserID`) paired
/// with a 16-byte [`GermanStr`] handle and its precomputed 8-byte string hash.
///
/// Reduces scatter and radix-merge key bandwidth relative to the 48-byte
/// `(u128, HashedGermanStr)` wide fallback while carrying the precomputed
/// string hash inline (`CHEAP_REHASH = true`, `STORES_HASH = false`) so
/// scatter and merge never rehash string bytes through `StrStore::hash_with`,
/// eliminate side hash scratch arrays, and preserve cached-hash fast-reject
/// alongside exact byte-level collision equality.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompactFixed64StrKey {
    /// Packed fixed-width key bits (`total_bits <= 64`).
    pub(crate) fixed: u64,
    /// Precomputed 64-bit hash of [`Self::str`], carried inline to avoid
    /// string-byte rehashing during scatter and merge.
    pub(crate) str_hash: u64,
    /// Compact 16-byte string handle (inline, dict-borrowed, or arena-backed).
    pub(crate) str: GermanStr,
}

const _: () = assert!(size_of::<CompactFixed64StrKey>() <= 32);
const _: () = assert!(size_of::<CompactFixed64StrKey>() < size_of::<(u128, HashedGermanStr)>());

impl CompactFixed64StrKey {
    /// Creates a new [`CompactFixed64StrKey`] from packed 64-bit `fixed` bits,
    /// a 16-byte [`GermanStr`] handle, and its precomputed 64-bit `str_hash`.
    #[inline]
    #[must_use]
    pub(crate) const fn new(fixed: u64, str: GermanStr, str_hash: u64) -> Self {
        Self {
            fixed,
            str_hash,
            str,
        }
    }
}

impl GroupKey for CompactFixed64StrKey {
    /// Exposes the borrowed string without constructing output keys.
    fn output_string(self) -> Option<GermanStr> {
        Some(self.str)
    }

    const STORES_HASH: bool = false;
    const CHEAP_REHASH: bool = true;
    const ZERO: Self = Self {
        fixed: 0,
        str_hash: 0,
        str: GermanStr::NULL,
    };

    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u64(self.fixed) ^ self.str_hash.rotate_left(17)
    }

    #[inline]
    fn try_eq_key(
        self,
        other: Self,
        store: &StrStore<'_>,
        scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        if self.fixed != other.fixed || self.str_hash != other.str_hash {
            return Ok(false);
        }
        if self.str.is_fp128() && other.str.is_fp128() {
            return Ok(self.str.fp128_hi() == other.str.fp128_hi()
                && self.str.is_fp128_null() == other.str.is_fp128_null());
        }
        store.try_eq_with_scratch(self.str, other.str, &mut scratch.left, &mut scratch.right)
    }

    #[inline]
    fn tag_arena_id(self, worker_idx: u16) -> Self {
        Self {
            fixed: self.fixed,
            str_hash: self.str_hash,
            str: self.str.with_arena_id(worker_idx),
        }
    }

    #[inline]
    fn redecode_compressed(
        self,
        store: &StrStore<'_>,
        decoder: &mut StrOutputDecoder,
        arena: &mut StrArena,
        arena_id: u16,
        _hasher: &LocalByteHasher,
    ) -> DataFusionResult<(Self, u64, bool)> {
        if !self.str.is_compressed_ref() {
            return Ok((self, 0, false));
        }
        let (new_gs, new_str_hash) = decoder.with_decoded_bytes(store, self.str, |opt| {
            let gs = GermanStr::from_opt_bytes_in_arena(opt, arena).with_arena_id(arena_id);
            let h = fp128_opt_lo(opt);
            (gs, h)
        })?;
        let h = mix_u64(self.fixed) ^ new_str_hash.rotate_left(17);
        Ok((Self::new(self.fixed, new_gs, new_str_hash), h, true))
    }

    #[inline]
    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let (lo, hi) = self.str.to_u64_pair();
        out.write_all(&self.fixed.to_le_bytes())?;
        out.write_all(&self.str_hash.to_le_bytes())?;
        out.write_all(&lo.to_le_bytes())?;
        out.write_all(&hi.to_le_bytes())
    }

    #[inline]
    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut buf = [0u8; 32];
        inp.read_exact(&mut buf)?;
        let fixed = u64::from_le_bytes(buf[0..8].try_into().expect("8 bytes"));
        let str_hash = u64::from_le_bytes(buf[8..16].try_into().expect("8 bytes"));
        let lo = u64::from_le_bytes(buf[16..24].try_into().expect("8 bytes"));
        let hi = u64::from_le_bytes(buf[24..32].try_into().expect("8 bytes"));
        Ok(Self::new(fixed, GermanStr::from_u64_pair(lo, hi), str_hash))
    }
}

impl GroupKey for (u128, HashedGermanStr) {
    /// Exposes the borrowed string without constructing output keys.
    fn output_string(self) -> Option<GermanStr> {
        Some(self.1.str)
    }

    const STORES_HASH: bool = false;
    const CHEAP_REHASH: bool = true;
    const ZERO: Self = (
        0,
        HashedGermanStr {
            str: GermanStr::NULL,
            hash: 0,
        },
    );

    #[inline]
    fn hash_key(self, _store: &StrStore<'_>, _hasher: &LocalByteHasher) -> u64 {
        mix_u128(self.0) ^ self.1.hash.rotate_left(17)
    }
    #[inline]
    fn try_eq_key(
        self,
        other: Self,
        store: &StrStore<'_>,
        scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        if self.0 != other.0 || self.1.hash != other.1.hash {
            return Ok(false);
        }
        if self.1.str.is_fp128() && other.1.str.is_fp128() {
            return Ok(self.1.str.fp128_hi() == other.1.str.fp128_hi()
                && self.1.str.is_fp128_null() == other.1.str.is_fp128_null());
        }
        store.try_eq_with_scratch(
            self.1.str,
            other.1.str,
            &mut scratch.left,
            &mut scratch.right,
        )
    }
    #[inline]
    fn tag_arena_id(self, worker_idx: u16) -> Self {
        (self.0, self.1.with_arena_id(worker_idx))
    }
    #[inline]
    fn redecode_compressed(
        self,
        store: &StrStore<'_>,
        decoder: &mut StrOutputDecoder,
        arena: &mut StrArena,
        arena_id: u16,
        _hasher: &LocalByteHasher,
    ) -> DataFusionResult<(Self, u64, bool)> {
        if !self.1.str.is_compressed_ref() {
            return Ok((self, 0, false));
        }
        let (new_gs, new_str_hash) = decoder.with_decoded_bytes(store, self.1.str, |opt| {
            let gs = GermanStr::from_opt_bytes_in_arena(opt, arena).with_arena_id(arena_id);
            let h = fp128_opt_lo(opt);
            (gs, h)
        })?;
        let h = mix_u128(self.0) ^ new_str_hash.rotate_left(17);
        Ok((
            (self.0, HashedGermanStr::new(new_gs, new_str_hash)),
            h,
            true,
        ))
    }

    #[inline]
    fn write_spill_bytes(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.0.to_le_bytes())?;
        self.1.write_spill_bytes(out)
    }

    #[inline]
    fn read_spill_bytes(inp: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut buf = [0u8; 16];
        inp.read_exact(&mut buf)?;
        let lo128 = u128::from_le_bytes(buf);
        let s = HashedGermanStr::read_spill_bytes(inp)?;
        Ok((lo128, s))
    }
}

/// Describes one fixed-width key column packed into a `u32`, `u64`, or `u128`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FixedKeyCol {
    /// Column index inside the scan's needed-column projection.
    pub(crate) proj_col: usize,
    /// Arrow data type of this key column.
    pub(crate) data_type: DataType,
    /// Whether this column may contain SQL `NULL`.
    pub(crate) nullable: bool,
    /// Starting bit offset of the value bits in the packed integer.
    pub(crate) bit_offset: u8,
    /// Number of value bits (`1`, `8`, `16`, `32`, or `64`).
    pub(crate) bit_width: u8,
    /// Bit position of the validity flag (`1` = non-null, `0` = null), when `nullable`.
    pub(crate) null_bit: Option<u8>,
}

/// Bit-packed layout for 1 or more fixed-width key columns fitting in `u32`/`u64`/`u128`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FixedKeySchema {
    /// Packed columns in output order.
    pub(crate) cols: Vec<FixedKeyCol>,
    /// Total bits consumed (including nullability flags).
    pub(crate) total_bits: u16,
    /// When `true`, `cols.len() == 1` is a nullable 32-bit or 64-bit column
    /// packed with 0 null bits into `u32`/`u64`, routing `NULL` key rows into
    /// a dedicated 1-slot side accumulator instead of widening to `u64`/`u128`.
    pub(crate) single_col_null_side: bool,
}

impl FixedKeySchema {
    /// Packs `specs` sequentially into a [`FixedKeySchema`] if all types are fixed-width
    /// and total bit width is `<= max_bits`.
    ///
    /// When `allow_null_side` is `true` and `specs` is a single nullable column
    /// whose value width equals `max_bits` (e.g. nullable `Int32` in `u32` or
    /// nullable `Int64` in `u64`), packs the value with 0 null bits and sets
    /// `single_col_null_side = true`.
    pub(crate) fn try_new(
        specs: &[(usize, DataType, bool)],
        max_bits: u16,
        allow_null_side: bool,
    ) -> Option<Self> {
        if allow_null_side && specs.len() == 1 && specs[0].2 {
            let width = fixed_bit_width(&specs[0].1)?;
            if u16::from(width) <= max_bits && u16::from(width) + 1 > max_bits {
                return Some(Self {
                    cols: vec![FixedKeyCol {
                        proj_col: specs[0].0,
                        data_type: specs[0].1.clone(),
                        nullable: true,
                        bit_offset: 0,
                        bit_width: width,
                        null_bit: None,
                    }],
                    total_bits: u16::from(width),
                    single_col_null_side: true,
                });
            }
        }
        let mut cols = Vec::with_capacity(specs.len());
        let mut bit_cursor: u16 = 0;
        for (proj_col, dt, nullable) in specs {
            let width = fixed_bit_width(dt)?;
            let null_bit = if *nullable {
                let nb = bit_cursor;
                bit_cursor = bit_cursor.checked_add(1)?;
                Some(u8::try_from(nb).ok()?)
            } else {
                None
            };
            let bit_offset = u8::try_from(bit_cursor).ok()?;
            bit_cursor = bit_cursor.checked_add(u16::from(width))?;
            if bit_cursor > max_bits {
                return None;
            }
            cols.push(FixedKeyCol {
                proj_col: *proj_col,
                data_type: dt.clone(),
                nullable: *nullable,
                bit_offset,
                bit_width: width,
                null_bit,
            });
        }
        Some(Self {
            cols,
            total_bits: bit_cursor,
            single_col_null_side: false,
        })
    }

    /// Packs all rows of `seg` into `out` as packed `u128` words by resolving
    /// each key column **once per segment** (zero per-row `VortexColumn` dispatch).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if primitive dictionary decoding fails.
    pub(crate) fn pack_segment_u128(
        &self,
        seg: &DecodedSegment,
        dict_cache: &mut DictValuesCache,
        ctx: &mut vortex::array::ExecutionCtx,
        out: &mut Vec<u128>,
    ) -> DataFusionResult<()> {
        if self.cols.is_empty() {
            out.clear();
            out.resize(seg.len, 0u128);
            return Ok(());
        }
        for (col_idx, col) in self.cols.iter().enumerate() {
            pack_fixed_col_into_u128(
                seg,
                col,
                PackColMode {
                    is_first: col_idx == 0,
                    canonicalize_floats: true,
                },
                dict_cache,
                ctx,
                out,
                None,
            )?;
        }
        Ok(())
    }

    /// Packs all rows of `seg` into `out`, returning `Ok(true)` and populating
    /// `out_valid` (`1` = non-null, `0` = null) ONLY when `single_col_null_side`
    /// is enabled and at least one `NULL` key is present in `seg`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if primitive dictionary decoding fails.
    pub(crate) fn pack_segment_u128_with_nulls(
        &self,
        seg: &DecodedSegment,
        dict_cache: &mut DictValuesCache,
        ctx: &mut vortex::array::ExecutionCtx,
        out: &mut Vec<u128>,
        out_valid: &mut Vec<u8>,
    ) -> DataFusionResult<bool> {
        if !self.single_col_null_side {
            self.pack_segment_u128(seg, dict_cache, ctx, out)?;
            return Ok(false);
        }
        pack_fixed_col_into_u128(
            seg,
            &self.cols[0],
            PackColMode {
                is_first: true,
                canonicalize_floats: true,
            },
            dict_cache,
            ctx,
            out,
            Some(out_valid),
        )
    }

    /// Decodes packed `u128` keys into Arrow output arrays matching each column's type.
    pub(crate) fn decode_u128_keys(&self, keys: &[u128]) -> Vec<ArrayRef> {
        self.cols
            .iter()
            .map(|col| decode_fixed_col(col, keys.len(), |i| Some(keys[i])))
            .collect()
    }

    /// Widens each word in registers, preserving the separate single-column
    /// null group and the embedded validity bits of packed columns.
    pub(crate) fn decode_keys_opt<T: Copy + Into<u128>>(
        &self,
        keys: &[Option<T>],
    ) -> Vec<ArrayRef> {
        self.cols
            .iter()
            .map(|col| {
                decode_fixed_col(col, keys.len(), |i| {
                    let word = keys[i].map(Into::into);
                    if self.single_col_null_side {
                        word
                    } else {
                        Some(word.unwrap_or(0))
                    }
                })
            })
            .collect()
    }
}

/// Describes one UTF-8 or binary string key column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StrKeySchema {
    /// Column index inside the scan's needed-column projection.
    pub(crate) proj_col: usize,
    /// Arrow output data type (`Utf8`, `LargeUtf8`, `Utf8View`, `Binary`, `LargeBinary`, `BinaryView`).
    pub(crate) data_type: DataType,
    /// Whether this column may contain SQL `NULL`.
    pub(crate) nullable: bool,
}

impl StrKeySchema {
    /// Decodes a slice of [`GermanStr`] values into an Arrow array matching `self.data_type`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if a UTF-8 column contains invalid UTF-8 bytes.
    pub(crate) fn decode_keys(
        &self,
        keys: &[GermanStr],
        store: &StrStore<'_>,
    ) -> DataFusionResult<ArrayRef> {
        decode_german_str_array(&self.data_type, keys, store)
    }
}

/// Output slot selector normalizing column order for [`KeyLayout::FixedPlusStr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FixedPlusStrOutputSlot {
    /// Emit fixed column at index `i` in `fixed_schema.cols`.
    Fixed(usize),
    /// Emit the single string column.
    Str,
}

/// Normalized schema for 1–2 fixed-width columns (fitting in `u128`) plus 1 string column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FixedPlusStrSchema {
    /// Packed fixed-width columns (total bits `<= 128`, accommodating nullable `Int64` + narrow keys).
    pub(crate) fixed_schema: FixedKeySchema,
    /// The single variable-length string column.
    pub(crate) str_col: StrKeySchema,
    /// Output column order mapping back to the original SQL `GROUP BY` order.
    pub(crate) output_order: Vec<FixedPlusStrOutputSlot>,
}

impl FixedPlusStrSchema {
    /// Returns `true` when the packed fixed-width key(s) fit in `<= 64` bits
    /// and therefore execute on the compact 32-byte carried-hash
    /// [`CompactFixed64StrKey`] scatter/merge lane.
    #[inline]
    #[must_use]
    pub(crate) const fn is_narrow_fixed(&self) -> bool {
        self.fixed_schema.total_bits <= 64
    }

    /// Decodes `(fixed_u128, GermanStr)` keys back into Arrow arrays in original
    /// SQL `GROUP BY` column order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if UTF-8 decoding fails.
    pub(crate) fn decode_keys(
        &self,
        fixed_keys: &[u128],
        str_keys: &[GermanStr],
        store: &StrStore<'_>,
    ) -> DataFusionResult<Vec<ArrayRef>> {
        let fixed_arrays = self.fixed_schema.decode_u128_keys(fixed_keys);
        let str_array = self.str_col.decode_keys(str_keys, store)?;
        let mut out = Vec::with_capacity(self.output_order.len());
        for slot in &self.output_order {
            match *slot {
                FixedPlusStrOutputSlot::Fixed(i) => out.push(Arc::clone(&fixed_arrays[i])),
                FixedPlusStrOutputSlot::Str => out.push(Arc::clone(&str_array)),
            }
        }
        Ok(out)
    }
}

/// Integer comparison operator supported by native [`CaseIntPred`] evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntCmpOp {
    /// Equal (`=`).
    Eq,
    /// Not equal (`<>` / `!=`).
    NotEq,
    /// Less than (`<`).
    Lt,
    /// Less than or equal (`<=`).
    LtEq,
    /// Greater than (`>`).
    Gt,
    /// Greater than or equal (`>=`).
    GtEq,
}

impl IntCmpOp {
    /// Flips the comparison operator when swapping left and right operands.
    #[inline]
    #[must_use]
    pub(crate) const fn flip(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::NotEq => Self::NotEq,
            Self::Lt => Self::Gt,
            Self::LtEq => Self::GtEq,
            Self::Gt => Self::Lt,
            Self::GtEq => Self::LtEq,
        }
    }

    /// Evaluates `lhs <self> rhs` for signed 64-bit integers.
    #[inline]
    #[must_use]
    pub(crate) const fn eval_i64(self, lhs: i64, rhs: i64) -> bool {
        match self {
            Self::Eq => lhs == rhs,
            Self::NotEq => lhs != rhs,
            Self::Lt => lhs < rhs,
            Self::LtEq => lhs <= rhs,
            Self::Gt => lhs > rhs,
            Self::GtEq => lhs >= rhs,
        }
    }

    /// Evaluates `lhs <self> rhs` for unsigned 64-bit integers.
    #[inline]
    #[must_use]
    pub(crate) const fn eval_u64(self, lhs: u64, rhs: u64) -> bool {
        match self {
            Self::Eq => lhs == rhs,
            Self::NotEq => lhs != rhs,
            Self::Lt => lhs < rhs,
            Self::LtEq => lhs <= rhs,
            Self::Gt => lhs > rhs,
            Self::GtEq => lhs >= rhs,
        }
    }
}

/// Native integer predicate tree for `CASE WHEN <pred> THEN <str_col> ELSE <const> END`.
///
/// Evaluated with exact SQL three-valued logic (`NULL` propagates through
/// `AND`/`OR`/`NOT`, and `CASE WHEN NULL ...` takes the `ELSE` branch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaseIntPred {
    /// Signed integer column comparison (`proj_col <op> rhs`).
    ColCmpI64 {
        /// Column index inside `DecodedSegment::columns`.
        proj_col: usize,
        /// Comparison operator.
        op: IntCmpOp,
        /// Right-hand signed integer literal.
        rhs: i64,
    },
    /// Unsigned 64-bit integer column comparison (`proj_col <op> rhs`).
    ColCmpU64 {
        /// Column index inside `DecodedSegment::columns`.
        proj_col: usize,
        /// Comparison operator.
        op: IntCmpOp,
        /// Right-hand unsigned 64-bit integer literal.
        rhs: u64,
    },
    /// Conjunction (`lhs AND rhs`) with SQL three-valued logic.
    And(Box<Self>, Box<Self>),
    /// Disjunction (`lhs OR rhs`) with SQL three-valued logic.
    Or(Box<Self>, Box<Self>),
    /// Negation (`NOT inner`) with SQL three-valued logic.
    Not(Box<Self>),
}

/// Native `CASE WHEN <pred> THEN <dict_col> ELSE <else_bytes> END` selection
/// evaluated as [`DictHandle`] selection without materializing string payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CaseDictSelect {
    /// Native integer predicate evaluated with SQL three-valued logic.
    pub(crate) pred: CaseIntPred,
    /// Constant bytes returned when `pred` is `false` or `NULL`, or `None` for `ELSE NULL`.
    pub(crate) else_bytes: Option<Vec<u8>>,
}

/// One string/binary key column inside [`CompositeDictKeySchema`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompositeStrCol {
    /// Source string column index inside `DecodedSegment::columns`.
    pub(crate) proj_col: usize,
    /// Arrow output data type (`Utf8`, `LargeUtf8`, `Utf8View`, `Binary`, `LargeBinary`, `BinaryView`).
    pub(crate) data_type: DataType,
    /// Whether this output column may contain SQL `NULL`.
    pub(crate) nullable: bool,
    /// Optional native `CASE` handle selection over `proj_col` and a constant.
    pub(crate) case_sel: Option<CaseDictSelect>,
}

/// Output slot selector normalizing column order for [`CompositeDictKeySchema`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompositeOutputSlot {
    /// Emit fixed column at index `i` in `fixed_schema.cols`.
    Fixed(usize),
    /// Emit string column at index `i` in `str_cols`.
    Str(usize),
}

/// Composite key schema packing `0..=128` bits of fixed-width columns plus
/// `1..=64` string/binary columns represented as packed [`DictHandle`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompositeDictKeySchema {
    /// Packed fixed-width columns (may be empty for pure multi-string keys).
    pub(crate) fixed_schema: FixedKeySchema,
    /// Fixed-width header class: `0` (0 B), `1` (8 B), or `2` (16 B).
    pub(crate) fixed_class: u8,
    /// String/binary columns represented via packed [`DictHandle`]s.
    pub(crate) str_cols: Vec<CompositeStrCol>,
    /// Output column order mapping back to original SQL `GROUP BY` order.
    pub(crate) output_order: Vec<CompositeOutputSlot>,
}

impl CompositeDictKeySchema {
    /// Attempts to build a [`CompositeDictKeySchema`] from `key_cols` and
    /// optional per-key [`CaseDictSelect`] overrides.
    ///
    /// Returns `None` if any column is neither fixed-width nor string/binary,
    /// if fixed columns exceed 128 bits, or if the string column count is `0`
    /// or exceeds `64`.
    #[must_use]
    pub(crate) fn try_new(
        key_cols: &[(usize, FieldRef)],
        case_selects: &[Option<CaseDictSelect>],
    ) -> Option<Self> {
        let mut fixed_specs: Vec<(usize, DataType, bool)> = Vec::new();
        let mut str_cols: Vec<CompositeStrCol> = Vec::new();
        let mut output_order: Vec<CompositeOutputSlot> = Vec::with_capacity(key_cols.len());

        for (idx, (proj_col, field)) in key_cols.iter().enumerate() {
            let dt = field.data_type();
            if is_str_or_bin_type(dt) {
                let case_sel = case_selects.get(idx).cloned().flatten();
                output_order.push(CompositeOutputSlot::Str(str_cols.len()));
                str_cols.push(CompositeStrCol {
                    proj_col: *proj_col,
                    data_type: dt.clone(),
                    nullable: field.is_nullable(),
                    case_sel,
                });
            } else if fixed_bit_width(dt).is_some() {
                if case_selects.get(idx).is_some_and(Option::is_some) {
                    return None;
                }
                output_order.push(CompositeOutputSlot::Fixed(fixed_specs.len()));
                fixed_specs.push((*proj_col, dt.clone(), field.is_nullable()));
            } else {
                return None;
            }
        }
        if str_cols.is_empty() || str_cols.len() > 64 {
            return None;
        }
        let fixed_schema = if fixed_specs.is_empty() {
            FixedKeySchema {
                cols: Vec::new(),
                total_bits: 0,
                single_col_null_side: false,
            }
        } else {
            FixedKeySchema::try_new(&fixed_specs, 128, false)?
        };
        let fixed_class = if fixed_schema.cols.is_empty() {
            0
        } else if fixed_schema.total_bits <= 64 {
            1
        } else {
            2
        };
        Some(Self {
            fixed_schema,
            fixed_class,
            str_cols,
            output_order,
        })
    }

    /// Byte length of the packed fixed-width header (`0`, `8`, or `16`).
    #[inline]
    #[must_use]
    pub(crate) const fn fixed_bytes(&self) -> usize {
        match self.fixed_class {
            0 => 0,
            1 => 8,
            _ => 16,
        }
    }

    /// Byte length of the string null-validity bitmask (`1` or `8`).
    #[inline]
    #[must_use]
    pub(crate) fn valid_bytes(&self) -> usize {
        if self.str_cols.len() <= 8 { 1 } else { 8 }
    }

    /// Decodes a slice of composite key [`GermanStr`] records back into Arrow
    /// output arrays in original SQL `GROUP BY` order.
    ///
    /// Materializes output strings lazily only for surviving keys in `keys`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if UTF-8 decoding fails or an
    /// unsupported string/binary output type is requested.
    pub(crate) fn decode_keys(
        &self,
        keys: &[GermanStr],
        store: &StrStore<'_>,
    ) -> DataFusionResult<Vec<ArrayRef>> {
        let fixed_bytes = self.fixed_bytes();
        let valid_bytes = self.valid_bytes();
        let header_bytes = fixed_bytes + valid_bytes;

        let fixed_arrays = if self.fixed_schema.cols.is_empty() {
            Vec::new()
        } else {
            let mut words = Vec::with_capacity(keys.len());
            for &k in keys {
                let rec = store.resolve_out_of_line(k);
                let w = if fixed_bytes == 8 {
                    u128::from(u64::from_le_bytes([
                        rec[0], rec[1], rec[2], rec[3], rec[4], rec[5], rec[6], rec[7],
                    ]))
                } else {
                    u128::from_le_bytes([
                        rec[0], rec[1], rec[2], rec[3], rec[4], rec[5], rec[6], rec[7], rec[8],
                        rec[9], rec[10], rec[11], rec[12], rec[13], rec[14], rec[15],
                    ])
                };
                words.push(w);
            }
            self.fixed_schema.decode_u128_keys(&words)
        };

        let mut str_arrays = Vec::with_capacity(self.str_cols.len());
        for (s_idx, str_col) in self.str_cols.iter().enumerate() {
            let handle_off = header_bytes + s_idx * 8;
            let arr = decode_composite_str_col(
                &str_col.data_type,
                keys,
                (fixed_bytes, valid_bytes, s_idx, handle_off),
                store,
            )?;
            str_arrays.push(arr);
        }

        let mut out = Vec::with_capacity(self.output_order.len());
        for slot in &self.output_order {
            match *slot {
                CompositeOutputSlot::Fixed(i) => out.push(Arc::clone(&fixed_arrays[i])),
                CompositeOutputSlot::Str(i) => out.push(Arc::clone(&str_arrays[i])),
            }
        }
        Ok(out)
    }
}

/// Decodes one string column from composite [`GermanStr`] records into an Arrow
/// string/binary array matching `dt`.
///
/// Consecutive rows sharing one [`DictHandle`] (a constant conditional key or
/// a shared dictionary entry) reuse the previously resolved and validated
/// string instead of resolving and validating it again.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on invalid UTF-8 or unsupported output type.
fn decode_composite_str_col(
    dt: &DataType,
    keys: &[GermanStr],
    offsets: (usize, usize, usize, usize),
    store: &StrStore<'_>,
) -> DataFusionResult<ArrayRef> {
    let (fixed_bytes, valid_bytes, s_idx, handle_off) = offsets;
    let handle_of = |k: GermanStr| -> Option<DictHandle> {
        let rec = store.resolve_out_of_line(k);
        let valid_mask = if valid_bytes == 1 {
            u64::from(rec[fixed_bytes])
        } else {
            u64::from_le_bytes([
                rec[fixed_bytes],
                rec[fixed_bytes + 1],
                rec[fixed_bytes + 2],
                rec[fixed_bytes + 3],
                rec[fixed_bytes + 4],
                rec[fixed_bytes + 5],
                rec[fixed_bytes + 6],
                rec[fixed_bytes + 7],
            ])
        };
        if ((valid_mask >> s_idx) & 1) == 0 {
            return None;
        }
        Some(DictHandle::from_le_bytes([
            rec[handle_off],
            rec[handle_off + 1],
            rec[handle_off + 2],
            rec[handle_off + 3],
            rec[handle_off + 4],
            rec[handle_off + 5],
            rec[handle_off + 6],
            rec[handle_off + 7],
        ]))
    };
    let resolve_opt = |k: GermanStr| handle_of(k).map(|h| store.dict_handle_bytes(h));

    let payload = || {
        keys.iter()
            .filter_map(|&k| resolve_opt(k))
            .map(<[u8]>::len)
            .sum()
    };
    macro_rules! build_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            let mut last: Option<(DictHandle, &str)> = None;
            for &k in keys {
                let Some(h) = handle_of(k) else {
                    b.append_null();
                    continue;
                };
                let s = match last {
                    Some((prev, s)) if prev == h => s,
                    _ => {
                        let s = std::str::from_utf8(store.dict_handle_bytes(h)).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 string key: {e}"))
                        })?;
                        last = Some((h, s));
                        s
                    }
                };
                b.append_value(s);
            }
            Ok(Arc::new(b.finish()))
        }};
    }

    match dt {
        DataType::Utf8View => build_utf8!(StringViewBuilder::with_capacity(keys.len())),
        DataType::Utf8 => build_utf8!(StringBuilder::with_capacity(keys.len(), payload())),
        DataType::LargeUtf8 => {
            build_utf8!(LargeStringBuilder::with_capacity(keys.len(), payload()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::with_capacity(keys.len(), payload());
            for &k in keys {
                b.append_option(resolve_opt(k));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::with_capacity(keys.len(), payload());
            for &k in keys {
                b.append_option(resolve_opt(k));
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = BinaryViewBuilder::with_capacity(keys.len());
            for &k in keys {
                b.append_option(resolve_opt(k));
            }
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported string/binary output type: {other:?}"
        ))),
    }
}

/// Multi-column key schema using packed [`DictHandle`] composite records when
/// eligible, falling back to Arrow [`RowConverter`] otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowBytesKeySchema {
    /// Column indices inside the scan's needed-column projection.
    pub(crate) proj_cols: Vec<usize>,
    /// Output fields in SQL `GROUP BY` order.
    pub(crate) fields: Vec<FieldRef>,
    /// Optional packed [`DictHandle`] composite key schema avoiding Arrow row encoding.
    pub(crate) composite: Option<CompositeDictKeySchema>,
}

impl RowBytesKeySchema {
    /// Builds an Arrow [`RowConverter`] matching `self.fields`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ArrowError`] if Arrow rejects a field type.
    pub(crate) fn converter(&self) -> DataFusionResult<RowConverter> {
        let sort_fields: Vec<SortField> = self
            .fields
            .iter()
            .map(|f| SortField::new(f.data_type().clone()))
            .collect();
        RowConverter::new(sort_fields).map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
    }

    /// Encodes all rows of `seg` into [`GermanStr`] row-byte handles in `arena`.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if column conversion or row encoding fails.
    pub(crate) fn encode_segment(
        &self,
        seg: &DecodedSegment,
        converter: &RowConverter,
        arena: &mut StrArena,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<Vec<GermanStr>> {
        let mut arrays = Vec::with_capacity(self.proj_cols.len());
        for (&proj_col, field) in self.proj_cols.iter().zip(&self.fields) {
            arrays.push(vortex_col_to_arrow_slice(
                &seg.columns[proj_col],
                field.data_type(),
                ctx,
            )?);
        }
        let rows = converter
            .convert_columns(&arrays)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        let mut out = Vec::with_capacity(seg.len);
        for row_idx in 0..seg.len {
            let row = rows.row(row_idx);
            out.push(GermanStr::from_bytes_in_arena(row.as_ref(), arena));
        }
        Ok(out)
    }

    /// Decodes a slice of composite or row-encoded [`GermanStr`] keys back into
    /// Arrow arrays.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if composite or Arrow row decoding fails.
    pub(crate) fn decode_keys(
        &self,
        keys: &[GermanStr],
        store: &StrStore<'_>,
    ) -> DataFusionResult<Vec<ArrayRef>> {
        if let Some(composite) = &self.composite {
            return composite.decode_keys(keys, store);
        }
        let converter = self.converter()?;
        let parser = converter.parser();
        // Arena bytes already outlive conversion. Only inline handles need
        // stable backing while Arrow collects the parsed rows' byte slices.
        let mut inline = Vec::with_capacity(keys.iter().filter(|k| k.is_inline_or_null()).count());
        for &key in keys {
            if key.is_inline_or_null() {
                inline.push(key.inline_bytes());
            }
        }
        let mut inline = inline.iter();
        let rows = keys.iter().map(|&key| {
            let bytes = if key.is_inline_or_null() {
                let (buf, len) = inline.next().expect("one buffer per inline row");
                &buf[..*len]
            } else {
                store.resolve_out_of_line(key)
            };
            parser.parse(bytes)
        });
        converter
            .convert_rows(rows)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
    }
}

/// Seven orthogonal width-driven physical key layouts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeyLayout {
    /// Global aggregation (0 GROUP BY keys).
    Empty,
    /// Packed fixed-width keys fitting in `u32` (`<= 32` bits).
    FixedU32(FixedKeySchema),
    /// Packed fixed-width keys fitting in `u64` (`33..=64` bits).
    FixedU64(FixedKeySchema),
    /// Packed fixed-width keys fitting in `u128` (`65..=128` bits).
    FixedU128(FixedKeySchema),
    /// Single string/binary key stored as 16-byte [`GermanStr`].
    GermanStr(StrKeySchema),
    /// Fixed-width key(s) fitting in `u128` plus one [`GermanStr`] key.
    FixedPlusStr(FixedPlusStrSchema),
    /// Arbitrary multi-column or wide fallback via Arrow [`RowConverter`].
    RowBytes(RowBytesKeySchema),
}

impl KeyLayout {
    /// Selects the narrowest orthogonal [`KeyLayout`] strictly from the key
    /// columns' types, nullability, total bit width, and optional native `CASE`
    /// dictionary-handle selections.
    #[must_use]
    pub(crate) fn choose_with_case(
        key_cols: &[(usize, FieldRef)],
        case_selects: &[Option<CaseDictSelect>],
    ) -> Self {
        if case_selects.iter().any(Option::is_some)
            && let Some(composite) = CompositeDictKeySchema::try_new(key_cols, case_selects)
        {
            return Self::RowBytes(RowBytesKeySchema {
                proj_cols: key_cols.iter().map(|(c, _)| *c).collect(),
                fields: key_cols.iter().map(|(_, f)| Arc::clone(f)).collect(),
                composite: Some(composite),
            });
        }
        Self::choose(key_cols)
    }

    /// Selects the narrowest orthogonal [`KeyLayout`] strictly from the key
    /// columns' types, nullability, and total bit width.
    #[must_use]
    pub(crate) fn choose(key_cols: &[(usize, FieldRef)]) -> Self {
        if key_cols.is_empty() {
            return Self::Empty;
        }
        if key_cols.len() == 1 && is_str_or_bin_type(key_cols[0].1.data_type()) {
            return Self::GermanStr(StrKeySchema {
                proj_col: key_cols[0].0,
                data_type: key_cols[0].1.data_type().clone(),
                nullable: key_cols[0].1.is_nullable(),
            });
        }

        let fixed_specs: Vec<(usize, DataType, bool)> = key_cols
            .iter()
            .map(|(col, f)| (*col, f.data_type().clone(), f.is_nullable()))
            .collect();
        if let Some(schema) = FixedKeySchema::try_new(&fixed_specs, 32, true) {
            return Self::FixedU32(schema);
        }
        if let Some(schema) = FixedKeySchema::try_new(&fixed_specs, 64, true) {
            return Self::FixedU64(schema);
        }
        if let Some(schema) = FixedKeySchema::try_new(&fixed_specs, 128, false) {
            return Self::FixedU128(schema);
        }

        let str_positions: Vec<usize> = key_cols
            .iter()
            .enumerate()
            .filter(|(_, (_, f))| is_str_or_bin_type(f.data_type()))
            .map(|(idx, _)| idx)
            .collect();
        if str_positions.len() == 1 && key_cols.len() >= 2 {
            let str_pos = str_positions[0];
            let mut fixed_only = Vec::with_capacity(key_cols.len() - 1);
            let mut output_order = Vec::with_capacity(key_cols.len());
            for (idx, (proj_col, f)) in key_cols.iter().enumerate() {
                if idx == str_pos {
                    output_order.push(FixedPlusStrOutputSlot::Str);
                } else {
                    output_order.push(FixedPlusStrOutputSlot::Fixed(fixed_only.len()));
                    fixed_only.push((*proj_col, f.data_type().clone(), f.is_nullable()));
                }
            }
            if let Some(fixed_schema) = FixedKeySchema::try_new(&fixed_only, 128, false) {
                let (str_proj_col, str_field) = &key_cols[str_pos];
                return Self::FixedPlusStr(FixedPlusStrSchema {
                    fixed_schema,
                    str_col: StrKeySchema {
                        proj_col: *str_proj_col,
                        data_type: str_field.data_type().clone(),
                        nullable: str_field.is_nullable(),
                    },
                    output_order,
                });
            }
        }

        let composite = CompositeDictKeySchema::try_new(key_cols, &[]);
        Self::RowBytes(RowBytesKeySchema {
            proj_cols: key_cols.iter().map(|(c, _)| *c).collect(),
            fields: key_cols.iter().map(|(_, f)| Arc::clone(f)).collect(),
            composite,
        })
    }

    /// Returns the number of output GROUP BY key columns.
    #[inline]
    pub(crate) fn num_key_cols(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::FixedU32(s) | Self::FixedU64(s) | Self::FixedU128(s) => s.cols.len(),
            Self::GermanStr(_) => 1,
            Self::FixedPlusStr(s) => s.output_order.len(),
            Self::RowBytes(s) => s.fields.len(),
        }
    }

    /// Returns a concise display name for EXPLAIN output.
    #[inline]
    pub(crate) const fn display_name(&self) -> &'static str {
        match self {
            Self::Empty => "Empty",
            Self::FixedU32(_) => "FixedU32",
            Self::FixedU64(_) => "FixedU64",
            Self::FixedU128(_) => "FixedU128",
            Self::GermanStr(_) => "GermanStr",
            Self::FixedPlusStr(_) => "FixedPlusStr",
            Self::RowBytes(s) if s.composite.is_some() => "RowBytes(CompositeDict)",
            Self::RowBytes(_) => "RowBytes",
        }
    }
}

/// Returns `true` for Arrow string or binary data types handled by [`GermanStr`].
#[inline]
pub(crate) const fn is_str_or_bin_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// Generic helper building a primitive Arrow array of type `T` from an index
/// closure `value_at(i) -> Option<T::Native>`.
pub(crate) fn emit_prim_array<T: ArrowPrimitiveType>(
    len: usize,
    value_at: impl Fn(usize) -> Option<T::Native>,
) -> ArrayRef {
    let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
    for i in 0..len {
        builder.append_option(value_at(i));
    }
    Arc::new(builder.finish())
}

/// Generic helper building a timestamp Arrow array with optional timezone.
pub(crate) fn emit_timestamp_array<T: ArrowPrimitiveType<Native = i64>>(
    len: usize,
    tz: Option<Arc<str>>,
    value_at: impl Fn(usize) -> Option<i64>,
) -> ArrayRef {
    let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
    for i in 0..len {
        builder.append_option(value_at(i));
    }
    let arr = builder.finish();
    let unit = match arr.data_type() {
        DataType::Timestamp(u, _) => *u,
        _ => TimeUnit::Microsecond,
    };
    let arr = match tz {
        Some(tz) => arr.with_data_type(DataType::Timestamp(unit, Some(tz))),
        None => arr,
    };
    Arc::new(arr)
}

/// Returns the fixed bit width of `dt`, or `None` if not a supported fixed-width key type.
#[inline]
const fn fixed_bit_width(dt: &DataType) -> Option<u8> {
    match dt {
        DataType::Boolean => Some(1),
        DataType::Int8 | DataType::UInt8 => Some(8),
        DataType::Int16 | DataType::UInt16 => Some(16),
        DataType::Int32 | DataType::UInt32 | DataType::Date32 | DataType::Float32 => Some(32),
        DataType::Int64
        | DataType::UInt64
        | DataType::Date64
        | DataType::Float64
        | DataType::Timestamp(_, _) => Some(64),
        _ => None,
    }
}

/// Extracts a packed column directly from the caller's native key words.
fn decode_fixed_col(
    col: &FixedKeyCol,
    len: usize,
    word_at: impl Fn(usize) -> Option<u128>,
) -> ArrayRef {
    let val_mask: u128 = if col.bit_width == 64 {
        u128::from(u64::MAX)
    } else {
        (1u128 << col.bit_width) - 1
    };
    decode_fixed_col_with(col, len, |i| {
        let word = word_at(i)?;
        if let Some(nb) = col.null_bit
            && ((word >> nb) & 1) == 0
        {
            return None;
        }
        Some(u64::try_from((word >> col.bit_offset) & val_mask).expect("masked value fits in u64"))
    })
}

/// Shared decoder turning per-row `Option<u64>` extracted bits into a typed Arrow array.
fn decode_fixed_col_with(
    col: &FixedKeyCol,
    len: usize,
    extract: impl Fn(usize) -> Option<u64>,
) -> ArrayRef {
    let u16_of = |v: u64| {
        let bs = v.to_le_bytes();
        u16::from_le_bytes([bs[0], bs[1]])
    };
    let u32_of = |v: u64| {
        let bs = v.to_le_bytes();
        u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]])
    };

    match &col.data_type {
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(len);
            for i in 0..len {
                b.append_option(extract(i).map(|v| v != 0));
            }
            Arc::new(b.finish())
        }
        DataType::Int8 => emit_prim_array::<Int8Type>(len, |i| {
            extract(i).map(|v| v.to_le_bytes()[0].cast_signed())
        }),
        DataType::Int16 => {
            emit_prim_array::<Int16Type>(len, |i| extract(i).map(|v| u16_of(v).cast_signed()))
        }
        DataType::Int32 => {
            emit_prim_array::<Int32Type>(len, |i| extract(i).map(|v| u32_of(v).cast_signed()))
        }
        DataType::Int64 => emit_prim_array::<Int64Type>(len, |i| extract(i).map(u64::cast_signed)),
        DataType::UInt8 => {
            emit_prim_array::<UInt8Type>(len, |i| extract(i).map(|v| v.to_le_bytes()[0]))
        }
        DataType::UInt16 => emit_prim_array::<UInt16Type>(len, |i| extract(i).map(u16_of)),
        DataType::UInt32 => emit_prim_array::<UInt32Type>(len, |i| extract(i).map(u32_of)),
        DataType::UInt64 => emit_prim_array::<UInt64Type>(len, extract),
        DataType::Date32 => {
            emit_prim_array::<Date32Type>(len, |i| extract(i).map(|v| u32_of(v).cast_signed()))
        }
        DataType::Date64 => {
            emit_prim_array::<Date64Type>(len, |i| extract(i).map(u64::cast_signed))
        }
        DataType::Float32 => {
            emit_prim_array::<Float32Type>(len, |i| extract(i).map(|v| f32::from_bits(u32_of(v))))
        }
        DataType::Float64 => {
            emit_prim_array::<Float64Type>(len, |i| extract(i).map(f64::from_bits))
        }
        DataType::Timestamp(TimeUnit::Second, tz) => {
            emit_timestamp_array::<TimestampSecondType>(len, tz.clone(), |i| {
                extract(i).map(u64::cast_signed)
            })
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            emit_timestamp_array::<TimestampMillisecondType>(len, tz.clone(), |i| {
                extract(i).map(u64::cast_signed)
            })
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            emit_timestamp_array::<TimestampMicrosecondType>(len, tz.clone(), |i| {
                extract(i).map(u64::cast_signed)
            })
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            emit_timestamp_array::<TimestampNanosecondType>(len, tz.clone(), |i| {
                extract(i).map(u64::cast_signed)
            })
        }
        other => unreachable!("unsupported fixed key column type: {other:?}"),
    }
}

/// Decodes a slice of [`GermanStr`] values into an Arrow string or binary array
/// matching `dt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if a UTF-8 column contains invalid UTF-8 bytes.
pub(crate) fn decode_german_str_array(
    dt: &DataType,
    keys: &[GermanStr],
    store: &StrStore<'_>,
) -> DataFusionResult<ArrayRef> {
    let plain = !matches!(dt, DataType::Utf8View | DataType::BinaryView);
    let mut payload = 0usize;
    let mut scratch = 0usize;
    let mut fp_scratch = store.resolution_scratch();
    for &key in keys {
        if plain || key.is_compressed_ref() {
            let len = store.output_len(key, &mut fp_scratch)?;
            payload = payload.saturating_add(len);
            if key.is_compressed_ref() {
                scratch = scratch.max(len);
            }
        }
    }
    let mut decoder = StrOutputDecoder::with_capacity_and_scratch(scratch, fp_scratch);
    macro_rules! build_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            for &k in keys {
                decoder.with_decoded_bytes(store, k, |opt| {
                    if let Some(bytes) = opt {
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 string key: {e}"))
                        })?;
                        b.append_value(s);
                    } else {
                        b.append_null();
                    }
                    Ok::<(), DataFusionError>(())
                })??;
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Utf8View => build_utf8!(StringViewBuilder::with_capacity(keys.len())),
        DataType::Utf8 => build_utf8!(StringBuilder::with_capacity(keys.len(), payload)),
        DataType::LargeUtf8 => {
            build_utf8!(LargeStringBuilder::with_capacity(keys.len(), payload))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::with_capacity(keys.len(), payload);
            for &k in keys {
                decoder.with_decoded_bytes(store, k, |opt| b.append_option(opt))?;
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::with_capacity(keys.len(), payload);
            for &k in keys {
                decoder.with_decoded_bytes(store, k, |opt| b.append_option(opt))?;
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = BinaryViewBuilder::with_capacity(keys.len());
            for &k in keys {
                decoder.with_decoded_bytes(store, k, |opt| b.append_option(opt))?;
            }
            Ok(Arc::new(b.finish()))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported string/binary output type: {other:?}"
        ))),
    }
}

impl FixedKeySchema {
    /// Extracts a [`BorrowedSortVal`] from a packed fixed-width `u128` word for
    /// key column `col_idx`.
    ///
    /// # Panics
    ///
    /// Panics if `col_idx >= self.cols.len()`.
    #[inline]
    pub(crate) fn borrowed_sort_val(&self, word: u128, col_idx: usize) -> BorrowedSortVal<'static> {
        let col = &self.cols[col_idx];
        if let Some(nb) = col.null_bit
            && ((word >> nb) & 1) == 0
        {
            return match col.data_type {
                DataType::Float32 | DataType::Float64 => BorrowedSortVal::F64(None),
                DataType::UInt64 => BorrowedSortVal::U64(None),
                _ => BorrowedSortVal::I64(None),
            };
        }
        let mask = if col.bit_width == 64 {
            u128::from(u64::MAX)
        } else {
            (1u128 << col.bit_width) - 1
        };
        let raw = u64::try_from((word >> col.bit_offset) & mask).expect("masked value fits in u64");
        let bs = raw.to_le_bytes();
        match col.data_type {
            DataType::Float32 => {
                BorrowedSortVal::F64(Some(f64::from(f32::from_bits(u32::from_le_bytes([
                    bs[0], bs[1], bs[2], bs[3],
                ])))))
            }
            DataType::Float64 => BorrowedSortVal::F64(Some(f64::from_bits(raw))),
            DataType::UInt64 => BorrowedSortVal::U64(Some(raw)),
            DataType::Int8 => BorrowedSortVal::I64(Some(i64::from(bs[0].cast_signed()))),
            DataType::Int16 => BorrowedSortVal::I64(Some(i64::from(
                u16::from_le_bytes([bs[0], bs[1]]).cast_signed(),
            ))),
            DataType::Int32 | DataType::Date32 => BorrowedSortVal::I64(Some(i64::from(
                u32::from_le_bytes([bs[0], bs[1], bs[2], bs[3]]).cast_signed(),
            ))),
            _ => BorrowedSortVal::I64(Some(raw.cast_signed())),
        }
    }
}

/// Remaps a compacted dictionary slice `offset..offset + len` into an Arrow [`ArrayRef`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] if code visitation or Arrow conversion fails.
fn compacted_dict_to_arrow_slice(
    codes: &super::vector::DictCodes,
    codes_validity: &vortex::mask::Mask,
    comp: &super::dict_eval::CompactedDict,
    offset: usize,
    len: usize,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    let remap = comp.remap.as_slice();
    let mut remapped_codes = Vec::with_capacity(len);
    let mut valid_bits = Vec::with_capacity(len);
    let mut any_null = false;
    super::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
        if codes_validity.value(offset + r) {
            let cid = remap[code];
            if cid == super::dict_eval::COMPACT_NULL_ID {
                remapped_codes.push(0u32);
                valid_bits.push(false);
                any_null = true;
            } else {
                remapped_codes.push(cid);
                valid_bits.push(true);
            }
        } else {
            remapped_codes.push(0u32);
            valid_bits.push(false);
            any_null = true;
        }
    })?;
    let validity = if any_null {
        vortex::array::validity::Validity::from_iter(valid_bits)
    } else {
        vortex::array::validity::Validity::NonNullable
    };
    let codes_arr = vortex::array::arrays::PrimitiveArray::new(
        vortex::buffer::Buffer::from(remapped_codes),
        validity,
    )
    .into_array();
    let dict = vortex::array::arrays::DictArray::try_new(codes_arr, comp.unique_values.clone())
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    dict.into_array()
        .execute_arrow(None, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Builds a `len`-row Arrow primitive array directly from already-decoded
/// `RunEnd` `ends`, `values`, and `values_validity` without calling
/// `RunEndSliceKernel` or `execute_arrow` on the full source.
fn build_arrow_run_end_typed<T: ArrowPrimitiveType>(
    ends: &vortex::array::arrays::PrimitiveArray,
    vals: &[T::Native],
    values_validity: &vortex::mask::Mask,
    offset: usize,
    len: usize,
) -> ArrayRef {
    if values_validity.all_true() {
        let mut out = Vec::with_capacity(len);
        super::vector::visit_run_ends(ends, offset, len, |run_idx, _row_start, run_len| {
            out.resize(out.len().saturating_add(run_len), vals[run_idx]);
        });
        Arc::new(arrow::array::PrimitiveArray::<T>::from_iter_values(out))
    } else {
        let mut builder = PrimitiveBuilder::<T>::with_capacity(len);
        super::vector::visit_run_ends(ends, offset, len, |run_idx, _row_start, run_len| {
            if values_validity.value(run_idx) {
                builder.append_value_n(vals[run_idx], run_len);
            } else {
                builder.append_nulls(run_len);
            }
        });
        Arc::new(builder.finish())
    }
}

/// Converts a decoded [`VortexColumn::RunEnd`] slice into an Arrow [`ArrayRef`]
/// without executing `source` across unrequested rows.
fn run_end_to_arrow_slice(
    ends: &vortex::array::arrays::PrimitiveArray,
    values: &vortex::array::arrays::PrimitiveArray,
    values_validity: &vortex::mask::Mask,
    span: (usize, usize),
    fallback: (&vortex::array::ArrayRef, usize),
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    use vortex::dtype::PType;
    let (offset, len) = span;
    let (source, source_offset) = fallback;
    match values.ptype() {
        PType::I8 => Ok(build_arrow_run_end_typed::<Int8Type>(
            ends,
            values.as_slice::<i8>(),
            values_validity,
            offset,
            len,
        )),
        PType::I16 => Ok(build_arrow_run_end_typed::<Int16Type>(
            ends,
            values.as_slice::<i16>(),
            values_validity,
            offset,
            len,
        )),
        PType::I32 => Ok(build_arrow_run_end_typed::<Int32Type>(
            ends,
            values.as_slice::<i32>(),
            values_validity,
            offset,
            len,
        )),
        PType::I64 => Ok(build_arrow_run_end_typed::<Int64Type>(
            ends,
            values.as_slice::<i64>(),
            values_validity,
            offset,
            len,
        )),
        PType::U8 => Ok(build_arrow_run_end_typed::<UInt8Type>(
            ends,
            values.as_slice::<u8>(),
            values_validity,
            offset,
            len,
        )),
        PType::U16 => Ok(build_arrow_run_end_typed::<UInt16Type>(
            ends,
            values.as_slice::<u16>(),
            values_validity,
            offset,
            len,
        )),
        PType::U32 => Ok(build_arrow_run_end_typed::<UInt32Type>(
            ends,
            values.as_slice::<u32>(),
            values_validity,
            offset,
            len,
        )),
        PType::U64 => Ok(build_arrow_run_end_typed::<UInt64Type>(
            ends,
            values.as_slice::<u64>(),
            values_validity,
            offset,
            len,
        )),
        PType::F32 => Ok(build_arrow_run_end_typed::<Float32Type>(
            ends,
            values.as_slice::<f32>(),
            values_validity,
            offset,
            len,
        )),
        PType::F64 => Ok(build_arrow_run_end_typed::<Float64Type>(
            ends,
            values.as_slice::<f64>(),
            values_validity,
            offset,
            len,
        )),
        PType::F16 => {
            let sliced = if source_offset == 0 && len == source.len() {
                source.clone()
            } else {
                source
                    .slice(source_offset..source_offset + len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))
        }
    }
}

/// Converts one [`VortexColumn`] segment slice into an Arrow [`ArrayRef`] cast to
/// `target_type` for the `RowBytes` fallback path.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if Arrow conversion or casting fails.
pub(crate) fn vortex_col_to_arrow_slice(
    col: &VortexColumn,
    target_type: &DataType,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    let raw = vortex_col_to_arrow_raw(col, ctx)?;
    if raw.data_type() == target_type {
        Ok(raw)
    } else {
        arrow::compute::cast(&raw, target_type)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
    }
}

/// Converts one [`VortexColumn`] segment slice into Arrow in the array's
/// preferred Arrow type, without casting. Callers that govern memory admit
/// the decode with [`vortex_col_decode_payload_bound`] first and then charge
/// any cast to their target type separately.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if slicing or Arrow conversion fails.
pub(crate) fn vortex_col_to_arrow_raw(
    col: &VortexColumn,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<ArrayRef> {
    Ok(match col {
        VortexColumn::ArrowFallback { array, offset, len } => array.slice(*offset, *len),
        VortexColumn::OnPair { array, offset, len } => {
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::Primitive {
            array, offset, len, ..
        } => {
            let full = array.clone().into_array();
            let sliced = if *offset == 0 && *len == full.len() {
                full
            } else {
                full.slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::PackedPrimitive {
            array, offset, len, ..
        } => {
            let sliced = if *offset == 0 && *len == array.len() {
                array.clone()
            } else {
                array
                    .slice(*offset..*offset + *len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            sliced
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::RunEnd {
            ends,
            values,
            values_validity,
            offset,
            len,
            source,
            source_offset,
        } => run_end_to_arrow_slice(
            ends,
            values,
            values_validity,
            (*offset, *len),
            (source, *source_offset),
            ctx,
        )?,
        VortexColumn::Constant { scalar, len } => {
            let c = ConstantArray::new(scalar.clone(), *len).into_array();
            c.execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        }
        VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            len,
        } => {
            if let Some(comp) = compacted {
                compacted_dict_to_arrow_slice(codes, codes_validity, comp, *offset, *len, ctx)?
            } else {
                let codes_arr = codes.to_array_ref();
                let sliced_codes = if *offset == 0 && *len == codes_arr.len() {
                    codes_arr
                } else {
                    codes_arr
                        .slice(*offset..*offset + *len)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                };
                let dict = vortex::array::arrays::DictArray::try_new(sliced_codes, values.clone())
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                dict.into_array()
                    .execute_arrow(None, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            }
        }
    })
}

/// Upper bound of the variable-length payload bytes that
/// [`vortex_col_to_arrow_raw`] allocates for `col` beyond one 16-byte view
/// slot plus validity per row, computed before anything is decoded.
///
/// An `OnPair` slice decodes into fresh buffers bounded by
/// [`vortex_array_decode_payload_bound`]. Arrow fallback slices are
/// zero-copy and constants adopt their scalar buffer, so they and every
/// fixed-width primitive decode add no payload. Dictionary columns are
/// rejected: their entries are judged once through the shared dictionary
/// path. Reading an `OnPair` bound charges its staged lengths to
/// `reservation` and leaves them charged, because decoding materializes them
/// again; the caller resizes `reservation` to the decoded footprint after
/// [`vortex_col_to_arrow_raw`] returns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if `col` is dictionary-encoded, the pool
/// refuses the staged lengths, or the `OnPair` bound cannot be read.
pub(crate) fn vortex_col_decode_payload_bound(
    col: &VortexColumn,
    reservation: &datafusion::execution::memory_pool::MemoryReservation,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<usize> {
    match col {
        VortexColumn::OnPair { array, offset, len } => {
            vortex_array_decode_payload_bound(array, *offset..*offset + *len, reservation, ctx)?
                .ok_or_else(|| {
                    DataFusionError::Internal("OnPair column without OnPair array".to_owned())
                })
        }
        VortexColumn::Dict { .. } => Err(DataFusionError::Internal(
            "dictionary column has no plain decode bound".to_owned(),
        )),
        _ => Ok(0),
    }
}

/// Exact decoded string payload of `rows` of an `OnPair` or FSST `array`,
/// plus the decoder's trailing token padding, read from the stored
/// `uncompressed_lengths` without decompressing; `None` for any other
/// encoding. The lengths may themselves be compressed, so their primitive
/// footprint (values plus validity) is charged to `reservation` before they
/// execute. Compressed lengths decode whole physical chunks or pages around
/// even a one-row slice, and their page boundaries are not exposed, so a
/// compressed lengths child is additionally charged its whole canonical
/// footprint; already canonical lengths slice zero-copy, and a slice of all
/// rows decodes exactly once, so neither adds anything.
/// `OnPair` and FSST canonicalization materialize those lengths
/// again while building the payload and views, so the charge stays held on
/// return; the caller releases it by resizing `reservation` to the decoded
/// Arrow footprint once decoding finishes.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if the pool refuses the staged lengths,
/// slicing or executing them fails, or a length is negative or overflows.
pub(crate) fn vortex_array_decode_payload_bound(
    array: &vortex::array::ArrayRef,
    rows: std::ops::Range<usize>,
    reservation: &datafusion::execution::memory_pool::MemoryReservation,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<Option<usize>> {
    use vortex::array::dtype::DType;
    use vortex::encodings::fsst::{FSST, FSSTArraySlotsExt as _};
    use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};
    let lengths = if let Some(op) = array.as_opt::<OnPair>() {
        op.uncompressed_lengths().clone()
    } else if let Some(fsst) = array.as_opt::<FSST>() {
        fsst.uncompressed_lengths().clone()
    } else {
        return Ok(None);
    };
    let width = match lengths.dtype() {
        DType::Primitive(pt, _) => pt.byte_width(),
        _ => size_of::<u64>(),
    };
    let canonical = |n: usize| n.saturating_mul(width).saturating_add(n.div_ceil(8));
    let whole = rows.len() == lengths.len();
    let physical = if whole
        || lengths
            .as_opt::<vortex::array::arrays::Primitive>()
            .is_some()
    {
        0
    } else {
        canonical(lengths.len())
    };
    reservation.try_grow(canonical(rows.len()).saturating_add(physical))?;
    lengths
        .slice(rows)
        .and_then(|l| l.execute::<vortex::array::arrays::PrimitiveArray>(ctx))
        .map_err(|e| DataFusionError::External(Box::new(e)))
        .map(|l| crate::oracle::vortex_scan::sum_primitive_lengths(&l.as_view()))?
        .map(|payload| Some(payload.saturating_add(vortex_onpair::MAX_TOKEN_SIZE)))
        .ok_or_else(|| {
            DataFusionError::Execution(
                "string uncompressed lengths are negative or overflow".to_owned(),
            )
        })
}

/// Tests that slicing a Vortex key column to Arrow narrows run-end and
/// dictionary encodings to the requested rows without executing the full
/// column.
#[cfg(test)]
mod slice_tests {
    use arrow::array::{Int32Array, StringArray};
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, RunEnd, VarBinViewArray};
    use vortex::array::validity::Validity;
    use vortex::mask::Mask;

    use super::*;
    use crate::oracle::vortex_engine::vector::DictCodes;

    #[test]
    fn vortex_col_to_arrow_slice_narrows_run_end_and_dict_without_full_exec() {
        let session = crate::oracle::vortex_scan::oracle_vortex_session();
        let mut ctx = session.create_execution_ctx();
        let ends = PrimitiveArray::from_iter([3_u64, 7, 10]);
        let vals = PrimitiveArray::from_iter([10_i32, -20, 30]);
        let ree_src = RunEnd::try_new(
            ends.clone().into_array(),
            vals.clone().into_array(),
            &mut ctx,
        )
        .expect("ree")
        .into_array();
        let ree_col = VortexColumn::RunEnd {
            ends,
            values: vals,
            values_validity: Mask::AllTrue(3),
            offset: 2,
            len: 4,
            source: ree_src,
            source_offset: 2,
        };
        let arrow_ree =
            vortex_col_to_arrow_slice(&ree_col, &DataType::Int32, &mut ctx).expect("ree");
        let i32_arr = arrow_ree
            .as_any()
            .downcast_ref::<Int32Array>()
            .expect("i32");
        assert_eq!(i32_arr.values(), &[10, -20, -20, -20]);

        let codes = PrimitiveArray::from_iter([0_u32, 1, 2, 0, 1]).into_array();
        let dict_vals = VarBinViewArray::from_iter_str(["a", "b", "c"]).into_array();
        let _dict_check = DictArray::try_new(codes.clone(), dict_vals.clone()).expect("dict");
        let dict_col = VortexColumn::Dict {
            codes: DictCodes::Packed(codes),
            codes_validity: Mask::AllTrue(5),
            values: dict_vals,
            compacted: None,
            offset: 1,
            len: 3,
        };
        let arrow_dict =
            vortex_col_to_arrow_slice(&dict_col, &DataType::Utf8, &mut ctx).expect("dict arrow");
        let str_arr = arrow_dict
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8");
        let got: Vec<&str> = (0..str_arr.len()).map(|i| str_arr.value(i)).collect();
        assert_eq!(got, vec!["b", "c", "a"]);
        let _ = Validity::NonNullable;
    }

    /// Bitpacks primitive `lengths` so slicing them decodes whole chunks.
    ///
    /// # Panics
    ///
    /// Panics if `lengths` cannot be decoded or bitpacked.
    fn bitpacked(
        lengths: &vortex::array::ArrayRef,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> vortex::array::ArrayRef {
        use vortex::encodings::fastlanes::bitpack_compress::bitpack_encode;
        let prim = lengths
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .expect("lengths");
        bitpack_encode(&prim, 6, None, ctx)
            .expect("bitpack")
            .into_array()
    }

    /// A two-row slice of `OnPair` and FSST strings whose uncompressed lengths
    /// are bitpacked charges the lengths child's whole canonical decode before
    /// executing it: a pool one byte short refuses with nothing reserved, and
    /// an exact pool returns the slice's payload plus token padding.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or a charge, refusal, or bound differs.
    #[test]
    fn decode_payload_bound_charges_compressed_length_pages() {
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer, MemoryPool};
        use vortex::encodings::fsst::{FSST, FSSTArrayExt as _, fsst_compress};
        use vortex::encodings::fsst::{FSSTArraySlotsExt as _, fsst_train_compressor};
        use vortex_onpair::{OnPair, OnPairArraySlotsExt as _};

        let mut ctx = crate::oracle::vortex_scan::oracle_vortex_session().create_execution_ctx();
        let strs: Vec<String> = (0..3000).map(|i| "ab".repeat(i % 20 + 1)).collect();
        let vbv = VarBinViewArray::from_iter_str(strs.iter().map(String::as_str)).into_array();
        let op = vortex_onpair::onpair_compress(&vbv, vortex_onpair::Config::default(), &mut ctx)
            .expect("onpair");
        let op = op.as_opt::<OnPair>().expect("onpair view");
        let onpair = OnPair::try_new(
            vbv.dtype().clone(),
            op.dict_bytes_handle().clone(),
            op.dict_offsets().clone(),
            op.codes().clone(),
            op.codes_offsets().clone(),
            bitpacked(op.uncompressed_lengths(), &mut ctx),
            Validity::NonNullable,
        )
        .expect("rebuild onpair");
        let compressor = fsst_train_compressor(&vbv, &mut ctx).expect("train");
        let fsst = fsst_compress(&vbv, &compressor, &mut ctx).expect("fsst");
        let lengths = bitpacked(fsst.uncompressed_lengths(), &mut ctx);
        let fsst = FSST::try_new_with_symbol_table(
            vbv.dtype().clone(),
            fsst.symbol_table(),
            fsst.codes(),
            lengths,
            &mut ctx,
        )
        .expect("rebuild fsst");
        let rows = 5..7;
        let payload = strs[rows.clone()].iter().map(String::len).sum::<usize>();
        for array in [onpair.into_array(), fsst.into_array()] {
            let lengths = match array.as_opt::<OnPair>() {
                Some(op) => op.uncompressed_lengths().clone(),
                None => array
                    .as_opt::<FSST>()
                    .expect("fsst")
                    .uncompressed_lengths()
                    .clone(),
            };
            let vortex::dtype::DType::Primitive(ptype, _) = lengths.dtype() else {
                panic!("primitive lengths");
            };
            let width = ptype.byte_width();
            let charge = 2 * width + 1 + 3000 * width + 3000_usize.div_ceil(8);
            let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge - 1));
            let res = MemoryConsumer::new("tight").register(&tight);
            let refused = vortex_array_decode_payload_bound(&array, rows.clone(), &res, &mut ctx);
            assert!(matches!(
                refused,
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(tight.reserved(), 0);
            let exact: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge));
            let res = MemoryConsumer::new("exact").register(&exact);
            let bound = vortex_array_decode_payload_bound(&array, rows.clone(), &res, &mut ctx);
            let want = payload + vortex_onpair::MAX_TOKEN_SIZE;
            assert_eq!(bound.expect("bound"), Some(want));
            assert_eq!(exact.reserved(), charge);
        }
    }
}
