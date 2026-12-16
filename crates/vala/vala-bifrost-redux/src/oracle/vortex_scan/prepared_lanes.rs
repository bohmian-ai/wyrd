//! Prepared 1,024-row scan lanes, reusable outer-loop storage, unified
//! dictionary fingerprint/length bindings, and late-materialization inputs.

pub(crate) mod dict;
pub(crate) mod late_mat;
#[cfg(test)]
pub(crate) mod selection;

use std::ops::Range;

use datafusion::error::Result as DataFusionResult;
use vortex::array::dtype::{DType, PType};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef, ExecutionCtx};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, PreparedPrimitive, PrimitiveTile, PrimitiveTileScratch, TileValidity,
};
use vortex::error::VortexResult;

#[cfg(test)]
use self::selection::PreparedSelectionScratch;
use crate::oracle::fused::memory::FusedReservation;

/// Rows per prepared scan tile (`1,024`).
pub(crate) const TILE_ROWS: usize = FL_CHUNK_SIZE;

/// Rows per logical granule (`8,192`).
pub(crate) const GRANULE_ROWS: usize = 8_192;

/// Returns whether row `idx` is valid under `validity`.
#[inline]
#[must_use]
pub(crate) const fn tile_row_valid(validity: TileValidity<'_>, idx: usize) -> bool {
    match validity {
        TileValidity::AllValid => true,
        TileValidity::AllNull => false,
        TileValidity::Mask(mask) => mask[idx],
    }
}

/// Reusable prepared storage allocated once outside tile loops.
///
/// Subsequent 1,024-row tile decodes (including partial tails and dictionary
/// code/fingerprint/Q27 length passes) borrow from these fixed-size buffers with
/// zero heap allocations.
pub(crate) struct PreparedLaneStorage {
    /// Reusable `i8` FastLanes scratch.
    pub(crate) i8_scratch: Box<PrimitiveTileScratch<i8>>,
    /// Reusable `i16` FastLanes scratch.
    pub(crate) i16_scratch: Box<PrimitiveTileScratch<i16>>,
    /// Reusable `i32` FastLanes scratch.
    pub(crate) i32_scratch: Box<PrimitiveTileScratch<i32>>,
    /// Reusable `i64` FastLanes scratch.
    pub(crate) i64_scratch: Box<PrimitiveTileScratch<i64>>,
    /// Reusable `u8` FastLanes scratch.
    pub(crate) u8_scratch: Box<PrimitiveTileScratch<u8>>,
    /// Reusable `u16` FastLanes scratch.
    pub(crate) u16_scratch: Box<PrimitiveTileScratch<u16>>,
    /// Reusable `u32` FastLanes scratch.
    pub(crate) u32_scratch: Box<PrimitiveTileScratch<u32>>,
    /// Reusable `u64` FastLanes scratch.
    pub(crate) u64_scratch: Box<PrimitiveTileScratch<u64>>,
    /// Reusable `u32` dictionary codes buffer (`TILE_ROWS`).
    pub(crate) codes_u32: Box<[u32; TILE_ROWS]>,
    /// Reusable selected dictionary codes buffer (`TILE_ROWS`).
    pub(crate) selected_codes: Box<[u32; TILE_ROWS]>,
    /// Reusable conjoined code validity buffer (`TILE_ROWS`).
    pub(crate) code_valid: Box<[bool; TILE_ROWS]>,
    /// Reusable SipHash-2-4-128 fingerprint buffer (`TILE_ROWS`).
    pub(crate) fingerprints: Box<[[u64; 2]; TILE_ROWS]>,
    /// Reusable dictionary length buffer (`TILE_ROWS`).
    pub(crate) lengths: Box<[u32; TILE_ROWS]>,
    /// Reusable selected tile-local row indices (`TILE_ROWS`).
    pub(crate) selected_rows: Box<[u32; TILE_ROWS]>,
    /// Reusable granule-level selection state.
    #[cfg(test)]
    pub(crate) selection: PreparedSelectionScratch,
    /// Optional governed reservation covering all pre-allocated scratch.
    reservation: Option<FusedReservation>,
}

