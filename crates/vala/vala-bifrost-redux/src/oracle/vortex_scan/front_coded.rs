/// Zero-copy or contiguous-decoded reader over front-coded dictionary entries
/// backed directly by a Vortex `VarBinView`, `VarBin`, or direct `OnPair`
/// contiguous byte/offset decode without staging a canonical `VarBinViewArray`.
enum FrontCodedEncodedSource {
    /// Direct host-buffer view over a `VarBinViewArray`.
    VarBinView {
        /// Owned `VarBinViewArray` handle keeping host buffers alive.
        vbv: vortex::array::arrays::VarBinViewArray,
    },
    /// Direct host-buffer view over a `VarBinArray` (`offsets + bytes`) with
    /// zero `VarBinViewArray` staging copy.
    VarBin {
        /// Owned `VarBinArray` handle keeping offsets and bytes alive.
        vb: vortex::array::arrays::VarBinArray,
        /// Primitive offsets array (`u32`, `u64`, `i32`, or `i64`).
        offsets: vortex::array::arrays::PrimitiveArray,
        /// Contiguous encoded bytes buffer.
        bytes: ByteBuffer,
    },
    /// Direct contiguous decode of a compressed `OnPair` values array into
    /// `(bytes, u32 offsets)` with zero intermediate `BinaryView` table.
    ContiguousDecoded {
        /// Contiguous decompressed front-coded entry bytes.
        bytes: ByteBuffer,
        /// Monotonic `u32` byte offsets (`len + 1` entries).
        offsets: Vec<u32>,
        /// Whether the underlying array dtype is binary rather than UTF-8.
        is_binary: bool,
        /// Entry validity carried from the source array.
        validity: vortex::array::validity::Validity,
    },
}

/// Borrowed per-pass cursor hoisted out of the `0..n` front-coded scan loop so
/// `as_host()` and `PType` dispatch execute once per dictionary instead of once
/// per entry.
enum FrontCodedSliceCursor<'a> {
    /// Borrowed `BinaryView` slice plus host data-buffer slices.
    VarBinView {
        views: &'a [vortex::array::arrays::varbinview::BinaryView],
        buffers: Vec<&'a [u8]>,
    },
    /// Borrowed `u32` offsets over a contiguous byte slice.
    OffsetsU32 { offsets: &'a [u32], bytes: &'a [u8] },
    /// Borrowed `u64` offsets over a contiguous byte slice.
    OffsetsU64 { offsets: &'a [u64], bytes: &'a [u8] },
    /// Borrowed `i32` offsets over a contiguous byte slice.
    OffsetsI32 { offsets: &'a [i32], bytes: &'a [u8] },
    /// Borrowed `i64` offsets over a contiguous byte slice.
    OffsetsI64 { offsets: &'a [i64], bytes: &'a [u8] },
}

impl<'a> FrontCodedSliceCursor<'a> {
    /// Returns the raw front-coded byte slice for entry `idx`.
    #[inline]
    fn encoded_slice(&self, idx: usize) -> Option<&'a [u8]> {
        match self {
            Self::VarBinView { views, buffers } => {
                let view = views.get(idx)?;
                if view.is_inlined() {
                    Some(view.as_inlined().value())
                } else {
                    let vref = view.as_view();
                    buffers
                        .get(vref.buffer_index as usize)?
                        .get(vref.as_range())
                }
            }
            Self::OffsetsU32 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
            Self::OffsetsU64 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
            Self::OffsetsI32 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
            Self::OffsetsI64 { offsets, bytes } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
        }
    }
}

/// Sums an integer length slice into `usize`, returning `None` on negative
/// values or overflow.
fn sum_int_lengths<T>(slice: &[T]) -> Option<usize>
where
    T: Copy,
    usize: TryFrom<T>,
{
    let mut total = 0_usize;
    for &l in slice {
        total = total.checked_add(usize::try_from(l).ok()?)?;
    }
    Some(total)
}

/// Sums a primitive `lengths` array into `usize` with zero heap allocation,
/// returning `None` on negative values, unsupported `PType`, or overflow.
pub(crate) fn sum_primitive_lengths(
    lengths: &vortex::array::ArrayView<'_, vortex::array::arrays::Primitive>,
) -> Option<usize> {
    use vortex::array::dtype::PType;

    match lengths.ptype() {
        PType::U8 => sum_int_lengths(lengths.as_slice::<u8>()),
        PType::U16 => sum_int_lengths(lengths.as_slice::<u16>()),
        PType::U32 => sum_int_lengths(lengths.as_slice::<u32>()),
        PType::U64 => sum_int_lengths(lengths.as_slice::<u64>()),
        PType::I8 => sum_int_lengths(lengths.as_slice::<i8>()),
        PType::I16 => sum_int_lengths(lengths.as_slice::<i16>()),
        PType::I32 => sum_int_lengths(lengths.as_slice::<i32>()),
        PType::I64 => sum_int_lengths(lengths.as_slice::<i64>()),
        _ => None,
    }
}

/// Trailing spare capacity (`onpair::DECOMPRESS_PADDING == MAX_TOKEN_SIZE`)
/// allocated by `vortex_onpair::decode_contiguous_bytes` alongside the decoded
/// front-coded byte payload.
const ONPAIR_DECOMPRESS_PADDING: usize = vortex_onpair::MAX_TOKEN_SIZE;

/// Exact pre-decode staging sizes derived from an `OnPair` array's
/// `uncompressed_lengths` before allocating the decompressed payload buffer.
struct OnPairStagingPlan {
    /// Exact sum of `uncompressed_lengths` (decoded front-coded payload bytes).
    decoded_payload_bytes: usize,
    /// Exact pre-decode staging reservation (`decoded_payload_bytes` +
    /// [`ONPAIR_DECOMPRESS_PADDING`] + `u32` offsets + transient materialized
    /// lengths buffer when `uncompressed_lengths` is encoded).
    pre_decode_bytes: usize,
}

/// Returns the uncompressed heap byte footprint required to materialize
/// `onpair.uncompressed_lengths()` as a `PrimitiveArray`, or `0` when it is
/// already a host `Primitive` array.
fn onpair_uncompressed_lengths_staging_bytes(
    onpair: vortex::array::ArrayView<'_, vortex_onpair::OnPair>,
) -> usize {
    use vortex::array::arrays::Primitive;
    use vortex::array::dtype::DType;
    use vortex_onpair::OnPairArraySlotsExt as _;

    let lengths = onpair.uncompressed_lengths();
    if lengths.as_opt::<Primitive>().is_some() {
        return 0;
    }
    let base = match lengths.dtype() {
        DType::Primitive(ptype, _) => lengths.len().saturating_mul(ptype.byte_width()),
        _ => usize::try_from(lengths.nbytes()).unwrap_or(0),
    };
    if lengths.dtype().is_nullable() {
        base.saturating_add(lengths.len().div_ceil(8))
    } else {
        base
    }
}

