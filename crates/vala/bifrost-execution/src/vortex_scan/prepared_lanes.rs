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

use crate::fused::memory::FusedReservation;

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

/// Per-column context passed to [`decode_column_with_prepared_lane`].
struct PreparedLaneColumnCtx<'a> {
    /// Immutable file identity for the currently active morsel, if known.
    file_identity: Option<crate::storage::file_cache::ObjectIdentity>,
    /// Projected column index within `needed_scan_cols`.
    col_idx: usize,
    /// Optional parent `StructArray` validity mask and starting row offset
    /// within that mask when the parent struct carries nulls.
    parent_validity: Option<(&'a vortex::mask::Mask, usize)>,
}

/// Attempts to build a native non-lane [`super::vector::VortexColumn`]
/// (`Constant`, `Dict`, `OnPair`, `RunEnd`, or FastLanes `PackedPrimitive`)
/// when no parent validity mask must be intersected.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex code or validity execution fails.
fn try_build_native_column_without_lane(
    arr: &ArrayRef,
    offset: usize,
    len: usize,
    ctx: &mut ExecutionCtx,
) -> datafusion::error::Result<Option<super::vector::VortexColumn>> {
    use super::vector;
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::{Constant, Slice};

    if let Some(constant) = arr.as_opt::<Constant>() {
        let mut scalar = constant.scalar().clone();
        while let Some(ext) = scalar.as_extension_opt() {
            scalar = ext.to_storage_scalar();
        }
        return Ok(Some(vector::VortexColumn::Constant { scalar, len }));
    }
    if let Some(dict_col) = vector::try_build_dict_column(arr, offset, len, ctx)? {
        return Ok(Some(dict_col));
    }
    let mut unwrapped_arr = vector::unwrap_shared(arr.clone());
    let mut unwrapped_off = offset;
    while let Some(sliced) = unwrapped_arr.as_opt::<Slice>() {
        unwrapped_off += sliced.slice_range().start;
        unwrapped_arr = vector::unwrap_shared(sliced.child().clone());
    }
    if unwrapped_arr.as_opt::<vortex_onpair::OnPair>().is_some() {
        return Ok(Some(vector::VortexColumn::OnPair {
            array: unwrapped_arr,
            offset: unwrapped_off,
            len,
        }));
    }
    let storage = vector::unwrap_prim_extension(unwrapped_arr);
    if let Some(ree_col) = vector::try_build_run_end_column(&storage, unwrapped_off, len, ctx)? {
        return Ok(Some(ree_col));
    }
    if vector::is_streamable_packed_int(&storage) {
        let validity = storage
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(storage.len(), ctx)
            .map_err(df_vortex_err)?;
        return Ok(Some(vector::VortexColumn::PackedPrimitive {
            array: storage,
            validity,
            offset: unwrapped_off,
            len,
        }));
    }
    Ok(None)
}