impl PreparedLaneStorage {
    /// Exact byte footprint of the fixed-size heap buffers owned by
    /// [`PreparedLaneStorage`].
    #[must_use]
    pub(crate) fn fixed_bytes() -> usize {
        let base = size_of::<PrimitiveTileScratch<i8>>()
            .saturating_add(size_of::<PrimitiveTileScratch<i16>>())
            .saturating_add(size_of::<PrimitiveTileScratch<i32>>())
            .saturating_add(size_of::<PrimitiveTileScratch<i64>>())
            .saturating_add(size_of::<PrimitiveTileScratch<u8>>())
            .saturating_add(size_of::<PrimitiveTileScratch<u16>>())
            .saturating_add(size_of::<PrimitiveTileScratch<u32>>())
            .saturating_add(size_of::<PrimitiveTileScratch<u64>>())
            .saturating_add(size_of::<[u32; TILE_ROWS]>().saturating_mul(3))
            .saturating_add(size_of::<[bool; TILE_ROWS]>())
            .saturating_add(size_of::<[[u64; 2]; TILE_ROWS]>())
            .saturating_add(size_of::<[u32; TILE_ROWS]>());
        #[cfg(test)]
        let base = base.saturating_add(GRANULE_ROWS.saturating_mul(size_of::<u32>()));
        base
    }

    /// Allocates reusable tile storage once outside tile loops, pre-admitting
    /// [`Self::fixed_bytes`] against `reservation` when provided.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `reservation` refuses the pre-admission charge before allocating.
    pub(crate) fn try_new(mut reservation: Option<FusedReservation>) -> DataFusionResult<Self> {
        let needed = Self::fixed_bytes();
        if let Some(res) = reservation.as_mut() {
            let target = res.reserved().saturating_add(needed);
            res.sync_exact(target)?;
        }
        Ok(Self {
            i8_scratch: Box::default(),
            i16_scratch: Box::default(),
            i32_scratch: Box::default(),
            i64_scratch: Box::default(),
            u8_scratch: Box::default(),
            u16_scratch: Box::default(),
            u32_scratch: Box::default(),
            u64_scratch: Box::default(),
            codes_u32: Box::new([0_u32; TILE_ROWS]),
            selected_codes: Box::new([0_u32; TILE_ROWS]),
            code_valid: Box::new([false; TILE_ROWS]),
            fingerprints: Box::new([[0_u64, 0_u64]; TILE_ROWS]),
            lengths: Box::new([0_u32; TILE_ROWS]),
            selected_rows: Box::new([0_u32; TILE_ROWS]),
            #[cfg(test)]
            selection: PreparedSelectionScratch::new(),
            reservation,
        })
    }

    /// Allocates unpooled reusable tile storage for standalone unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_unpooled() -> Self {
        Self::try_new(None).expect("unpooled PreparedLaneStorage cannot fail admission")
    }

    /// Returns the total heap bytes currently reserved on this storage.
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservation
            .as_ref()
            .map_or(0, FusedReservation::reserved)
    }
}