/// Computes exact pre-decode staging bytes for `onpair` by summing its
/// `uncompressed_lengths` without decompressing the string payload.
///
/// When `uncompressed_lengths` is already a `Primitive` array, sums it
/// zero-copy; otherwise executes `uncompressed_lengths` into a temporary
/// `PrimitiveArray` (caller must pre-admit
/// [`onpair_uncompressed_lengths_staging_bytes`] first) and drops it before
/// returning.
///
/// # Errors
///
/// Returns a Vortex error if executing `uncompressed_lengths` fails or if any
/// length is negative or overflows `usize`.
fn compute_onpair_staging_plan(
    onpair: vortex::array::ArrayView<'_, vortex_onpair::OnPair>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<OnPairStagingPlan> {
    use vortex::array::arrays::{Primitive, PrimitiveArray};
    use vortex_onpair::OnPairArraySlotsExt as _;

    let lengths_ref = onpair.uncompressed_lengths();
    let (decoded_payload_bytes, transient_lengths_bytes) =
        if let Some(prim) = lengths_ref.as_opt::<Primitive>() {
            let sum = sum_primitive_lengths(&prim).ok_or_else(|| {
                vortex::error::vortex_err!("OnPair uncompressed lengths are negative or overflow")
            })?;
            (sum, 0_usize)
        } else {
            let prim = lengths_ref.clone().execute::<PrimitiveArray>(exec_ctx)?;
            let transient_bytes = usize::try_from(prim.nbytes()).unwrap_or(0);
            let sum = sum_primitive_lengths(&prim.as_view()).ok_or_else(|| {
                vortex::error::vortex_err!("OnPair uncompressed lengths are negative or overflow")
            })?;
            drop(prim);
            (sum, transient_bytes)
        };
    let offsets_bytes = onpair
        .len()
        .saturating_add(1)
        .saturating_mul(std::mem::size_of::<u32>());
    let pre_decode_bytes = decoded_payload_bytes
        .saturating_add(ONPAIR_DECOMPRESS_PADDING)
        .saturating_add(offsets_bytes)
        .saturating_add(transient_lengths_bytes);
    Ok(OnPairStagingPlan {
        decoded_payload_bytes,
        pre_decode_bytes,
    })
}

/// Prefix-sums an integer length slice into `u32` byte offsets covering
/// `total_bytes`, returning `None` on negative values, `u32` overflow, or
/// length mismatch.
fn prefix_sum_u32_offsets<T>(slice: &[T], total_bytes: usize) -> Option<Vec<u32>>
where
    T: Copy,
    u32: TryFrom<T>,
{
    let mut offsets = Vec::with_capacity(slice.len().saturating_add(1));
    offsets.push(0_u32);
    let mut acc = 0_u32;
    for &l in slice {
        let len = u32::try_from(l).ok()?;
        acc = acc.checked_add(len)?;
        offsets.push(acc);
    }
    (usize::try_from(acc).ok() == Some(total_bytes)).then_some(offsets)
}

/// Prefix-sums a primitive `lengths` array into `u32` byte offsets covering
/// `total_bytes`, returning `None` on negative values, length mismatch, or
/// `u32` overflow.
fn build_u32_offsets_from_lengths(
    lengths: &vortex::array::arrays::PrimitiveArray,
    total_bytes: usize,
) -> Option<Vec<u32>> {
    use vortex::array::dtype::PType;

    match lengths.ptype() {
        PType::U8 => prefix_sum_u32_offsets(lengths.as_slice::<u8>(), total_bytes),
        PType::U16 => prefix_sum_u32_offsets(lengths.as_slice::<u16>(), total_bytes),
        PType::U32 => prefix_sum_u32_offsets(lengths.as_slice::<u32>(), total_bytes),
        PType::U64 => prefix_sum_u32_offsets(lengths.as_slice::<u64>(), total_bytes),
        PType::I8 => prefix_sum_u32_offsets(lengths.as_slice::<i8>(), total_bytes),
        PType::I16 => prefix_sum_u32_offsets(lengths.as_slice::<i16>(), total_bytes),
        PType::I32 => prefix_sum_u32_offsets(lengths.as_slice::<i32>(), total_bytes),
        PType::I64 => prefix_sum_u32_offsets(lengths.as_slice::<i64>(), total_bytes),
        _ => None,
    }
}

impl FrontCodedEncodedSource {
    /// Attempts to borrow `values` directly as a `VarBinView` or `VarBin`
    /// front-coded source without staging a `VarBinViewArray` copy.
    fn try_borrow(
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> Option<Self> {
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray, VarBin, VarBinView};

        if let Some(vbv) = values.as_opt::<VarBinView>() {
            return Some(Self::VarBinView {
                vbv: vbv.into_owned(),
            });
        }
        if let Some(vb) = values.as_opt::<VarBin>() {
            let owned = vb.into_owned();
            let offsets_ref = owned.offsets();
            let offsets = if let Some(prim) = offsets_ref.as_opt::<Primitive>() {
                prim.into_owned()
            } else {
                offsets_ref
                    .clone()
                    .execute::<PrimitiveArray>(exec_ctx)
                    .ok()?
            };
            let bytes = owned.bytes().clone();
            return Some(Self::VarBin {
                vb: owned,
                offsets,
                bytes,
            });
        }
        None
    }

