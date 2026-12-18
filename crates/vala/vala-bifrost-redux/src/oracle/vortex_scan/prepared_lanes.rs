//! Prepared 1,024-row scan lanes, reusable outer-loop storage, unified
//! dictionary fingerprint/length bindings, and late-materialization inputs.

pub(crate) mod dict;
pub(crate) mod late_mat;
#[cfg(test)]
pub(crate) mod selection;

use std::ops::Range;

use datafusion::error::DataFusionError;
use vortex::array::dtype::{DType, PType};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef, ExecutionCtx, IntoArray as _};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, PreparedPrimitive, PrimitiveTile, PrimitiveTileScratch, TileValidity,
};
use vortex::error::{VortexError, VortexResult};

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

/// Reusable prepared tile storage whose buffers are allocated on first use.
///
/// Each per-width FastLanes scratch and dictionary tile buffer is admitted
/// against the optional reservation and allocated the first time a decode
/// touches it, then reused by every later 1,024-row tile (including partial
/// tails and dictionary code/fingerprint/Q27 length passes) with zero heap
/// allocations. Widths and dictionary buffers a query never decodes cost 0 B;
/// dropping the storage releases every charged byte.
pub(crate) struct PreparedLaneStorage {
    /// Lazily allocated `i8` FastLanes scratch.
    i8_scratch: Option<Box<PrimitiveTileScratch<i8>>>,
    /// Lazily allocated `i16` FastLanes scratch.
    i16_scratch: Option<Box<PrimitiveTileScratch<i16>>>,
    /// Lazily allocated `i32` FastLanes scratch.
    i32_scratch: Option<Box<PrimitiveTileScratch<i32>>>,
    /// Lazily allocated `i64` FastLanes scratch.
    i64_scratch: Option<Box<PrimitiveTileScratch<i64>>>,
    /// Lazily allocated `u8` FastLanes scratch.
    u8_scratch: Option<Box<PrimitiveTileScratch<u8>>>,
    /// Lazily allocated `u16` FastLanes scratch.
    u16_scratch: Option<Box<PrimitiveTileScratch<u16>>>,
    /// Lazily allocated `u32` FastLanes scratch.
    u32_scratch: Option<Box<PrimitiveTileScratch<u32>>>,
    /// Lazily allocated `u64` FastLanes scratch.
    u64_scratch: Option<Box<PrimitiveTileScratch<u64>>>,
    /// Lazily allocated `u32` dictionary codes buffer (`TILE_ROWS`).
    codes_u32: Option<Box<[u32; TILE_ROWS]>>,
    /// Lazily allocated selected dictionary codes buffer (`TILE_ROWS`).
    selected_codes: Option<Box<[u32; TILE_ROWS]>>,
    /// Lazily allocated conjoined code validity buffer (`TILE_ROWS`).
    code_valid: Option<Box<[bool; TILE_ROWS]>>,
    /// Lazily allocated SipHash-2-4-128 fingerprint buffer (`TILE_ROWS`).
    fingerprints: Option<Box<[[u64; 2]; TILE_ROWS]>>,
    /// Lazily allocated dictionary length buffer (`TILE_ROWS`).
    lengths: Option<Box<[u32; TILE_ROWS]>>,
    /// Lazily allocated selected tile-local row indices (`TILE_ROWS`).
    selected_rows: Option<Box<[u32; TILE_ROWS]>>,
    /// Optional governed reservation charged once per allocated buffer.
    reservation: Option<FusedReservation>,
}

impl PreparedLaneStorage {
    /// Creates empty storage that charges each buffer to `reservation` on its
    /// first use; nothing is reserved or allocated here.
    #[must_use]
    pub(crate) const fn new(reservation: Option<FusedReservation>) -> Self {
        Self {
            i8_scratch: None,
            i16_scratch: None,
            i32_scratch: None,
            i64_scratch: None,
            u8_scratch: None,
            u16_scratch: None,
            u32_scratch: None,
            u64_scratch: None,
            codes_u32: None,
            selected_codes: None,
            code_valid: None,
            fingerprints: None,
            lengths: None,
            selected_rows: None,
            reservation,
        }
    }

    /// Creates unpooled storage for standalone unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new_unpooled() -> Self {
        Self::new(None)
    }

    /// Returns the total heap bytes currently reserved on this storage.
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservation
            .as_ref()
            .map_or(0, FusedReservation::reserved)
    }
}

/// Allocates one zeroed `u32` tile buffer (`TILE_ROWS`).
fn zeroed_u32_tile() -> Box<[u32; TILE_ROWS]> {
    Box::new([0_u32; TILE_ROWS])
}

/// Returns the dictionary code and conjoined code-validity buffers, charging
/// `reservation` and allocating each on first use.
///
/// # Errors
///
/// Returns a Vortex error if `reservation` refuses a first-use charge.
fn lazy_code_buffers<'a>(
    codes: &'a mut Option<Box<[u32; TILE_ROWS]>>,
    valid: &'a mut Option<Box<[bool; TILE_ROWS]>>,
    reservation: &mut Option<FusedReservation>,
) -> VortexResult<(&'a mut [u32; TILE_ROWS], &'a mut [bool; TILE_ROWS])> {
    let codes = lazy_buffer(codes, reservation, zeroed_u32_tile)?;
    let valid = lazy_buffer(valid, reservation, || Box::new([false; TILE_ROWS]))?;
    Ok((codes, valid))
}