/// Borrowed 1,024-row decoded primitive tile view across all 8 integer widths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreparedPrimitiveTile<'a> {
    /// Signed 8-bit integer tile.
    I8(PrimitiveTile<'a, i8>),
    /// Signed 16-bit integer tile.
    I16(PrimitiveTile<'a, i16>),
    /// Signed 32-bit integer tile.
    I32(PrimitiveTile<'a, i32>),
    /// Signed 64-bit integer tile.
    I64(PrimitiveTile<'a, i64>),
    /// Unsigned 8-bit integer tile.
    U8(PrimitiveTile<'a, u8>),
    /// Unsigned 16-bit integer tile.
    U16(PrimitiveTile<'a, u16>),
    /// Unsigned 32-bit integer tile.
    U32(PrimitiveTile<'a, u32>),
    /// Unsigned 64-bit integer tile.
    U64(PrimitiveTile<'a, u64>),
}

/// Prepared 1,024-row primitive column lane supporting `Primitive`,
/// `BitPacked`, `BitPackedV2`, `FoR`, `RLE`, `Constant`, `Patches`, `Slice`,
/// `Tail`, and conjoined `ancestors` validity.
pub(crate) enum PreparedPrimitiveAny {
    /// Signed 8-bit prepared lane.
    I8(PreparedPrimitive<i8>),
    /// Signed 16-bit prepared lane.
    I16(PreparedPrimitive<i16>),
    /// Signed 32-bit prepared lane.
    I32(PreparedPrimitive<i32>),
    /// Signed 64-bit prepared lane.
    I64(PreparedPrimitive<i64>),
    /// Unsigned 8-bit prepared lane.
    U8(PreparedPrimitive<u8>),
    /// Unsigned 16-bit prepared lane.
    U16(PreparedPrimitive<u16>),
    /// Unsigned 32-bit prepared lane.
    U32(PreparedPrimitive<u32>),
    /// Unsigned 64-bit prepared lane.
    U64(PreparedPrimitive<u64>),
}

impl PreparedPrimitiveAny {
    /// Prepares `array` with conjoined `ancestors` validity once before tile
    /// loops, returning `Ok(None)` for unsupported dtypes or encodings.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if encoding metadata, patches, references, or
    /// validity execution fails.
    pub(crate) fn try_open(
        array: ArrayRef,
        ancestors: &[Validity],
        ctx: &mut ExecutionCtx,
    ) -> VortexResult<Option<Self>> {
        let DType::Primitive(ptype, _) = array.dtype() else {
            return Ok(None);
        };
        match ptype {
            PType::I8 => Ok(PreparedPrimitive::<i8>::try_new(array, ancestors, ctx)?.map(Self::I8)),
            PType::I16 => {
                Ok(PreparedPrimitive::<i16>::try_new(array, ancestors, ctx)?.map(Self::I16))
            }
            PType::I32 => {
                Ok(PreparedPrimitive::<i32>::try_new(array, ancestors, ctx)?.map(Self::I32))
            }
            PType::I64 => {
                Ok(PreparedPrimitive::<i64>::try_new(array, ancestors, ctx)?.map(Self::I64))
            }
            PType::U8 => Ok(PreparedPrimitive::<u8>::try_new(array, ancestors, ctx)?.map(Self::U8)),
            PType::U16 => {
                Ok(PreparedPrimitive::<u16>::try_new(array, ancestors, ctx)?.map(Self::U16))
            }
            PType::U32 => {
                Ok(PreparedPrimitive::<u32>::try_new(array, ancestors, ctx)?.map(Self::U32))
            }
            PType::U64 => {
                Ok(PreparedPrimitive::<u64>::try_new(array, ancestors, ctx)?.map(Self::U64))
            }
            PType::F16 | PType::F32 | PType::F64 => Ok(None),
        }
    }

    /// Returns the total number of logical rows in this prepared lane.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::I8(p) => p.len(),
            Self::I16(p) => p.len(),
            Self::I32(p) => p.len(),
            Self::I64(p) => p.len(),
            Self::U8(p) => p.len(),
            Self::U16(p) => p.len(),
            Self::U32(p) => p.len(),
            Self::U64(p) => p.len(),
        }
    }

    /// Decodes logical row range `rows` (`<= 1,024` rows) into `storage` with
    /// zero heap allocations, zero `ExecutionCtx`, and zero IO.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `rows` is out of bounds, exceeds `TILE_ROWS`,
    /// or contains an invalid RLE index.
    pub(crate) fn decode_tile<'a>(
        &self,
        rows: Range<usize>,
        storage: &'a mut PreparedLaneStorage,
    ) -> VortexResult<PreparedPrimitiveTile<'a>> {
        match self {
            Self::I8(p) => Ok(PreparedPrimitiveTile::I8(
                p.decode_tile(rows, &mut storage.i8_scratch)?,
            )),
            Self::I16(p) => Ok(PreparedPrimitiveTile::I16(
                p.decode_tile(rows, &mut storage.i16_scratch)?,
            )),
            Self::I32(p) => Ok(PreparedPrimitiveTile::I32(
                p.decode_tile(rows, &mut storage.i32_scratch)?,
            )),
            Self::I64(p) => Ok(PreparedPrimitiveTile::I64(
                p.decode_tile(rows, &mut storage.i64_scratch)?,
            )),
            Self::U8(p) => Ok(PreparedPrimitiveTile::U8(
                p.decode_tile(rows, &mut storage.u8_scratch)?,
            )),
            Self::U16(p) => Ok(PreparedPrimitiveTile::U16(
                p.decode_tile(rows, &mut storage.u16_scratch)?,
            )),
            Self::U32(p) => Ok(PreparedPrimitiveTile::U32(
                p.decode_tile(rows, &mut storage.u32_scratch)?,
            )),
            Self::U64(p) => Ok(PreparedPrimitiveTile::U64(
                p.decode_tile(rows, &mut storage.u64_scratch)?,
            )),
        }
    }
}