    /// Decodes an `OnPair`-compressed front-coded dictionary directly into
    /// contiguous bytes and `u32` offsets without building an intermediate
    /// `VarBinViewArray` view table.
    ///
    /// Returns `Ok(None)` if `values` is not an `OnPair` array or if its
    /// decompressed payload overflows `u32` offsets.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `OnPair` decompression or validity lookup
    /// fails.
    fn try_decode_onpair(
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<Self>> {
        use vortex::array::dtype::DType;
        use vortex_onpair::OnPair;

        let Some(onpair) = values.as_opt::<OnPair>() else {
            return Ok(None);
        };
        let (bytes, lengths) = vortex_onpair::decode_contiguous_bytes(onpair, exec_ctx)?;
        let Some(offsets) = build_u32_offsets_from_lengths(&lengths, bytes.len()) else {
            return Ok(None);
        };
        let is_binary = matches!(onpair.dtype(), DType::Binary(_));
        let validity = onpair.validity()?;
        Ok(Some(Self::ContiguousDecoded {
            bytes,
            offsets,
            is_binary,
            validity,
        }))
    }

    /// Creates a hoisted [`FrontCodedSliceCursor`] borrowing this source's
    /// buffers once before iterating over entries.
    fn cursor(&self) -> Option<FrontCodedSliceCursor<'_>> {
        use vortex::array::dtype::PType;

        match self {
            Self::VarBinView { vbv } => {
                let buffers = vbv
                    .data_buffers()
                    .iter()
                    .map(|buf| buf.as_host().as_slice())
                    .collect();
                Some(FrontCodedSliceCursor::VarBinView {
                    views: vbv.views(),
                    buffers,
                })
            }
            Self::VarBin { offsets, bytes, .. } => match offsets.ptype() {
                PType::U32 => Some(FrontCodedSliceCursor::OffsetsU32 {
                    offsets: offsets.as_slice::<u32>(),
                    bytes: bytes.as_slice(),
                }),
                PType::U64 => Some(FrontCodedSliceCursor::OffsetsU64 {
                    offsets: offsets.as_slice::<u64>(),
                    bytes: bytes.as_slice(),
                }),
                PType::I32 => Some(FrontCodedSliceCursor::OffsetsI32 {
                    offsets: offsets.as_slice::<i32>(),
                    bytes: bytes.as_slice(),
                }),
                PType::I64 => Some(FrontCodedSliceCursor::OffsetsI64 {
                    offsets: offsets.as_slice::<i64>(),
                    bytes: bytes.as_slice(),
                }),
                _ => None,
            },
            Self::ContiguousDecoded { bytes, offsets, .. } => {
                Some(FrontCodedSliceCursor::OffsetsU32 {
                    offsets: offsets.as_slice(),
                    bytes: bytes.as_slice(),
                })
            }
        }
    }

    /// Returns the heap byte footprint retained by this encoded source for
    /// staging memory-pool reconciliation and fallback size estimation.
    #[inline]
    fn staged_bytes(&self) -> usize {
        match self {
            Self::VarBinView { vbv } => usize::try_from(vbv.nbytes()).unwrap_or(0),
            Self::VarBin { vb, .. } => usize::try_from(vb.nbytes()).unwrap_or(0),
            Self::ContiguousDecoded { bytes, offsets, .. } => bytes
                .len()
                .saturating_add(offsets.capacity().saturating_mul(std::mem::size_of::<u32>())),
        }
    }

    /// Returns the number of dictionary entries.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::VarBinView { vbv, .. } => vbv.len(),
            Self::VarBin { vb, .. } => vb.len(),
            Self::ContiguousDecoded { offsets, .. } => offsets.len().saturating_sub(1),
        }
    }

    /// Returns whether the underlying array dtype is binary rather than UTF-8.
    #[inline]
    fn is_binary(&self) -> bool {
        use vortex::array::dtype::DType;
        match self {
            Self::VarBinView { vbv, .. } => matches!(vbv.dtype(), DType::Binary(_)),
            Self::VarBin { vb, .. } => matches!(vb.dtype(), DType::Binary(_)),
            Self::ContiguousDecoded { is_binary, .. } => *is_binary,
        }
    }

    /// Evaluates the dictionary entry validity mask.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if validity execution fails.
    fn validity_mask(
        &self,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::mask::Mask> {
        let n = self.len();
        match self {
            Self::VarBinView { vbv, .. } => vbv.validity()?.execute_mask(n, exec_ctx),
            Self::VarBin { vb, .. } => vb.validity()?.execute_mask(n, exec_ctx),
            Self::ContiguousDecoded { validity, .. } => validity.execute_mask(n, exec_ctx),
        }
    }

    /// Returns the raw front-coded encoded byte slice for entry `idx`.
    #[inline]
    fn encoded_slice(&self, idx: usize) -> Option<&[u8]> {
        use vortex::array::dtype::PType;

        match self {
            Self::VarBinView { vbv } => {
                let view = vbv.views().get(idx)?;
                if view.is_inlined() {
                    Some(view.as_inlined().value())
                } else {
                    let vref = view.as_view();
                    vbv.data_buffers()
                        .get(vref.buffer_index as usize)?
                        .as_host()
                        .get(vref.as_range())
                }
            }
            Self::VarBin { offsets, bytes, .. } => {
                let (start, end) = match offsets.ptype() {
                    PType::U32 => {
                        let s = offsets.as_slice::<u32>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::U64 => {
                        let s = offsets.as_slice::<u64>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::I32 => {
                        let s = offsets.as_slice::<i32>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    PType::I64 => {
                        let s = offsets.as_slice::<i64>();
                        (
                            usize::try_from(*s.get(idx)?).ok()?,
                            usize::try_from(*s.get(idx + 1)?).ok()?,
                        )
                    }
                    _ => return None,
                };
                bytes.get(start..end)
            }
            Self::ContiguousDecoded { bytes, offsets, .. } => {
                let start = usize::try_from(*offsets.get(idx)?).ok()?;
                let end = usize::try_from(*offsets.get(idx + 1)?).ok()?;
                bytes.get(start..end)
            }
        }
    }
}

/// Computes exact expanded UTF-8 payload byte total for a front-coded
/// [`FrontCodedEncodedSource`] (all-valid or nullable) directly from prefix
/// headers without materializing any payload bytes.
fn estimate_front_coded_expanded_payload_bytes(
    source: &FrontCodedEncodedSource,
    mask: &vortex::mask::Mask,
) -> Option<usize> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let cursor = source.cursor()?;
    let all_valid = matches!(mask, vortex::mask::Mask::AllTrue(_));
    let n = source.len();
    let mut prev_len = 0_usize;
    let mut total_bytes = 0_usize;
    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            prev_len = 0;
            continue;
        }
        let encoded = cursor.encoded_slice(idx)?;
        let cur_len = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            encoded.len()
        } else {
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len).ok()?;
            shared.checked_add(suffix.len())?
        };
        total_bytes = total_bytes.checked_add(cur_len)?;
        prev_len = cur_len;
    }
    Some(total_bytes)
}

/// Internal classification for front-coded [`FlatDict`] construction failures
/// separating recoverable overflow fallbacks from actual corrupt streams.
enum FrontCodedDecodeErr {
    /// Dictionary cannot use the flat path (`u32` offset overflow);
    /// fall back to legacy `VarBinView` decoding.
    FallbackToDefault,
    /// Corrupt or unreadable front-coded Vortex stream error.
    Vortex(vortex::error::VortexError),
}

