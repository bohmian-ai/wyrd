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
    StrStore, fp128_opt_lo, hash_opt_bytes, mix_u64, mix_u128,
};
use super::top_k::BorrowedSortVal;
use super::vector::{
    DecodedSegment, DictValuesCache, PackColMode, VortexColumn, pack_fixed_col_into_u128,
};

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

    /// Whether [`Self::try_eq_fast`] always decides equality in registers
    /// without ever touching string storage or returning an error.
    const INFALLIBLE_EQ: bool = false;

    /// Zero/placeholder key value used to initialize fixed-size stack SWWC
    /// staging buffers without `unsafe`.
    const ZERO: Self;

    /// Returns `true` when this key carries a compressed `OnPair` string
    /// reference that must remain visible to mixed-dictionary redecoding.
    #[inline]
    fn is_compressed_key(self) -> bool {
        false
    }

    /// Attempts register-only equality between `self` and `other` without
    /// touching string storage or returning a `Result`, returning `None` when
    /// fallback byte/dictionary comparison via [`Self::try_eq_key`] is needed.
    #[inline]
    fn try_eq_fast(self, _other: Self) -> Option<bool> {
        None
    }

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
    if K::INFALLIBLE_EQ {
        let found = table.find(th, |&slot| {
            let s = slot as usize;
            if let Some((hashes_ref, hash)) = hashes
                && hashes_ref[s] != hash
            {
                return false;
            }
            keys[s].try_eq_fast(key).unwrap_or(false)
        });
        return Ok(found.map(|&slot| slot as usize));
    }
    let mut eq_err: Option<Box<DataFusionError>> = None;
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
        if let Some(eq) = keys[s].try_eq_fast(key) {
            return eq;
        }
        match keys[s].try_eq_key(key, store, scratch) {
            Ok(eq) => eq,
            Err(err) => {
                eq_err = Some(Box::new(err));
                false
            }
        }
    });
    if let Some(err) = eq_err {
        return Err(*err);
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
    const INFALLIBLE_EQ: bool = true;
    const ZERO: Self = ();
    #[inline]
    fn try_eq_fast(self, _other: Self) -> Option<bool> {
        Some(true)
    }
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
    const INFALLIBLE_EQ: bool = true;
    const ZERO: Self = 0;
    #[inline]
    fn try_eq_fast(self, other: Self) -> Option<bool> {
        Some(self == other)
    }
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
    const INFALLIBLE_EQ: bool = true;
    const ZERO: Self = 0;
    #[inline]
    fn try_eq_fast(self, other: Self) -> Option<bool> {
        Some(self == other)
    }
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
    const INFALLIBLE_EQ: bool = true;
    const ZERO: Self = 0;
    #[inline]
    fn try_eq_fast(self, other: Self) -> Option<bool> {
        Some(self == other)
    }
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

/// Register-only fast equality check for a hashed [`GermanStr`] pair.
///
/// Returns `Some(false)` when primary 64-bit hashes, null tags, or secondary
/// 64-bit `Fp128` fingerprints differ, `Some(true)` only on exact null or
/// bit-identical provenance (`to_u64_pair()`), and `None` when 128-bit
/// fingerprints match across distinct dictionary or arena representatives so
/// callers fall back to exact byte comparison via [`StrStore`].
#[inline]
fn try_eq_german_str_fast(a: GermanStr, a_hash: u64, b: GermanStr, b_hash: u64) -> Option<bool> {
    if a_hash != b_hash {
        return Some(false);
    }
    if a.is_null() || b.is_null() {
        return Some(a.is_null() && b.is_null());
    }
    if a.to_u64_pair() == b.to_u64_pair() {
        return Some(true);
    }
    if a.is_fp128() && b.is_fp128() && a.fp128_hi() != b.fp128_hi() {
        return Some(false);
    }
    None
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
    fn is_compressed_key(self) -> bool {
        self.str.is_compressed_ref()
    }

    #[inline]
    fn try_eq_fast(self, other: Self) -> Option<bool> {
        try_eq_german_str_fast(self.str, self.hash, other.str, other.hash)
    }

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
        if let Some(eq) = self.try_eq_fast(other) {
            return Ok(eq);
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
    fn is_compressed_key(self) -> bool {
        self.str.is_compressed_ref()
    }

    #[inline]
    fn try_eq_fast(self, other: Self) -> Option<bool> {
        if self.fixed != other.fixed {
            return Some(false);
        }
        try_eq_german_str_fast(self.str, self.str_hash, other.str, other.str_hash)
    }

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
        if let Some(eq) = self.try_eq_fast(other) {
            return Ok(eq);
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
    fn is_compressed_key(self) -> bool {
        self.1.str.is_compressed_ref()
    }

    #[inline]
    fn try_eq_fast(self, other: Self) -> Option<bool> {
        if self.0 != other.0 {
            return Some(false);
        }
        try_eq_german_str_fast(self.1.str, self.1.hash, other.1.str, other.1.hash)
    }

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
        if let Some(eq) = self.try_eq_fast(other) {
            return Ok(eq);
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

/// Extracts the optional non-null [`DictHandle`] for string slot `s_idx` from
/// one arena-backed composite key record `k`.
#[inline]
fn composite_str_handle(
    k: GermanStr,
    (fixed_bytes, valid_bytes, s_idx, handle_off): (usize, usize, usize, usize),
    store: &StrStore<'_>,
) -> Option<DictHandle> {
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
}

/// Decodes one string column from composite [`GermanStr`] records into an Arrow
/// string/binary array matching `dt`.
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
    let resolve_opt =
        |k: GermanStr| composite_str_handle(k, offsets, store).map(|h| store.dict_handle_bytes(h));

    let payload = || {
        let mut last: Option<(DictHandle, usize)> = None;
        let mut total = 0usize;
        for &k in keys {
            if let Some(handle) = composite_str_handle(k, offsets, store) {
                let len = if let Some((lh, ll)) = last
                    && lh == handle
                {
                    ll
                } else {
                    let l = store.dict_handle_bytes(handle).len();
                    last = Some((handle, l));
                    l
                };
                total += len;
            }
        }
        total
    };
    macro_rules! build_utf8 {
        ($builder:expr) => {{
            let mut b = $builder;
            let mut last: Option<(DictHandle, &str)> = None;
            for &k in keys {
                if let Some(handle) = composite_str_handle(k, offsets, store) {
                    if let Some((lh, ls)) = last
                        && lh == handle
                    {
                        b.append_value(ls);
                    } else {
                        let bytes = store.dict_handle_bytes(handle);
                        let s = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Execution(format!("invalid UTF-8 string key: {e}"))
                        })?;
                        last = Some((handle, s));
                        b.append_value(s);
                    }
                } else {
                    b.append_null();
                }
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
    let raw: ArrayRef = match col {
        VortexColumn::ArrowFallback { array, offset, len } => array.slice(*offset, *len),
        VortexColumn::OnPair { array, offset, len } => {
            let arr = array
                .clone()
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            arr.slice(*offset, *len)
        }
        VortexColumn::Primitive {
            array, offset, len, ..
        } => {
            let arr = array
                .clone()
                .into_array()
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            arr.slice(*offset, *len)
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
            source,
            source_offset,
            len,
            ..
        } => {
            let arr = source
                .clone()
                .execute_arrow(None, ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            arr.slice(*source_offset, *len)
        }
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
                let dict =
                    vortex::array::arrays::DictArray::try_new(codes.to_array_ref(), values.clone())
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let arr = dict
                    .into_array()
                    .execute_arrow(None, ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                arr.slice(*offset, *len)
            }
        }
    };
    if raw.data_type() == target_type {
        Ok(raw)
    } else {
        arrow::compute::cast(&raw, target_type)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
    }
}

/// Maximum per-lane byte footprint for [`CountFront`] (`256 KiB`, L2-resident).
pub(crate) const COUNT_FRONT_MAX_BYTES: usize = 256 << 10;

/// Maximum power-of-two slot count for [`CountFront`].
const COUNT_FRONT_MAX_SLOTS: usize = 4_096;

/// Minimum power-of-two slot count for [`CountFront`].
const COUNT_FRONT_MIN_SLOTS: usize = 64;

/// Single slot in [`CountFront`]; `count == 0` marks an unoccupied slot.
#[derive(Clone, Copy)]
struct CountFrontSlot<K: GroupKey> {
    /// Resident group key.
    key: K,
    /// Precomputed canonical 64-bit hash for O(1) eviction routing and fast reject.
    hash: u64,
    /// Accumulated row count (`0` means empty).
    count: u64,
}

impl<K: GroupKey> CountFrontSlot<K> {
    /// Empty slot sentinel.
    const EMPTY: Self = Self {
        key: K::ZERO,
        hash: 0,
        count: 0,
    };
}

/// Result of probing [`CountFront`] for one `(key, hash, run_len)` run.
pub(crate) enum CountFrontOutcome<K: GroupKey> {
    /// Folded into an existing slot or placed in an empty home slot.
    Absorbed,
    /// Evicted the smaller-count resident `(key, hash, count)` to admit the new key.
    Evicted(K, u64, u64),
    /// Front is bypassed (or key is compressed); emit directly to scatter.
    Bypass,
}

/// Bounded two-home local count-only pre-aggregation front with smaller-count
/// victim eviction and adaptive bypass on low-locality streams.
pub(crate) struct CountFront<K: GroupKey> {
    /// Power-of-two slot array (`empty` when bypassed).
    slots: Vec<CountFrontSlot<K>>,
    /// Right-shift extracting the top `log2(slots.len())` bits as the primary home.
    shift: u32,
    /// Bitmask `slots.len() - 1` wrapping the secondary home `(h0 + 1) & mask`.
    mask: usize,
    /// Probes observed since the current eviction window began.
    window_probes: u64,
    /// Evictions observed in the current window.
    window_evictions: u64,
    /// `true` once the table has evicted at least one resident entry.
    started_evicting: bool,
    /// `true` when permanently bypassed for this worker.
    bypass: bool,
}

impl<K: GroupKey> CountFront<K> {
    /// Creates a zero-allocation permanently bypassed [`CountFront`].
    #[inline]
    pub(crate) const fn bypassed() -> Self {
        Self {
            slots: Vec::new(),
            shift: 0,
            mask: 0,
            window_probes: 0,
            window_evictions: 0,
            started_evicting: false,
            bypass: true,
        }
    }

    /// Computes the largest power-of-two slot count in
    /// `[COUNT_FRONT_MIN_SLOTS, COUNT_FRONT_MAX_SLOTS]` fitting inside `budget`,
    /// or `0` when `budget` cannot hold `COUNT_FRONT_MIN_SLOTS`.
    #[inline]
    pub(crate) fn capacity_for_budget(budget: usize) -> usize {
        let slot_bytes = size_of::<CountFrontSlot<K>>().max(1);
        let raw = budget / slot_bytes;
        if raw < COUNT_FRONT_MIN_SLOTS {
            return 0;
        }
        let pow2 = 1usize << raw.ilog2();
        pow2.min(COUNT_FRONT_MAX_SLOTS)
    }

    /// Exact heap bytes required for `cap` slots.
    #[inline]
    pub(crate) const fn required_bytes(cap: usize) -> usize {
        cap.saturating_mul(size_of::<CountFrontSlot<K>>())
    }

    /// Allocates an empty [`CountFront`] with power-of-two `cap` slots.
    pub(crate) fn with_capacity(cap: usize) -> Self {
        debug_assert!(cap.is_power_of_two() && cap >= 2);
        let bits = cap.trailing_zeros();
        let mut slots = Vec::with_capacity(cap);
        slots.resize(cap, CountFrontSlot::EMPTY);
        Self {
            slots,
            shift: 64 - bits,
            mask: cap - 1,
            window_probes: 0,
            window_evictions: 0,
            started_evicting: false,
            bypass: false,
        }
    }

    /// Returns exact heap bytes currently retained by [`Self::slots`] in `O(1)`.
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<CountFrontSlot<K>>())
    }

    /// Compares two keys using register-only [`GroupKey::try_eq_fast`] before
    /// falling back to [`GroupKey::try_eq_key`].
    ///
    /// # Errors
    ///
    /// Propagates lazy front-coded resolution errors from [`GroupKey::try_eq_key`].
    #[inline]
    fn eq_keys(
        a: K,
        b: K,
        store: &StrStore<'_>,
        cmp_scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<bool> {
        if let Some(eq) = a.try_eq_fast(b) {
            return Ok(eq);
        }
        a.try_eq_key(b, store, cmp_scratch)
    }

    /// Probes both adjacent home slots for `(key, hash)`, folding `run_len` on
    /// hit, inserting on empty home, or evicting the smaller-count occupant.
    ///
    /// # Errors
    ///
    /// Propagates lazy front-coded dictionary resolution failures during
    /// hash-collision equality checks.
    #[inline]
    pub(crate) fn probe_or_evict(
        &mut self,
        key: K,
        hash: u64,
        run_len: u64,
        store: &StrStore<'_>,
        cmp_scratch: &mut StrComparisonScratch,
    ) -> DataFusionResult<CountFrontOutcome<K>> {
        if self.bypass || self.slots.is_empty() || key.is_compressed_key() {
            return Ok(CountFrontOutcome::Bypass);
        }
        let h0 = usize::from(u16::try_from(hash >> self.shift).expect("front index fits in u16"));
        let h1 = (h0 + 1) & self.mask;
        for idx in [h0, h1] {
            let slot = &mut self.slots[idx];
            if slot.count == 0 {
                *slot = CountFrontSlot {
                    key,
                    hash,
                    count: run_len,
                };
                self.window_probes += u64::from(self.started_evicting);
                return Ok(CountFrontOutcome::Absorbed);
            }
            if slot.hash == hash && Self::eq_keys(slot.key, key, store, cmp_scratch)? {
                if let Some(sum) = slot.count.checked_add(run_len) {
                    slot.count = sum;
                    self.window_probes += u64::from(self.started_evicting);
                    return Ok(CountFrontOutcome::Absorbed);
                }
                let prev = slot.count;
                slot.count = run_len;
                return Ok(CountFrontOutcome::Evicted(slot.key, slot.hash, prev));
            }
        }
        let victim = if self.slots[h0].count <= self.slots[h1].count {
            h0
        } else {
            h1
        };
        let evicted = std::mem::replace(
            &mut self.slots[victim],
            CountFrontSlot {
                key,
                hash,
                count: run_len,
            },
        );
        self.started_evicting = true;
        self.window_probes += 1;
        self.window_evictions += 1;
        Ok(CountFrontOutcome::Evicted(
            evicted.key,
            evicted.hash,
            evicted.count,
        ))
    }

    /// Evaluates whether the completed probe window exhibited low locality
    /// (`> 90%` eviction rate), signaling the caller to drain and switch to
    /// direct bypass mode.
    #[inline]
    pub(crate) fn observe_bypass(&mut self) -> bool {
        let win = (self.slots.len() as u64).saturating_mul(2);
        if self.window_probes < win {
            return false;
        }
        let poor = self.window_evictions.saturating_mul(10) > self.window_probes.saturating_mul(9);
        self.window_probes = 0;
        self.window_evictions = 0;
        poor
    }

    /// Drains every occupied slot into `emit(key, hash, count)` and releases
    /// the slot vector.
    pub(crate) fn drain_into(self, mut emit: impl FnMut(K, u64, u64)) {
        for slot in self.slots {
            if slot.count > 0 {
                emit(slot.key, slot.hash, slot.count);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::vortex_engine::german_str::{STR_NULL_HASH, SharedBorrowedDictRegistry};
    use crate::oracle::vortex_engine::partitions::{
        merge_scatter_metrics_snapshot, reset_merge_scatter_metrics,
    };
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use vortex::array::arrays::VarBinViewArray;

    /// Verifies `try_eq_fast` and `try_eq_key` preserve register-only fast paths
    /// for identical provenance / mismatched secondary fingerprints while falling
    /// back to exact byte comparison on cross-dictionary 128-bit collisions.
    fn assert_fp128_key_collision_semantics<K: GroupKey>(
        a: K,
        a_same_prov: K,
        b_diff_bytes: K,
        b_same_bytes: K,
        b_diff_hi: K,
        store: &StrStore<'_>,
        cmp: &mut StrComparisonScratch,
    ) {
        reset_merge_scatter_metrics();
        assert_eq!(a.try_eq_fast(a_same_prov), Some(true));
        assert_eq!(a.try_eq_fast(b_diff_hi), Some(false));
        assert_eq!(
            merge_scatter_metrics_snapshot().str_store_eq_calls,
            0,
            "identical provenance and mismatched fp128_hi must decide in registers"
        );

        assert_eq!(a.try_eq_fast(b_diff_bytes), None);
        assert_eq!(a.try_eq_fast(b_same_bytes), None);
        assert!(
            !a.try_eq_key(b_diff_bytes, store, cmp)
                .expect("diff collision")
        );
        assert!(
            a.try_eq_key(b_same_bytes, store, cmp)
                .expect("same collision")
        );
        assert_eq!(
            merge_scatter_metrics_snapshot().str_store_eq_calls,
            2,
            "cross-dict matching 128-bit fingerprints must fall back to StrStore"
        );
    }

    /// Injects identical primary and secondary 128-bit fingerprints for unequal
    /// strings across two dictionaries and verifies exact separation across
    /// `HashedGermanStr`, `CompactFixed64StrKey`, `(u128, HashedGermanStr)`,
    /// and `CountFront`.
    #[test]
    fn fp128_cross_dict_collision_preserves_exact_group_separation() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let reg = SharedBorrowedDictRegistry::new(&pool, false);
        let mut ctx = vortex::array::ExecutionCtx::new(vortex::session::VortexSession::empty());
        let d0 = VarBinViewArray::from_iter_str(["alpha_collision_payload_0"]).into_array();
        let d1 = VarBinViewArray::from_iter_str([
            "bravo_collision_payload_1",
            "alpha_collision_payload_0",
        ])
        .into_array();
        let (slot0, _) = reg.get_or_decode_varbinview(&d0, &mut ctx).expect("dict0");
        let (slot1, _) = reg.get_or_decode_varbinview(&d1, &mut ctx).expect("dict1");
        assert_ne!(slot0, slot1);
        let frozen = reg.freeze().expect("freeze");
        let store = StrStore::new(frozen.as_slice(), &[]);
        let mut cmp = StrComparisonScratch::default();

        let (fp_lo, fp_hi) = (0xdead_beef_cafe_babe_u64, 0x1122_3344_5566_7788_u64);
        let a = HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot0, 0, fp_hi), fp_lo);
        let a_same = HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot0, 0, fp_hi), fp_lo);
        let b_diff = HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot1, 0, fp_hi), fp_lo);
        let b_same = HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot1, 1, fp_hi), fp_lo);
        let b_diff_hi =
            HashedGermanStr::new(GermanStr::from_fp128_dict_entry(slot1, 0, fp_hi ^ 1), fp_lo);

        assert_fp128_key_collision_semantics(
            a, a_same, b_diff, b_same, b_diff_hi, &store, &mut cmp,
        );
        let c64 = |h: HashedGermanStr| CompactFixed64StrKey::new(7, h.str, h.hash);
        assert_fp128_key_collision_semantics(
            c64(a),
            c64(a_same),
            c64(b_diff),
            c64(b_same),
            c64(b_diff_hi),
            &store,
            &mut cmp,
        );
        assert_eq!(
            c64(a).try_eq_fast(CompactFixed64StrKey::new(8, a.str, a.hash)),
            Some(false)
        );
        assert_fp128_key_collision_semantics(
            (7u128, a),
            (7u128, a_same),
            (7u128, b_diff),
            (7u128, b_same),
            (7u128, b_diff_hi),
            &store,
            &mut cmp,
        );
        assert_eq!((7u128, a).try_eq_fast((8u128, a)), Some(false));

        let null_fp = HashedGermanStr::new(GermanStr::FP128_NULL, STR_NULL_HASH);
        let non_null_same_hash = HashedGermanStr::new(
            GermanStr::from_fp128_dict_entry(slot0, 0, fp_hi),
            STR_NULL_HASH,
        );
        assert_eq!(null_fp.try_eq_fast(null_fp), Some(true));
        assert_eq!(null_fp.try_eq_fast(non_null_same_hash), Some(false));
        assert_eq!(c64(null_fp).try_eq_fast(c64(null_fp)), Some(true));
        assert_eq!(
            c64(null_fp).try_eq_fast(c64(non_null_same_hash)),
            Some(false)
        );
        assert_eq!((7u128, null_fp).try_eq_fast((7u128, null_fp)), Some(true));
        assert_eq!(
            (7u128, null_fp).try_eq_fast((7u128, non_null_same_hash)),
            Some(false)
        );

        let mut front = CountFront::<HashedGermanStr>::with_capacity(64);
        for (k, count) in [(a, 3u64), (b_diff, 5), (b_same, 7), (a_same, 2)] {
            let outcome = front
                .probe_or_evict(k, fp_lo, count, &store, &mut cmp)
                .expect("front probe");
            assert!(matches!(outcome, CountFrontOutcome::Absorbed));
        }
        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        front.drain_into(|k, _, count| {
            let s = store
                .try_with_opt_bytes(k.str, &mut cmp.left, |opt| {
                    String::from_utf8_lossy(opt.expect("non-null")).into_owned()
                })
                .expect("resolve");
            *counts.entry(s).or_insert(0) += count;
        });
        assert_eq!(
            counts,
            BTreeMap::from([
                ("alpha_collision_payload_0".to_owned(), 12),
                ("bravo_collision_payload_1".to_owned(), 5),
            ])
        );
    }
}