/// Returns the buffer in `slot`, first admitting `size_of::<T>()` against
/// `reservation` and only then allocating it with `init` when `slot` is empty.
///
/// # Errors
///
/// Returns a Vortex error wrapping
/// [`datafusion::error::DataFusionError::ResourcesExhausted`] when
/// `reservation` refuses the first-use charge; nothing is allocated then.
fn lazy_buffer<'a, T>(
    slot: &'a mut Option<Box<T>>,
    reservation: &mut Option<FusedReservation>,
    init: impl FnOnce() -> Box<T>,
) -> VortexResult<&'a mut T> {
    if slot.is_none()
        && let Some(res) = reservation.as_mut()
    {
        res.try_grow(size_of::<T>())
            .map_err(VortexError::external)?;
    }
    Ok(slot.get_or_insert_with(init).as_mut())
}

/// Converts a lane or Vortex error into the [`DataFusionError`] an operator
/// returns.
///
/// This is the single Vortex-to-DataFusion boundary for lane work: a
/// [`DataFusionError::ResourcesExhausted`] refusal that [`lazy_buffer`]
/// wrapped as a Vortex error is recovered from the source chain and returned
/// unwrapped, so memory-pressure recovery and callers see the same variant as
/// a direct pool refusal. Every other error becomes
/// [`DataFusionError::External`].
pub(crate) fn df_vortex_err(err: VortexError) -> DataFusionError {
    let external = DataFusionError::External(Box::new(err));
    match external.find_root() {
        DataFusionError::ResourcesExhausted(message) => {
            DataFusionError::ResourcesExhausted(message.clone())
        }
        _ => external,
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

    /// Prepares integer `array` like [`Self::try_open`], first decoding an
    /// encoding no prepared lane reads directly (for example `ZigZag`,
    /// `Sparse`, `Delta`, or `Masked`) to canonical primitive storage. The
    /// canonical values and validity are charged to `window` before they are
    /// built and stay charged until the caller releases `window`, so an
    /// integer span never needs the generic Arrow decode. Floating-point and
    /// non-primitive arrays return `Ok(None)` and keep the caller's governed
    /// fallback.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when `window` refuses
    /// the canonical decode, and a converted Vortex error when decoding or
    /// preparing the lane fails.
    pub(crate) fn try_open_admitted(
        array: ArrayRef,
        ancestors: &[Validity],
        window: &mut FusedReservation,
        ctx: &mut ExecutionCtx,
    ) -> Result<Option<Self>, DataFusionError> {
        if let Some(lane) = Self::try_open(array.clone(), ancestors, ctx).map_err(df_vortex_err)? {
            return Ok(Some(lane));
        }
        let DType::Primitive(ptype, _) = array.dtype() else {
            return Ok(None);
        };
        if !ptype.is_int() {
            return Ok(None);
        }
        let rows = array.len();
        window.try_grow(rows.saturating_mul(ptype.byte_width()) + rows.div_ceil(8))?;
        let canonical = array
            .execute::<vortex::array::arrays::PrimitiveArray>(ctx)
            .map_err(df_vortex_err)?;
        Self::try_open(canonical.into_array(), ancestors, ctx).map_err(df_vortex_err)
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
    /// zero `ExecutionCtx` and zero IO; only the first decode of a width
    /// allocates that width's scratch.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `rows` is out of bounds, exceeds `TILE_ROWS`,
    /// contains an invalid RLE index, or the storage reservation refuses this
    /// width's first-use scratch charge.
    pub(crate) fn decode_tile<'a>(
        &self,
        rows: Range<usize>,
        storage: &'a mut PreparedLaneStorage,
    ) -> VortexResult<PreparedPrimitiveTile<'a>> {
        match self {
            Self::I8(p) => Ok(PreparedPrimitiveTile::I8(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.i8_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
            Self::I16(p) => Ok(PreparedPrimitiveTile::I16(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.i16_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
            Self::I32(p) => Ok(PreparedPrimitiveTile::I32(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.i32_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
            Self::I64(p) => Ok(PreparedPrimitiveTile::I64(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.i64_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
            Self::U8(p) => Ok(PreparedPrimitiveTile::U8(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.u8_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
            Self::U16(p) => Ok(PreparedPrimitiveTile::U16(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.u16_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
            Self::U32(p) => Ok(PreparedPrimitiveTile::U32(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.u32_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
            Self::U64(p) => Ok(PreparedPrimitiveTile::U64(p.decode_tile(
                rows,
                lazy_buffer(
                    &mut storage.u64_scratch,
                    &mut storage.reservation,
                    Box::default,
                )?,
            )?)),
        }
    }
}