/// Decodes a pre-staged front-coded [`FrontCodedEncodedSource`] (all-valid or
/// nullable) directly into contiguous [`FlatDict`] buffers plus an optional
/// compact validity bitmask in a single direct pass without re-decompressing
/// compressed leaves or staging an intermediate `VarBinViewArray`.
///
/// NULL entries occupy zero payload bytes (`offsets[i] == offsets[i + 1]`),
/// reset the front-coded prefix state (`prev_len = 0`) to match Vortex's
/// default decoder, never set `empty_code`, and force `is_sorted = false`.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets, or `FrontCodedDecodeErr::Vortex` on corrupt front-coded
/// stream data.
fn build_flat_dict_parts_from_source(
    source: &FrontCodedEncodedSource,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<(FlatDict, Option<vortex::buffer::BitBuffer>), FrontCodedDecodeErr> {
    let n = source.len();
    let owned_mask;
    let mask = if let Some(m) = precomputed_validity {
        m
    } else {
        owned_mask = source
            .validity_mask(exec_ctx)
            .map_err(FrontCodedDecodeErr::Vortex)?;
        &owned_mask
    };
    let all_valid = mask.all_true();
    let estimated_bytes = if let Some(est) = precomputed_payload_bytes {
        est
    } else {
        immutable_file_cache.record_prefix_scan();
        estimate_front_coded_expanded_payload_bytes(source, mask).unwrap_or(n.saturating_mul(16))
    };
    if u32::try_from(estimated_bytes).is_err() {
        return Err(FrontCodedDecodeErr::FallbackToDefault);
    }

    let expanded = expand_front_coded_entries(source, mask, all_valid, estimated_bytes)?;
    let is_binary = source.is_binary();

    let payload_bytes_written = expanded.bytes.len();
    let offset_bytes_written = expanded
        .offsets
        .len()
        .saturating_mul(std::mem::size_of::<u32>());
    immutable_file_cache.record_direct_decode_bytes(payload_bytes_written, offset_bytes_written);

    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::<u32>::from(expanded.offsets),
        bytes: expanded.bytes,
        is_sorted: expanded.is_sorted,
        empty_code: expanded.empty_code,
        is_binary,
    };
    let validity = (!all_valid).then(|| mask.to_bit_buffer());
    Ok((flat, validity))
}

/// Test helper decoding raw front-coded dictionary `values` into [`FlatDict`]
/// parts without going through [`FrontCodedDictCache`].
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets, or `FrontCodedDecodeErr::Vortex` on corrupt front-coded
/// stream data.
#[cfg(test)]
fn build_flat_dict_parts_from_front_coded(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<(FlatDict, Option<vortex::buffer::BitBuffer>), FrontCodedDecodeErr> {
    use vortex::array::arrays::VarBinViewArray;

    let source = if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
        borrowed
    } else if let Some(decoded_onpair) =
        FrontCodedEncodedSource::try_decode_onpair(values, exec_ctx)
            .map_err(FrontCodedDecodeErr::Vortex)?
    {
        decoded_onpair
    } else {
        immutable_file_cache.record_staged_varbinview_copy();
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(exec_ctx)
            .map_err(FrontCodedDecodeErr::Vortex)?;
        FrontCodedEncodedSource::VarBinView { vbv }
    };
    build_flat_dict_parts_from_source(
        &source,
        exec_ctx,
        precomputed_payload_bytes,
        precomputed_validity,
        immutable_file_cache,
    )
}

/// Expanded contiguous front-coded dictionary buffers and derived metadata
/// produced by [`expand_front_coded_entries`].
struct ExpandedFrontCodedEntries {
    /// Monotonic `u32` byte offsets (`len + 1` entries).
    offsets: Vec<u32>,
    /// Contiguous decoded UTF-8 or binary entry bytes.
    bytes: Vec<u8>,
    /// Whether all entries are valid and strictly ascending in byte order.
    is_sorted: bool,
    /// First valid dictionary code whose payload is empty, if any.
    empty_code: Option<u32>,
}

/// Expands all front-coded entries from `source` into contiguous `(offsets,
/// bytes)` buffers while tracking strict ascending order (comparing only the
/// non-shared suffix tail on prefix-coded entries) and the first empty-string
/// code.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` on `u32` offset overflow or
/// `FrontCodedDecodeErr::Vortex` on corrupt front-coded stream data.
fn expand_front_coded_entries(
    source: &FrontCodedEncodedSource,
    mask: &vortex::mask::Mask,
    all_valid: bool,
    estimated_bytes: usize,
) -> Result<ExpandedFrontCodedEntries, FrontCodedDecodeErr> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let cursor = source.cursor().ok_or_else(|| {
        FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
            "unsupported front-coded offset encoding"
        ))
    })?;
    let n = source.len();
    let mut offsets = Vec::with_capacity(n.saturating_add(1));
    offsets.push(0_u32);
    let mut bytes = Vec::with_capacity(estimated_bytes);
    let mut prev_start = 0_usize;
    let mut prev_end = 0_usize;
    let mut is_sorted = all_valid;
    let mut empty_code = None;

    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            let cur_end = bytes.len();
            offsets
                .push(u32::try_from(cur_end).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?);
            prev_start = cur_end;
            prev_end = cur_end;
            continue;
        }
        let encoded = cursor.encoded_slice(idx).ok_or_else(|| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "corrupt front-coded dictionary entry at index {idx}"
            ))
        })?;
        let cur_start = bytes.len();
        if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            bytes.extend_from_slice(encoded);
            if idx > 0 && is_sorted && bytes[prev_start..prev_end] >= bytes[cur_start..] {
                is_sorted = false;
            }
        } else {
            let prev_len = prev_end.saturating_sub(prev_start);
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)
                .map_err(FrontCodedDecodeErr::Vortex)?;
            if is_sorted && bytes[prev_start + shared..prev_end] >= *suffix {
                is_sorted = false;
            }
            if shared > 0 {
                bytes.extend_from_within(prev_start..prev_start + shared);
            }
            if !suffix.is_empty() {
                bytes.extend_from_slice(suffix);
            }
        }
        let cur_end = bytes.len();
        if cur_start == cur_end && empty_code.is_none() {
            empty_code = u32::try_from(idx).ok();
        }
        offsets.push(u32::try_from(cur_end).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?);
        prev_start = cur_start;
        prev_end = cur_end;
    }

    Ok(ExpandedFrontCodedEntries {
        offsets,
        bytes,
        is_sorted,
        empty_code,
    })
}

