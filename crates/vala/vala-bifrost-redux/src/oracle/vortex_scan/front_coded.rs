/// Zero-copy reader over front-coded dictionary entries backed directly by a
/// Vortex `VarBinView` or `VarBin` array without staging a canonical
/// `VarBinViewArray` copy.
enum FrontCodedEncodedSource {
    /// Direct host-buffer view over a `VarBinViewArray`.
    VarBinView {
        /// Owned `VarBinViewArray` handle keeping host buffers alive.
        vbv: vortex::array::arrays::VarBinViewArray,
        /// Cached host-buffer slices matching `vbv.data_buffers()`.
        buffers: Vec<ByteBuffer>,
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
            let owned = vbv.into_owned();
            let buffers = owned
                .data_buffers()
                .iter()
                .map(|handle| handle.as_host().clone())
                .collect();
            return Some(Self::VarBinView {
                vbv: owned,
                buffers,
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

    /// Returns the number of dictionary entries.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::VarBinView { vbv, .. } => vbv.len(),
            Self::VarBin { vb, .. } => vb.len(),
        }
    }

    /// Returns whether the underlying array dtype is binary rather than UTF-8.
    #[inline]
    fn is_binary(&self) -> bool {
        use vortex::array::dtype::DType;
        match self {
            Self::VarBinView { vbv, .. } => matches!(vbv.dtype(), DType::Binary(_)),
            Self::VarBin { vb, .. } => matches!(vb.dtype(), DType::Binary(_)),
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
        }
    }

    /// Returns the raw front-coded encoded byte slice for entry `idx`.
    #[inline]
    fn encoded_slice(&self, idx: usize) -> Option<&[u8]> {
        use vortex::array::dtype::PType;

        match self {
            Self::VarBinView { vbv, buffers } => {
                let view = vbv.views().get(idx)?;
                if view.is_inlined() {
                    Some(view.as_inlined().value())
                } else {
                    let vref = view.as_view();
                    buffers
                        .get(vref.buffer_index as usize)?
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
        }
    }
}

/// Computes exact expanded UTF-8 payload byte total for a front-coded
/// [`FrontCodedEncodedSource`] (all-valid or nullable) before allocating the
/// target [`FlatDict::bytes`] buffer.
fn estimate_front_coded_expanded_payload_bytes(
    source: &FrontCodedEncodedSource,
    mask: &vortex::mask::Mask,
) -> Option<usize> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let all_valid = matches!(mask, vortex::mask::Mask::AllTrue(_));
    let n = source.len();
    let mut prev_len = 0_usize;
    let mut total_bytes = 0_usize;
    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            prev_len = 0;
            continue;
        }
        let encoded = source.encoded_slice(idx)?;
        let cur_len = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            encoded.len()
        } else {
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len).ok()?;
            shared.saturating_add(suffix.len())
        };
        total_bytes = total_bytes.saturating_add(cur_len);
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

/// Decodes front-coded UTF-8/binary dictionary `values` (all-valid or nullable)
/// directly into contiguous [`FlatDict`] buffers plus an optional compact
/// validity bitmask in a single direct pass without intermediate
/// `VarBinViewArray` staging copies for `VarBin` or `VarBinView` inputs.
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
fn build_flat_dict_parts_from_front_coded(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<(FlatDict, Option<vortex::buffer::BitBuffer>), FrontCodedDecodeErr> {
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let source = if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
        borrowed
    } else {
        immutable_file_cache.record_staged_varbinview_copy();
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(exec_ctx)
            .map_err(FrontCodedDecodeErr::Vortex)?;
        let buffers = vbv
            .data_buffers()
            .iter()
            .map(|handle| handle.as_host().clone())
            .collect();
        FrontCodedEncodedSource::VarBinView { vbv, buffers }
    };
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
        estimate_front_coded_expanded_payload_bytes(&source, mask).unwrap_or(n.saturating_mul(16))
    };
    if u32::try_from(estimated_bytes).is_err() {
        return Err(FrontCodedDecodeErr::FallbackToDefault);
    }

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
        let encoded = source.encoded_slice(idx).ok_or_else(|| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "corrupt front-coded dictionary entry at index {idx}"
            ))
        })?;
        let cur_start = bytes.len();
        if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            bytes.extend_from_slice(encoded);
        } else {
            let prev_len = prev_end.saturating_sub(prev_start);
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)
                .map_err(FrontCodedDecodeErr::Vortex)?;
            bytes.extend_from_within(prev_start..prev_start + shared);
            bytes.extend_from_slice(suffix);
        }
        let cur_end = bytes.len();
        if idx > 0 && is_sorted && bytes[prev_start..prev_end] >= bytes[cur_start..cur_end] {
            is_sorted = false;
        }
        if cur_start == cur_end && empty_code.is_none() {
            empty_code = u32::try_from(idx).ok();
        }
        offsets.push(u32::try_from(cur_end).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?);
        prev_start = cur_start;
        prev_end = cur_end;
    }

    let is_binary = source.is_binary();
    drop(source);

    let payload_bytes_written = bytes.len();
    let offset_bytes_written = offsets.len().saturating_mul(std::mem::size_of::<u32>());
    immutable_file_cache.record_direct_decode_bytes(payload_bytes_written, offset_bytes_written);

    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::<u32>::from(offsets),
        bytes,
        is_sorted,
        empty_code,
        is_binary,
    };
    let validity = (!all_valid).then(|| mask.to_bit_buffer());
    Ok((flat, validity))
}

/// Decodes an all-valid front-coded dictionary into a contiguous [`FlatDict`].
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets or unexpectedly contains NULLs, or
/// `FrontCodedDecodeErr::Vortex` on corrupt front-coded stream data.
fn build_flat_dict_from_front_coded(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<FlatDict, FrontCodedDecodeErr> {
    let (flat, validity) = build_flat_dict_parts_from_front_coded(
        values,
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

/// Decodes a nullable front-coded dictionary into a contiguous
/// [`NullableFlatDict`].
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if the dictionary overflows
/// `u32` byte offsets, or `FrontCodedDecodeErr::Vortex` on corrupt front-coded
/// stream data.
fn build_nullable_flat_dict_from_front_coded(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    precomputed_payload_bytes: Option<usize>,
    precomputed_validity: Option<&vortex::mask::Mask>,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<NullableFlatDict, FrontCodedDecodeErr> {
    let (flat, validity) = build_flat_dict_parts_from_front_coded(
        values,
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