/// Decodes one peeled column window through `lane`, preserving compatible
/// preparation across windows while enforcing file, child, dictionary-slice,
/// physical-type, and parent/child validity rebind boundaries.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if lane binding, window decoding,
/// validity execution, or Arrow conversion fails.
fn decode_column_with_prepared_lane(
    arr: &ArrayRef,
    offset: usize,
    len: usize,
    lane_ctx: PreparedLaneColumnCtx<'_>,
    lane: &mut super::PreparedDecodeLane,
    ctx: &mut ExecutionCtx,
) -> datafusion::error::Result<super::vector::VortexColumn> {
    use super::vector;
    use vortex::array::arrays::slice::SliceArraySlotsExt as _;
    use vortex::array::arrays::{PrimitiveArray, Slice};
    use vortex::arrow::ExecuteArrowExt as _;

    if lane_ctx.parent_validity.is_none()
        && let Some(native) = try_build_native_column_without_lane(arr, offset, len, ctx)?
    {
        return Ok(native);
    }

    let mut unwrapped_arr = vector::unwrap_shared(arr.clone());
    let mut unwrapped_off = offset;
    while let Some(sliced) = unwrapped_arr.as_opt::<Slice>() {
        unwrapped_off += sliced.slice_range().start;
        unwrapped_arr = vector::unwrap_shared(sliced.child().clone());
    }
    let storage = vector::unwrap_prim_extension(unwrapped_arr);
    let dict_slice = super::extract_segment_identity_from_array(&storage).map(|id| {
        (
            u32::try_from(lane_ctx.col_idx).unwrap_or(u32::MAX),
            id.segment_id,
        )
    });

    let (bind_arr, win_range, owned_parent) =
        if let Some((parent_mask, struct_win_start)) = lane_ctx.parent_validity {
            if parent_mask.len() == storage.len() && struct_win_start == unwrapped_off {
                (
                    storage,
                    unwrapped_off..(unwrapped_off + len),
                    Some(parent_mask.clone()),
                )
            } else if parent_mask.len() == arr.len() && struct_win_start == offset {
                (
                    vector::unwrap_prim_extension(arr.clone()),
                    offset..(offset + len),
                    Some(parent_mask.clone()),
                )
            } else {
                let sliced_storage = storage
                    .slice(unwrapped_off..(unwrapped_off + len))
                    .map_err(df_vortex_err)?;
                let sliced_parent = parent_mask.slice(struct_win_start..(struct_win_start + len));
                (sliced_storage, 0..len, Some(sliced_parent))
            }
        } else {
            (storage, unwrapped_off..(unwrapped_off + len), None)
        };
    lane.bind(
        &bind_arr,
        lane_ctx.file_identity,
        dict_slice,
        owned_parent.as_ref(),
        ctx,
    )
    .map_err(df_vortex_err)?;
    let decoded = lane.decode_window(win_range, ctx).map_err(df_vortex_err)?;

    if decoded.dtype().is_primitive() {
        let prim = decoded
            .execute::<PrimitiveArray>(ctx)
            .map_err(df_vortex_err)?;
        let validity = prim
            .as_ref()
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(prim.len(), ctx)
            .map_err(df_vortex_err)?;
        return Ok(vector::VortexColumn::Primitive {
            array: prim,
            validity,
            offset: 0,
            len,
        });
    }
    Ok(vector::VortexColumn::ArrowFallback {
        array: decoded.execute_arrow(None, ctx).map_err(df_vortex_err)?,
        offset: 0,
        len,
    })
}