/// Decodes an all-valid front-coded [`FrontCodedEncodedSource`] into a
/// contiguous [`FlatDict`].
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets or unexpectedly contains NULLs, or
/// `FrontCodedDecodeErr::Vortex` on corrupt front-coded stream data.
fn build_flat_dict_from_front_coded(
    source: &FrontCodedEncodedSource,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<FlatDict, FrontCodedDecodeErr> {
    let (flat, validity) = build_flat_dict_parts_from_source(
        source,
        exec_ctx,
        precomputed_payload_bytes,
        precomputed_validity,
        immutable_file_cache,
    )?;
    if validity.is_some() {
        return Err(FrontCodedDecodeErr::FallbackToDefault);
    }
    Ok(flat)
}

/// Decodes a nullable front-coded [`FrontCodedEncodedSource`] into a contiguous
/// [`NullableFlatDict`].
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets, or `FrontCodedDecodeErr::Vortex` on corrupt front-coded
/// stream data.
fn build_nullable_flat_dict_from_front_coded(
    source: &FrontCodedEncodedSource,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<NullableFlatDict, FrontCodedDecodeErr> {
    let (flat, validity) = build_flat_dict_parts_from_source(
        source,
        exec_ctx,
        precomputed_payload_bytes,
        precomputed_validity,
        immutable_file_cache,
    )?;
    Ok(NullableFlatDict { flat, validity })
}

/// Wraps an uncached [`NullableFlatDict`] with its pre-admitted (or reconciled)
/// execution [`MemoryReservation`] into a zero-copy `VarBinArray`.
///
/// # Errors
///
/// Returns an error if reconciling the execution [`MemoryReservation`] against
/// `dict.retained_bytes()` exceeds the query pool ceiling.
fn wrap_uncached_nullable_flat_dict(
    dict: NullableFlatDict,
    dtype: vortex::array::dtype::DType,
    mut reservation: Option<MemoryReservation>,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    let actual = dict.retained_bytes();
    if let Some(ref mut res) = reservation {
        let reserved = res.size();
        if actual > reserved {
            res.try_grow(actual - reserved).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted decoding front-coded dictionary: {err}"
                )
            })?;
        } else if actual < reserved {
            res.shrink(reserved - actual);
        }
    } else if let Some(pool) = attempt.memory_pool() {
        let res = MemoryConsumer::new("bifrost-vortex-front-coded-dict").register(&pool);
        res.try_grow(actual).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted decoding front-coded dictionary: {err}"
            )
        })?;
        reservation = Some(res);
    }
    Ok(varbin_array_from_retained_flat_dict(
        RetainedFlatDict::UncachedNullable(Arc::new(UncachedNullableFlatDictReservation {
            dict,
            reservation,
        })),
        dtype,
    ))
}

/// Converts a [`NullableFlatDict`] [`CacheAdmissionOutcome`] into a zero-copy
/// `VarBinArray`, pinning `ImmutableFileCache` for cached entries or admitting
/// execution memory **before** running `build_refused` when namespace admission
/// was refused.
///
/// # Errors
///
/// Returns an error if execution-pool admission rejects `estimated_bytes`
/// before expansion or if `build_refused` fails.
fn finish_nullable_front_coded_admission(
    outcome: CacheAdmissionOutcome<NullableFlatDict>,
    estimated_bytes: usize,
    dtype: vortex::array::dtype::DType,
    attempt: &VortexAttemptContext,
    build_refused: impl FnOnce() -> Result<NullableFlatDict, FrontCodedDecodeErr>,
) -> Result<vortex::array::ArrayRef, FrontCodedDecodeErr> {
    match outcome {
        CacheAdmissionOutcome::Cached(entry) => Ok(varbin_array_from_retained_flat_dict(
            RetainedFlatDict::CachedNullable(entry),
            dtype,
        )),
        CacheAdmissionOutcome::Uncached(dict) => {
            wrap_uncached_nullable_flat_dict(dict, dtype, None, attempt)
                .map_err(FrontCodedDecodeErr::Vortex)
        }
        CacheAdmissionOutcome::Refused => {
            let reservation = reserve_execution_before_alloc(
                attempt,
                "bifrost-vortex-front-coded-dict",
                estimated_bytes,
                "decoding front-coded dictionary",
            )
            .map_err(FrontCodedDecodeErr::Vortex)?;
            let dict = build_refused()?;
            wrap_uncached_nullable_flat_dict(dict, dtype, reservation, attempt)
                .map_err(FrontCodedDecodeErr::Vortex)
        }
    }
}

/// Wraps an uncached [`FlatDict`] with its pre-admitted (or reconciled)
/// execution [`MemoryReservation`] into a zero-copy `VarBinArray`.
///
/// # Errors
///
/// Returns an error if reconciling the execution [`MemoryReservation`] against
/// `flat.retained_bytes()` exceeds the query pool ceiling.
fn wrap_uncached_flat_dict(
    flat: FlatDict,
    dtype: vortex::array::dtype::DType,
    mut reservation: Option<MemoryReservation>,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    let actual = flat.retained_bytes();
    if let Some(ref mut res) = reservation {
        let reserved = res.size();
        if actual > reserved {
            res.try_grow(actual - reserved).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted decoding front-coded dictionary: {err}"
                )
            })?;
        } else if actual < reserved {
            res.shrink(reserved - actual);
        }
    } else if let Some(pool) = attempt.memory_pool() {
        let res = MemoryConsumer::new("bifrost-vortex-front-coded-dict").register(&pool);
        res.try_grow(actual).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted decoding front-coded dictionary: {err}"
            )
        })?;
        reservation = Some(res);
    }
    Ok(varbin_array_from_retained_flat_dict(
        RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation { flat, reservation })),
        dtype,
    ))
}

/// Converts a [`FlatDict`] [`CacheAdmissionOutcome`] into a zero-copy
/// `VarBinArray`, pinning `ImmutableFileCache` for cached entries or admitting
/// execution memory **before** running `build_refused` when namespace admission
/// was refused.
///
/// # Errors
///
/// Returns an error if execution-pool admission rejects `estimated_bytes`
/// before expansion or if `build_refused` fails.
fn finish_front_coded_admission(
    outcome: CacheAdmissionOutcome<FlatDict>,
    estimated_bytes: usize,
    dtype: vortex::array::dtype::DType,
    attempt: &VortexAttemptContext,
    build_refused: impl FnOnce() -> Result<FlatDict, FrontCodedDecodeErr>,
) -> Result<vortex::array::ArrayRef, FrontCodedDecodeErr> {
    match outcome {
        CacheAdmissionOutcome::Cached(entry) => Ok(varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(entry),
            dtype,
        )),
        CacheAdmissionOutcome::Uncached(flat) => {
            wrap_uncached_flat_dict(flat, dtype, None, attempt).map_err(FrontCodedDecodeErr::Vortex)
        }
        CacheAdmissionOutcome::Refused => {
            let reservation = reserve_execution_before_alloc(
                attempt,
                "bifrost-vortex-front-coded-dict",
                estimated_bytes,
                "decoding front-coded dictionary",
            )
            .map_err(FrontCodedDecodeErr::Vortex)?;
            let flat = build_refused()?;
            wrap_uncached_flat_dict(flat, dtype, reservation, attempt)
                .map_err(FrontCodedDecodeErr::Vortex)
        }
    }
}

/// Buffer owner keeping a fallback query-pool [`MemoryReservation`] alive for as
/// long as an uncached `VarBinView` fallback array retains its views buffer.
struct FallbackChargeOwner {
    /// Host views buffer backing the fallback array.
    bytes: ByteBuffer,
    /// Query-pool reservation dropped when all views references drop.
    _res: Arc<MemoryReservation>,
}

impl AsRef<[u8]> for FallbackChargeOwner {
    /// Exposes the underlying views buffer bytes to Vortex's `ByteBuffer` owner.
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// Pre-charges `values`'s estimated fallback decode size against `attempt`'s
/// [`MemoryPool`] **before** running Vortex's default front-coded decoder, then
/// reconciles the reservation to `array.nbytes()` and keeps it alive for the
/// decoded `VarBinView`'s lifetime via [`FallbackChargeOwner`].
///
/// # Errors
///
/// Returns an error if pre-allocation or post-decode memory admission fails, or
/// if `decode_front_coded_utf8_default` fails.
fn decode_front_coded_default_charged(
    values: vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    use vortex::array::IntoArray as _;

    let n = values.len();
    let views_bytes = n.saturating_mul(std::mem::size_of::<u128>());
    let pre_est = usize::try_from(values.nbytes())
        .unwrap_or(0)
        .max(views_bytes)
        .max(1);
    let mut pre_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fallback",
        pre_est,
        "decoding fallback front-coded dictionary",
    )?;
    let array = vortex::layout::layouts::dict::decode_front_coded_utf8_default(values, exec_ctx)?;
    if let Some(ref mut res) = pre_res {
        let charge = usize::try_from(array.nbytes()).unwrap_or(0);
        let current = res.size();
        if charge > current {
            res.try_grow(charge - current).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted decoding fallback front-coded dictionary: {err}"
                )
            })?;
        } else if charge < current {
            res.shrink(current - charge);
        }
        if charge > 0
            && let Some(vbv) = array.as_opt::<vortex::array::arrays::VarBinView>()
        {
            let vbv = vbv.into_owned();
            let owned_res = Arc::new(pre_res.take().expect("reservation present"));
            let views_buf = vbv.views_handle().to_host_sync();
            let align = views_buf.alignment();
            let tagged_views = ByteBuffer::from_external_owner(
                FallbackChargeOwner {
                    bytes: views_buf,
                    _res: owned_res,
                },
                align,
            );
            let data_buffers: Arc<[BufferHandle]> = Arc::from(vbv.data_buffers().to_vec());
            let dtype = vbv.dtype().clone();
            let validity = vbv.validity()?.clone();
            let rebuilt = vortex::array::arrays::VarBinViewArray::new_handle(
                BufferHandle::new_host(tagged_views),
                data_buffers,
                dtype,
                validity,
            );
            return Ok(rebuilt.into_array());
        }
    }
    Ok(array)
}

#[cfg(test)]
mod front_coded_direct_tests {
    use super::*;
    use vortex::array::arrays::bool::BoolArrayExt as _;
    use vortex::array::arrays::varbinview::build_views::{
        MAX_BUFFER_LEN, build_views_selected_from_offsets_in, offsets_to_lengths_in,
    };
    use vortex::array::arrays::{
        BoolArray, ConstantArray, DictArray, PrimitiveArray, VarBinViewArray,
    };
    use vortex::array::memory::RecyclingBufferAllocator;
    use vortex::array::scalar::Scalar;
    use vortex::array::validity::Validity;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::functions::like::{Like, LikeOptions};
    use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
    use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