/// Peels one struct leaf window `(leaf, base_off, base_len)` into
/// common-refinement [`super::vector::DecodedSegment`]s using `lanes`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if struct execution or column decoding fails.
fn peel_struct_leaf_with_prepared_lanes(
    leaf: ArrayRef,
    base_range: Range<usize>,
    needed_cols: &[usize],
    file_identity: Option<crate::storage::file_cache::ObjectIdentity>,
    lanes: &mut [super::PreparedDecodeLane],
    ctx: &mut ExecutionCtx,
    segments: &mut Vec<super::vector::DecodedSegment>,
) -> datafusion::error::Result<()> {
    use super::vector;
    use vortex::array::arrays::StructArray;
    use vortex::array::arrays::struct_::StructArrayExt as _;

    let (base_off, base_len) = (base_range.start, base_range.len());
    let struct_arr = leaf.execute::<StructArray>(ctx).map_err(df_vortex_err)?;
    if needed_cols.is_empty() {
        segments.push(vector::DecodedSegment {
            len: base_len,
            columns: Vec::new(),
        });
        return Ok(());
    }
    let struct_mask = struct_arr
        .as_ref()
        .validity()
        .map_err(df_vortex_err)?
        .execute_mask(struct_arr.len(), ctx)
        .map_err(df_vortex_err)?;
    let parent_mask = (!struct_mask.all_true()).then_some(struct_mask);

    let mut col_runs: Vec<Vec<(ArrayRef, usize, usize, usize)>> =
        Vec::with_capacity(needed_cols.len());
    let mut boundaries = Vec::with_capacity(8);
    boundaries.push(0_usize);
    boundaries.push(base_len);
    for &col_idx in needed_cols {
        let mut runs = Vec::new();
        let field = struct_arr.unmasked_field(col_idx);
        let unwrapped_field = vector::unwrap_shared(field.clone());
        if parent_mask.is_some()
            && unwrapped_field.len() == struct_arr.len()
            && unwrapped_field
                .as_opt::<vortex::array::arrays::Chunked>()
                .is_none()
        {
            runs.push((unwrapped_field, base_off, base_len, 0));
        } else {
            vector::peel_chunked_and_slice(field, base_off, base_len, 0, &mut runs);
        }
        let mut pos = 0_usize;
        for &(_, _, rlen, _) in &runs {
            pos += rlen;
            boundaries.push(pos);
        }
        col_runs.push(runs);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut cursors: Vec<(usize, usize)> = vec![(0, 0); needed_cols.len()];
    for win in boundaries.windows(2) {
        let seg_len = win[1] - win[0];
        if seg_len == 0 {
            continue;
        }
        let struct_win_start = base_off + win[0];
        let mut seg_cols = Vec::with_capacity(needed_cols.len());
        for (ci, runs) in col_runs.iter().enumerate() {
            let (run_idx, run_consumed) = &mut cursors[ci];
            let (arr_ref, run_off, run_len, _) = &runs[*run_idx];
            let col = decode_column_with_prepared_lane(
                arr_ref,
                *run_off + *run_consumed,
                seg_len,
                PreparedLaneColumnCtx {
                    file_identity,
                    col_idx: ci,
                    parent_validity: parent_mask.as_ref().map(|m| (m, struct_win_start)),
                },
                &mut lanes[ci],
                ctx,
            )?;
            seg_cols.push(col);
            *run_consumed += seg_len;
            if *run_consumed == *run_len {
                *run_idx += 1;
                *run_consumed = 0;
            }
        }
        segments.push(vector::DecodedSegment {
            len: seg_len,
            columns: seg_cols,
        });
    }
    Ok(())
}

/// Peels a [`vortex_datafusion::VortexScanBatch`] into common-refinement
/// [`super::vector::DecodedSegment`]s while retaining per-column
/// [`super::PreparedDecodeLane`]s across compatible windows using `ctx`'s
/// allocator-equipped execution session.
///
/// # Errors
///
/// Returns [`DataFusionError`] if Vortex struct execution, prepared-lane
/// decoding, or Arrow conversion fails.
pub(crate) fn peel_scan_batch_with_prepared_lanes(
    batch: vortex_datafusion::VortexScanBatch,
    needed_cols: &[usize],
    file_identity: Option<crate::storage::file_cache::ObjectIdentity>,
    lanes: &mut Vec<super::PreparedDecodeLane>,
    ctx: &mut ExecutionCtx,
) -> datafusion::error::Result<Vec<super::vector::DecodedSegment>> {
    use super::vector;
    use vortex_datafusion::VortexScanBatch;

    let chunk = match batch {
        VortexScanBatch::Arrow(rb) => {
            return vector::peel_scan_batch(VortexScanBatch::Arrow(rb), needed_cols, ctx);
        }
        VortexScanBatch::Vortex(chunk) => chunk,
    };
    if chunk.is_empty() {
        return Ok(Vec::new());
    }
    if lanes.len() < needed_cols.len() {
        lanes.resize_with(needed_cols.len(), super::PreparedDecodeLane::new);
    }

    let mut outer_slices = Vec::new();
    vector::peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_slices);
    let mut segments = Vec::with_capacity(outer_slices.len());
    for (leaf, base_off, base_len, _) in outer_slices {
        if base_len == 0 {
            continue;
        }
        peel_struct_leaf_with_prepared_lanes(
            leaf,
            base_off..(base_off + base_len),
            needed_cols,
            file_identity,
            lanes,
            ctx,
            &mut segments,
        )?;
    }
    Ok(segments)
}