    /// Encodes `values` into a front-coded `VarBinViewArray` matching Vortex's
    /// 32-entry restart-block wire format.
    fn encode_front_coded_utf8(values: &[Option<&str>]) -> vortex::array::ArrayRef {
        let mut encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(values.len());
        let mut prev: &[u8] = b"";
        for (idx, val) in values.iter().enumerate() {
            let Some(s) = val else {
                encoded.push(None);
                prev = b"";
                continue;
            };
            let cur = s.as_bytes();
            if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                encoded.push(Some(cur.to_vec()));
            } else {
                let shared = prev
                    .iter()
                    .zip(cur.iter())
                    .take_while(|(a, b)| a == b)
                    .count();
                let mut entry = Vec::with_capacity(5 + cur.len() - shared);
                let mut rem = shared;
                loop {
                    let mut byte = u8::try_from(rem & 0x7f).expect("7-bit varint chunk");
                    rem >>= 7;
                    if rem != 0 {
                        byte |= 0x80;
                    }
                    entry.push(byte);
                    if rem == 0 {
                        break;
                    }
                }
                entry.extend_from_slice(&cur[shared..]);
                encoded.push(Some(entry));
            }
            prev = cur;
        }
        let slices: Vec<Option<&[u8]>> = encoded.iter().map(|opt| opt.as_deref()).collect();
        let str_slices: Vec<Option<&str>> = slices
            .iter()
            .map(|opt| opt.map(|b| std::str::from_utf8(b).expect("valid utf-8 front-coded entry")))
            .collect();
        VarBinViewArray::from_iter_nullable_str(str_slices).into_array()
    }

    /// Generates a deterministic mixed-script UTF-8 URL dataset spanning
    /// multiple 32-entry restart blocks.
    fn sample_utf8_dictionary(count: usize, nullable: bool) -> Vec<Option<String>> {
        (0..count)
            .map(|i| {
                if nullable && i % 19 == 3 {
                    None
                } else if i == 7 {
                    Some(String::new())
                } else if i % 11 == 0 {
                    Some(format!(
                        "https://www.google.com/search?q=item-{i:04}&lang=en"
                    ))
                } else if i % 13 == 0 {
                    Some(format!(
                        "https://shop.example.ru/catalog/Пуховички-{i:04}-🚀"
                    ))
                } else {
                    Some(format!(
                        "https://news.example.org/article/{i:04}/index.html"
                    ))
                }
            })
            .collect()
    }

    /// Compares two decoded [`FlatDict`] payloads and optional validity masks
    /// for exact byte-for-byte parity.
    fn assert_flat_dict_parity(
        actual: &(FlatDict, Option<vortex::buffer::BitBuffer>),
        expected: &(FlatDict, Option<vortex::buffer::BitBuffer>),
        plain: &[Option<&str>],
    ) {
        assert_eq!(actual.0.offsets.as_slice(), expected.0.offsets.as_slice());
        assert_eq!(actual.0.bytes, expected.0.bytes);
        assert_eq!(actual.0.is_sorted, expected.0.is_sorted);
        assert_eq!(actual.0.empty_code, expected.0.empty_code);
        assert_eq!(actual.0.is_binary, expected.0.is_binary);
        assert_eq!(actual.1, expected.1);
        for (idx, exp) in plain.iter().enumerate() {
            let valid = actual.1.as_ref().is_none_or(|bits| bits.value(idx));
            assert_eq!(valid, exp.is_some(), "validity mismatch at idx {idx}");
            if let Some(exp_str) = exp {
                let start = actual.0.offsets[idx] as usize;
                let end = actual.0.offsets[idx + 1] as usize;
                assert_eq!(&actual.0.bytes[start..end], exp_str.as_bytes());
            }
        }
    }

    /// Proves that `OnPair`-compressed front-coded dictionaries decode directly
    /// into [`FlatDict`] via `vortex_onpair::decode_contiguous_bytes` with zero
    /// `VarBinView` staging copies and exact parity for both all-valid and
    /// nullable multi-block UTF-8 dictionaries.
    #[test]
    fn front_coded_onpair_direct_decode_skips_varbinview_staging() {
        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        for nullable in [false, true] {
            let owned = sample_utf8_dictionary(160, nullable);
            let refs: Vec<Option<&str>> = owned.iter().map(|s| s.as_deref()).collect();
            let fc_vbv = encode_front_coded_utf8(&refs);
            let onpair = vortex_onpair::onpair_compress(
                &fc_vbv,
                vortex_onpair::DEFAULT_CONFIG,
                &mut exec_ctx,
            )
            .expect("compress front-coded dict with OnPair");

            let vbv_cache = ImmutableFileCache::new(64 << 20, None);
            let onpair_cache = ImmutableFileCache::new(64 << 20, None);

            let expected = build_flat_dict_parts_from_front_coded(
                &fc_vbv,
                &mut exec_ctx,
                None,
                None,
                &vbv_cache,
            )
            .ok()
            .expect("decode uncompressed front-coded dict");
            let actual = build_flat_dict_parts_from_front_coded(
                &onpair,
                &mut exec_ctx,
                None,
                None,
                &onpair_cache,
            )
            .ok()
            .expect("decode OnPair front-coded dict directly");

            assert_eq!(
                onpair_cache.dict_hot_path_stats().staged_varbinview_copies,
                0,
                "OnPair direct front-coded decode must perform 0 staged VarBinView copies (nullable={nullable})"
            );
            assert_flat_dict_parity(&actual, &expected, &refs);
        }
    }

    /// Asserts that evaluating `Like` over `candidate` matches `canonical` bit
    /// for bit while allocating at most one output `BitBuffer` (zero
    /// `VarBinView` view-table materialization) and retaining zero bytes after
    /// drop/clear.
    fn assert_varbin_like_no_view_materialization(
        candidate: &vortex::array::ArrayRef,
        canonical: &vortex::array::ArrayRef,
        pattern: &str,
        options: LikeOptions,
    ) {
        let n = candidate.len();
        let pat = ConstantArray::new(Scalar::from(pattern), n).into_array();

        let recycler = RecyclingBufferAllocator::new(0);
        let mut ctx = ORACLE_VORTEX_SESSION
            .fork()
            .with_allocator(recycler.as_allocator_ref())
            .create_execution_ctx();
        let actual = Like::try_new(candidate.clone(), pat.clone(), options)
            .expect("construct candidate Like")
            .into_array()
            .execute::<BoolArray>(&mut ctx)
            .expect("execute candidate Like");
        let stats = recycler.stats();

        let mut ref_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let expected = Like::try_new(canonical.clone(), pat, options)
            .expect("construct canonical Like")
            .into_array()
            .execute::<BoolArray>(&mut ref_ctx)
            .expect("execute canonical Like");

        assert_eq!(actual.len(), expected.len());
        let actual_mask = actual
            .validity()
            .expect("actual validity")
            .execute_mask(n, &mut ref_ctx)
            .expect("actual mask");
        let expected_mask = expected
            .validity()
            .expect("expected validity")
            .execute_mask(n, &mut ref_ctx)
            .expect("expected mask");
        assert_eq!(
            actual_mask, expected_mask,
            "validity mismatch for {pattern}"
        );
        let actual_bits = actual.to_bit_buffer();
        let expected_bits = expected.to_bit_buffer();
        for i in 0..n {
            if expected_mask.value(i) {
                assert_eq!(
                    actual_bits.value(i),
                    expected_bits.value(i),
                    "predicate mismatch at row {i} for pattern {pattern}"
                );
            }
        }
        let max_bytes = (n.div_ceil(8) + 512) as u64;
        assert_eq!(
            stats.backing_alloc_calls, 1,
            "pattern {pattern} must allocate only the output BitBuffer, not a VarBinView table"
        );
        assert!(
            stats.backing_alloc_bytes <= max_bytes,
            "pattern {pattern} allocated {} B > budget {} B (view table would be {} B)",
            stats.backing_alloc_bytes,
            max_bytes,
            n * std::mem::size_of::<vortex::array::arrays::varbinview::BinaryView>()
        );
        drop(actual);
        drop(ctx);
        recycler.clear();
        assert_eq!(recycler.stats().retained_bytes, 0);
    }

    /// Proves that `LIKE` / `NOT LIKE` over a retained front-coded `FlatDict`
    /// (`VarBinArray` and `Shared(VarBinArray)`) executes directly on contiguous
    /// offsets + bytes without materializing a `VarBinView` view table.
    #[test]
    fn front_coded_flat_dict_varbin_like_skips_varbinview_materialization() {
        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let owned = sample_utf8_dictionary(512, true);
        let refs: Vec<Option<&str>> = owned.iter().map(|s| s.as_deref()).collect();
        let fc_vbv = encode_front_coded_utf8(&refs);
        let cache = ImmutableFileCache::new(64 << 20, None);

        let (flat, validity) =
            build_flat_dict_parts_from_front_coded(&fc_vbv, &mut exec_ctx, None, None, &cache)
                .ok()
                .expect("decode front-coded dict");
        let nullable_dict = NullableFlatDict { flat, validity };
        let varbin_arr = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::UncachedNullable(Arc::new(UncachedNullableFlatDictReservation {
                dict: nullable_dict,
                reservation: None,
            })),
            vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::Nullable),
        );
        let shared = Shared::new(varbin_arr.clone());
        let shared_varbin = shared.clone().into_array();
        let canonical = VarBinViewArray::from_iter_nullable_str(refs).into_array();

        let cases = [
            ("%google%", LikeOptions::default()),
            (
                "%google%",
                LikeOptions {
                    negated: true,
                    case_insensitive: false,
                },
            ),
            ("https://www.google.com%", LikeOptions::default()),
            ("%.html", LikeOptions::default()),
            ("%Пуховички%", LikeOptions::default()),
            (
                "https://news.example.org/article/0001/index.html",
                LikeOptions::default(),
            ),
        ];
        for (pattern, options) in cases {
            assert_varbin_like_no_view_materialization(&varbin_arr, &canonical, pattern, options);
            assert_varbin_like_no_view_materialization(
                &shared_varbin,
                &canonical,
                pattern,
                options,
            );
            assert!(
                !shared.is_cached(),
                "Shared(VarBin) must never canonicalize/cache VarBinView for pattern {pattern}"
            );
        }

        // Also confirm dict-encoded execution over `Shared(VarBin)` matches canonical.
        let codes = PrimitiveArray::from_iter((0..1024_u32).map(|i| i % 512)).into_array();
        let dict_arr = DictArray::try_new(codes, shared_varbin).expect("dict over shared varbin");
        let pat = ConstantArray::new(Scalar::from("%Пуховички%"), 1024).into_array();
        let dict_out = Like::try_new(dict_arr.into_array(), pat, LikeOptions::default())
            .expect("dict like")
            .into_array()
            .execute::<BoolArray>(&mut exec_ctx)
            .expect("exec dict like");
        assert!(
            !shared.is_cached(),
            "Dict(Shared(VarBin)) Like must not canonicalize Shared(VarBin)"
        );
        let dict_mask = dict_out
            .validity()
            .expect("dict validity")
            .execute_mask(1024, &mut exec_ctx)
            .expect("dict mask");
        let dict_bits = dict_out.to_bit_buffer();
        for i in 0..1024 {
            let expected_opt = owned[i % 512].as_deref().map(|s| s.contains("Пуховички"));
            assert_eq!(dict_mask.value(i), expected_opt.is_some());
            if let Some(exp) = expected_opt {
                assert_eq!(dict_bits.value(i), exp);
            }
        }
    }

    /// Proves that string byte lengths are computed directly from `FlatDict`
    /// offsets without reading payloads and that selective view building
    /// allocates views only for surviving rows.
    #[test]
    fn front_coded_direct_lengths_and_selective_views_avoid_full_materialization() {
        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let owned = sample_utf8_dictionary(1024, false);
        let refs: Vec<Option<&str>> = owned.iter().map(|s| s.as_deref()).collect();
        let fc_vbv = encode_front_coded_utf8(&refs);
        let cache = ImmutableFileCache::new(64 << 20, None);
        let (flat, validity) =
            build_flat_dict_parts_from_front_coded(&fc_vbv, &mut exec_ctx, None, None, &cache)
                .ok()
                .expect("decode front-coded dict");
        assert!(validity.is_none());

        // Direct byte lengths from offsets alone (no payload read, 1 backing alloc).
        let len_alloc = RecyclingBufferAllocator::new(0);
        let lengths = offsets_to_lengths_in(flat.offsets.as_slice(), len_alloc.as_allocator_ref())
            .expect("compute direct lengths from offsets");
        let len_stats = len_alloc.stats();
        assert_eq!(len_stats.backing_alloc_calls, 1);
        assert!(len_stats.backing_alloc_bytes <= (1024 * std::mem::size_of::<u32>() + 512) as u64);
        for (idx, exp) in refs.iter().enumerate() {
            let exp_len = u32::try_from(exp.expect("all valid").len()).expect("u32 len");
            assert_eq!(lengths[idx], exp_len);
        }
        drop(lengths);
        len_alloc.clear();
        assert_eq!(len_alloc.stats().retained_bytes, 0);

        // Selective view materialization for 4 surviving rows out of 1,024.
        let selected_indices = [0_usize, 7, 13, 1023];
        let sel_alloc = RecyclingBufferAllocator::new(0);
        let payload = ByteBuffer::copy_from(&flat.bytes);
        let (buffers, views) = build_views_selected_from_offsets_in(
            0_u32,
            MAX_BUFFER_LEN,
            payload,
            flat.offsets.as_slice(),
            &selected_indices,
            sel_alloc.as_allocator_ref(),
        )
        .expect("selective views build");
        let sel_stats = sel_alloc.stats();
        assert_eq!(views.len(), selected_indices.len());
        let full_view_bytes =
            (1024 * std::mem::size_of::<vortex::array::arrays::varbinview::BinaryView>()) as u64;
        assert!(
            sel_stats.backing_alloc_bytes < full_view_bytes / 16,
            "selective views allocated {} B, expected << full {} B",
            sel_stats.backing_alloc_bytes,
            full_view_bytes
        );
        let handles: Arc<[BufferHandle]> =
            buffers.into_iter().map(BufferHandle::new_host).collect();
        let vbv = VarBinViewArray::new_handle(
            BufferHandle::new_host(views.into_byte_buffer()),
            handles,
            vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::NonNullable),
            Validity::NonNullable,
        );
        let vbv_source = FrontCodedEncodedSource::VarBinView { vbv };
        for (out_idx, &src_idx) in selected_indices.iter().enumerate() {
            let actual = vbv_source
                .encoded_slice(out_idx)
                .map(|b| std::str::from_utf8(b).expect("utf-8"));
            assert_eq!(actual, refs[src_idx]);
        }
        drop(vbv_source);
        sel_alloc.clear();
        assert_eq!(sel_alloc.stats().retained_bytes, 0);
    }

    /// Verifies prefix-tail strict sortedness tracking across intra-block,
    /// restart-block boundary, duplicate, shorter-prefix, and nullable cases.
    #[test]
    fn front_coded_sortedness_prefix_tail_parity() {
        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let cache = ImmutableFileCache::new(64 << 20, None);

        let strictly_sorted: Vec<String> = (0..70).map(|i| format!("prefix-{i:04}")).collect();
        let mut dup_adj = strictly_sorted.clone();
        dup_adj[5] = dup_adj[4].clone();
        let mut out_of_order_in_block = strictly_sorted.clone();
        out_of_order_in_block.swap(10, 11);
        let mut out_of_order_boundary = strictly_sorted.clone();
        out_of_order_boundary.swap(FRONT_CODE_BLOCK_SIZE - 1, FRONT_CODE_BLOCK_SIZE);
        let shorter_after_longer = vec!["ab".to_owned(), "a".to_owned()];

        let cases: &[(&[String], bool, bool)] = &[
            (&strictly_sorted, false, true),
            (&dup_adj, false, false),
            (&out_of_order_in_block, false, false),
            (&out_of_order_boundary, false, false),
            (&shorter_after_longer, false, false),
            (&strictly_sorted, true, false),
        ];

        for (idx, (values, with_null, expected_sorted)) in cases.iter().enumerate() {
            let mut refs: Vec<Option<&str>> = values.iter().map(|s| Some(s.as_str())).collect();
            if *with_null {
                refs[0] = None;
            }
            let fc = encode_front_coded_utf8(&refs);
            let (flat, _) =
                build_flat_dict_parts_from_front_coded(&fc, &mut exec_ctx, None, None, &cache)
                    .ok()
                    .expect("decode front-coded sortedness case");
            assert_eq!(
                flat.is_sorted, *expected_sorted,
                "sortedness mismatch for case {idx}"
            );
        }
    }
}
