//! Retained-byte measurement and [`CachedDecodedVarBinView`] dictionary wrapper.

use std::sync::{Arc, OnceLock};

use arrow::array::ArrayRef as ArrowArrayRef;
use arrow::datatypes::{DataType, Field};
use bytes::Bytes;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::{Bool, VarBinViewArray};
use vortex::array::buffer::BufferHandle;
use vortex::array::dtype::{DType, Nullability};
use vortex::array::validity::Validity;
use vortex::array::{ExecutionCtx, IntoArray as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::buffer::ByteBuffer;
use vortex::mask::Mask;

use super::decoded_onpair::DecodedOnPairKey;
use super::provenance::SegmentExternalOwner;
use crate::resources::MetadataReservation;
use crate::storage::file_cache::{
    ChargedEntry, FlatDict, FlatDictBytesOwner, RetainedFlatDict,
    varbin_array_from_retained_flat_dict,
};

/// Records a retained host allocation span `(ptr, size)` into `seen_allocs`,
/// deduplicating identical or subsumed spans so shared backing buffers or
/// overlapping slices are neither double-counted nor undercounted.
fn record_retained_span(seen_allocs: &mut Vec<(usize, usize)>, ptr: usize, size: usize) {
    if size == 0 {
        return;
    }
    let end = ptr.saturating_add(size);
    for &(existing_ptr, existing_size) in seen_allocs.iter() {
        let existing_end = existing_ptr.saturating_add(existing_size);
        if existing_ptr <= ptr && end <= existing_end {
            return;
        }
    }
    seen_allocs.retain(|&(existing_ptr, existing_size)| {
        let existing_end = existing_ptr.saturating_add(existing_size);
        !(ptr <= existing_ptr && existing_end <= end)
    });
    seen_allocs.push((ptr, size));
}

/// Compacts a host [`ByteBuffer`] into a tight allocation of exact known size
/// (unless it is backed by a [`SegmentExternalOwner`], which stays zero-copy
/// with its full `(base_ptr, base_len)` recorded), recording its exact retained
/// backing span into `seen_allocs`.
///
/// Compacting non-segment host buffers drops hidden parent slices, nonzero
/// slice prefixes, shared-buffer retention, and decoder trailing padding so the
/// recorded byte count is guaranteed to equal actual retained host memory.
fn compact_and_record_byte_buffer(
    buf: ByteBuffer,
    seen_allocs: &mut Vec<(usize, usize)>,
) -> ByteBuffer {
    if let Some(owner) = buf.external_owner::<SegmentExternalOwner>() {
        record_retained_span(seen_allocs, owner.origin.base_ptr, owner.origin.base_len);
        return buf;
    }
    let alignment = buf.alignment();
    if buf.is_empty() {
        return ByteBuffer::empty_aligned(alignment);
    }
    let mut mut_buf = vortex::buffer::ByteBufferMut::with_capacity_aligned(buf.len(), alignment);
    mut_buf.extend_from_slice(buf.as_slice());
    let ptr = mut_buf.as_ptr().addr();
    let cap = mut_buf.capacity();
    let compacted = mut_buf.freeze();
    record_retained_span(seen_allocs, ptr, cap);
    compacted
}

/// Compacts and measures one [`BufferHandle`], returning the resulting handle
/// and any non-host byte count.
fn compact_and_record_buffer_handle(
    handle: BufferHandle,
    seen_allocs: &mut Vec<(usize, usize)>,
) -> (BufferHandle, usize) {
    if !handle.is_on_host() {
        let len = handle.len();
        return (handle, len);
    }
    let compacted = compact_and_record_byte_buffer(handle.unwrap_host(), seen_allocs);
    (BufferHandle::new_host(compacted), 0)
}

/// Compacts non-segment host buffers of `values` into tight allocations of
/// exact known size and measures the full retained backing-allocation memory in
/// bytes.
///
/// Accounts for:
/// - `views` backing allocation (compacted to exact tight size, or full
///   [`SegmentExternalOwner`] backing when segment-backed);
/// - every deduplicated data payload buffer's exact retained allocation (plus
///   the `Arc<[BufferHandle]>` handle slice);
/// - validity buffer backing allocation when present (compacted when not
///   segment-backed); and
/// - fixed [`VarBinViewArray`] struct overhead.
#[must_use]
pub(crate) fn measure_varbinview_retained_bytes(
    values: VarBinViewArray,
) -> (VarBinViewArray, usize) {
    let row_count = values.len();
    let mut parts = values.into_data_parts();
    let mut seen_allocs: Vec<(usize, usize)> = Vec::with_capacity(parts.buffers.len() + 2);
    let (views, mut non_host_bytes) =
        compact_and_record_buffer_handle(parts.views, &mut seen_allocs);
    parts.views = views;

    let handle_slice_bytes = parts
        .buffers
        .len()
        .saturating_mul(size_of::<BufferHandle>());
    if let Some(slice) = Arc::get_mut(&mut parts.buffers) {
        for handle in slice.iter_mut() {
            let placeholder = BufferHandle::new_host(ByteBuffer::empty());
            let owned = std::mem::replace(handle, placeholder);
            let (compacted, non_host) = compact_and_record_buffer_handle(owned, &mut seen_allocs);
            *handle = compacted;
            non_host_bytes = non_host_bytes.saturating_add(non_host);
        }
    } else {
        let mut compacted_handles = Vec::with_capacity(parts.buffers.len());
        for handle in parts.buffers.iter() {
            let (compacted, non_host) =
                compact_and_record_buffer_handle(handle.clone(), &mut seen_allocs);
            compacted_handles.push(compacted);
            non_host_bytes = non_host_bytes.saturating_add(non_host);
        }
        parts.buffers = Arc::from(compacted_handles);
    }

    let extra_validity_bytes = match parts.validity {
        Validity::NonNullable | Validity::AllValid | Validity::AllInvalid => 0,
        Validity::Array(arr) => {
            if let Some(bool_arr) = arr.as_opt::<Bool>() {
                let (bit_offset, bit_len, raw_buf) = bool_arr.to_bit_buffer().into_inner();
                let compacted_buf = compact_and_record_byte_buffer(raw_buf, &mut seen_allocs);
                let compacted_bits =
                    vortex::buffer::BitBuffer::new_with_offset(compacted_buf, bit_len, bit_offset);
                let rebuilt_bool =
                    vortex::array::arrays::BoolArray::new(compacted_bits, Validity::NonNullable);
                parts.validity =
                    Validity::Array(vortex::array::IntoArray::into_array(rebuilt_bool));
                0
            } else {
                let min_bitmap = row_count.div_ceil(8);
                let bytes = usize::try_from(arr.nbytes())
                    .unwrap_or(min_bitmap)
                    .max(min_bitmap);
                parts.validity = Validity::Array(arr);
                bytes
            }
        }
    };

    let host_bytes: usize = seen_allocs
        .iter()
        .map(|&(_, size)| size)
        .fold(0usize, usize::saturating_add);
    let total = size_of::<VarBinViewArray>()
        .saturating_add(host_bytes)
        .saturating_add(non_host_bytes)
        .saturating_add(handle_slice_bytes)
        .saturating_add(extra_validity_bytes);

    let rebuilt =
        VarBinViewArray::new_handle(parts.views, parts.buffers, parts.dtype, parts.validity);
    (rebuilt, total)
}

/// Internal dictionary representation stored in [`CachedDecodedVarBinView`].
pub(super) enum DecodedDictBacking {
    /// Legacy canonical `VarBinViewArray` decoded from `OnPair`/`FSST` or test data.
    VarBinView(VarBinViewArray),
    /// Direct contiguous [`FlatDict`] (cache-resident or query-charged),
    /// lazily viewed as `VarBinViewArray` only for fallback/legacy callers.
    Flat {
        flat: RetainedFlatDict,
        lazy_vbv: OnceLock<VarBinViewArray>,
    },
}

/// Lazily computed canonical per-entry 64-bit hashes for a cache-resident
/// `VarBinView` dictionary, paired with its optional Oracle metadata-memory
/// reservation.
pub(super) struct CachedVarBinViewHashes {
    /// Canonical `LocalByteHasher::with_seed(BYTE_HASHER_SEED)` hash per entry.
    pub(super) hashes: Box<[u64]>,
    /// Optional Oracle metadata-memory reservation released when the owning
    /// [`CachedDecodedVarBinView`] drops.
    pub(super) _reservation: Option<MetadataReservation>,
}

/// Computes canonical per-entry 64-bit hashes for a [`VarBinViewArray`] using
/// `LocalByteHasher::with_seed(BYTE_HASHER_SEED)` without per-entry
/// `ByteBuffer` clones.
///
/// Consults `validity` before dereferencing any view so `NULL` slots never
/// touch potentially uninitialized or out-of-range buffer references (storing
/// positional `0_u64` entries instead). Uses checked buffer/range indexing for
/// valid entries, returning `None` if any valid view is out of bounds.
///
/// Returns `Some((hashes, valid_hashed_count))` on success.
#[must_use]
pub(super) fn compute_varbinview_entry_hashes(
    array: &VarBinViewArray,
    validity: &Mask,
) -> Option<(Box<[u64]>, usize)> {
    let views = array.views();
    if matches!(validity, Mask::AllFalse(_)) {
        return Some((vec![0_u64; views.len()].into_boxed_slice(), 0));
    }
    let hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
        crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
    );
    let all_valid = matches!(validity, Mask::AllTrue(_));
    let buffers: Vec<&[u8]> = (0..array.data_buffers().len())
        .map(|idx| array.buffer(idx).as_slice())
        .collect();
    let mut hashes = Vec::with_capacity(views.len());
    let mut computed_valid = 0_usize;
    for (idx, view) in views.iter().enumerate() {
        if !all_valid && !validity.value(idx) {
            hashes.push(0_u64);
            continue;
        }
        let slice: &[u8] = if view.is_inlined() {
            view.as_inlined().value()
        } else {
            let vref = view.as_view();
            let buf = buffers.get(vref.buffer_index as usize)?;
            buf.get(vref.as_range())?
        };
        hashes.push(hasher.hash_bytes(slice));
        computed_valid = computed_valid.saturating_add(1);
    }
    Some((hashes.into_boxed_slice(), computed_valid))
}

/// Owned, immutable canonical decoded dictionary paired with its full
/// retained-memory byte size and optional [`DecodedOnPairCache`]
/// [`MetadataReservation`] or borrower-pinned [`FlatDict`] reservation.
pub struct CachedDecodedVarBinView {
    /// Underlying decoded storage (`VarBinViewArray` or `FlatDict`).
    pub(super) backing: DecodedDictBacking,
    /// Full retained backing-allocation bytes of this dictionary.
    retained_bytes: usize,
    /// Optional Oracle metadata-memory reservation owned by this `Arc`.
    cache_reservation: Option<MetadataReservation>,
    /// Cache key in [`DecodedOnPairCache`] when this `VarBinView` entry is
    /// cache-resident, used to charge lazy [`Self::vbv_entry_hashes`] against
    /// the owning shard's byte budget and eviction accounting.
    pub(super) cache_key: Option<DecodedOnPairKey>,
    /// Lazily computed per-entry 64-bit hashes for cache-resident
    /// `DecodedDictBacking::VarBinView` entries.
    pub(super) vbv_entry_hashes: OnceLock<CachedVarBinViewHashes>,
}

impl CachedDecodedVarBinView {
    /// Wraps an uncached [`VarBinViewArray`], measuring its full retained
    /// backing-allocation bytes.
    #[must_use]
    pub(crate) fn new_uncached(array: VarBinViewArray) -> Self {
        let (array, retained_bytes) = measure_varbinview_retained_bytes(array);
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation: None,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Wraps an uncached [`VarBinViewArray`] with an explicit byte estimate
    /// (used only by unit tests exercising custom decode closures).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new_uncached_with_bytes(
        array: VarBinViewArray,
        retained_bytes: usize,
    ) -> Self {
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation: None,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Wraps a measured [`VarBinViewArray`] with an optional cache reservation
    /// for an uncached/refused entry.
    #[must_use]
    pub(super) const fn with_reservation(
        array: VarBinViewArray,
        retained_bytes: usize,
        cache_reservation: Option<MetadataReservation>,
    ) -> Self {
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Wraps a measured [`VarBinViewArray`] admitted to [`DecodedOnPairCache`]
    /// under `cache_key` so lazy per-entry hashes are accounted against the
    /// owning shard's byte ceiling, `total_bytes`, and eviction budget.
    #[must_use]
    pub(super) const fn with_cache_entry(
        array: VarBinViewArray,
        retained_bytes: usize,
        cache_reservation: Option<MetadataReservation>,
        cache_key: DecodedOnPairKey,
    ) -> Self {
        Self {
            backing: DecodedDictBacking::VarBinView(array),
            retained_bytes,
            cache_reservation,
            cache_key: Some(cache_key),
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Constructs a [`CachedDecodedVarBinView`] backed directly by a
    /// borrower-pinned [`ChargedEntry<FlatDict>`] from [`ImmutableFileCache`]
    /// with zero `VarBinViewArray::from_iter_str` copies.
    #[must_use]
    pub(super) fn from_charged_flat_dict(entry: Arc<ChargedEntry<FlatDict>>) -> Self {
        Self::from_retained_flat_dict(RetainedFlatDict::Cached(entry))
    }

    /// Constructs a [`CachedDecodedVarBinView`] directly over a
    /// [`RetainedFlatDict`] (cached or refused, all-valid or nullable) without
    /// rebuilding `VarBinViewArray`.
    #[must_use]
    pub(crate) fn from_retained_flat_dict(flat: RetainedFlatDict) -> Self {
        let retained_bytes = flat.retained_bytes();
        Self {
            backing: DecodedDictBacking::Flat {
                flat,
                lazy_vbv: OnceLock::new(),
            },
            retained_bytes,
            cache_reservation: None,
            cache_key: None,
            vbv_entry_hashes: OnceLock::new(),
        }
    }

    /// Returns the number of dictionary entries.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => arr.len(),
            DecodedDictBacking::Flat { flat, .. } => flat.flat().len(),
        }
    }

    /// Returns the raw UTF-8/binary bytes for dictionary entry `idx` without
    /// allocating or copying. NULL entries return an empty slice without
    /// dereferencing payload bytes.
    ///
    /// # Panics
    ///
    /// Panics if `idx` is out of bounds for the underlying dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn bytes_at(&self, idx: usize) -> &[u8] {
        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => {
                crate::oracle::vortex_engine::german_str::varbinview_bytes_at(arr, idx)
            }
            DecodedDictBacking::Flat { flat, .. } => {
                assert!(
                    idx < flat.flat().len(),
                    "dictionary index {idx} out of FlatDict bounds ({})",
                    flat.flat().len()
                );
                let code = u32::try_from(idx).expect("dictionary index fits in u32");
                flat.get_bytes(code).unwrap_or(&[])
            }
        }
    }

    /// Resolves the Vortex [`Mask`] validity for all entries in this dictionary.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reading validity fails.
    pub(crate) fn validity_mask(&self, ctx: &mut ExecutionCtx) -> DataFusionResult<Mask> {
        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => arr
                .validity()
                .map_err(|e| DataFusionError::External(Box::new(e)))?
                .execute_mask(arr.len(), ctx)
                .map_err(|e| DataFusionError::External(Box::new(e))),
            DecodedDictBacking::Flat { flat, .. } => Ok(flat.validity_mask()),
        }
    }

    /// Estimates the newly allocated Arrow buffer bytes required by
    /// [`Self::to_arrow_array`] for `expected_dt` (excluding shared [`FlatDict`]
    /// payload/offsets already charged at [`ImmutableFileCache`]).
    ///
    /// - Zero-copy `Utf8`/`Binary` over a `FlatDict` whose offsets fit `i32`
    ///   allocates `0` new bytes.
    /// - `Utf8View`/`BinaryView` over a `FlatDict` delegates to Vortex
    ///   `varbin_to_canonical`, allocating one 16-byte `BinaryView` descriptor
    ///   per dictionary entry (`len * 16`) while borrowing the underlying
    ///   string payload.
    /// - Other target types require an Arrow cast allocating the full output.
    #[must_use]
    pub(crate) fn arrow_allocation_bytes(&self, expected_dt: &DataType) -> usize {
        match &self.backing {
            DecodedDictBacking::Flat { flat, .. } => {
                let f = flat.flat();
                if matches!(expected_dt, DataType::Utf8 | DataType::Binary)
                    && i32::try_from(f.offsets.last().copied().unwrap_or(0)).is_ok()
                {
                    0
                } else if matches!(expected_dt, DataType::Utf8View | DataType::BinaryView) {
                    f.len().saturating_mul(std::mem::size_of::<u128>())
                } else {
                    f.retained_bytes()
                }
            }
            DecodedDictBacking::VarBinView(arr) => {
                if matches!(expected_dt, DataType::Utf8View | DataType::BinaryView) {
                    0
                } else {
                    usize::try_from(arr.nbytes()).unwrap_or(0)
                }
            }
        }
    }

    /// Exports this dictionary to an Arrow array matching `expected_dt`, sharing
    /// [`FlatDict`] offsets/bytes zero-copy when `expected_dt` is `Utf8` or
    /// `Binary` (`did_cast = false` when zero-copy over charged `FlatDict`).
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Arrow conversion or casting fails.
    pub(crate) fn to_arrow_array(
        &self,
        expected_dt: &DataType,
        expected_field: &Field,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(ArrowArrayRef, bool)> {
        match &self.backing {
            DecodedDictBacking::Flat { flat, .. } => {
                let f = flat.flat();
                if matches!(expected_dt, DataType::Utf8 | DataType::Binary)
                    && i32::try_from(f.offsets.last().copied().unwrap_or(0)).is_ok()
                {
                    let offsets_raw = arrow::buffer::Buffer::from(Bytes::from_owner(
                        f.offsets.clone().into_byte_buffer(),
                    ));
                    let offsets_scalar =
                        arrow::buffer::ScalarBuffer::<i32>::new(offsets_raw, 0, f.offsets.len());
                    let offsets = arrow::buffer::OffsetBuffer::new(offsets_scalar);
                    let values_buf = arrow::buffer::Buffer::from(Bytes::from_owner(
                        FlatDictBytesOwner(flat.clone()),
                    ));
                    let nulls = flat.validity().map(|bits| {
                        let raw =
                            arrow::buffer::Buffer::from(Bytes::from_owner(bits.inner().clone()));
                        arrow::buffer::NullBuffer::new(arrow::buffer::BooleanBuffer::new(
                            raw,
                            bits.offset(),
                            bits.len(),
                        ))
                    });
                    let arr: ArrowArrayRef = match expected_dt {
                        DataType::Utf8 => {
                            Arc::new(arrow::array::StringArray::new(offsets, values_buf, nulls))
                        }
                        DataType::Binary => {
                            Arc::new(arrow::array::BinaryArray::new(offsets, values_buf, nulls))
                        }
                        _ => unreachable!(),
                    };
                    return Ok((arr, false));
                }
                let nullability = if expected_field.is_nullable() || flat.has_nulls() {
                    Nullability::Nullable
                } else {
                    Nullability::NonNullable
                };
                let is_binary = f.is_binary
                    || matches!(
                        expected_dt,
                        DataType::Binary | DataType::BinaryView | DataType::LargeBinary
                    );
                let vx_dtype = if is_binary {
                    DType::Binary(nullability)
                } else {
                    DType::Utf8(nullability)
                };
                let vx_arr = varbin_array_from_retained_flat_dict(flat.clone(), vx_dtype);
                let arr = vx_arr
                    .execute_arrow(Some(expected_field), ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if arr.data_type() == expected_dt {
                    Ok((arr, false))
                } else {
                    let casted = arrow::compute::cast(&arr, expected_dt)
                        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
                    Ok((casted, true))
                }
            }
            DecodedDictBacking::VarBinView(arr) => {
                let arrow_vals = arr
                    .clone()
                    .into_array()
                    .execute_arrow(Some(expected_field), ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if arrow_vals.data_type() == expected_dt {
                    Ok((arrow_vals, false))
                } else {
                    let casted = arrow::compute::cast(&arrow_vals, expected_dt)
                        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
                    Ok((casted, true))
                }
            }
        }
    }

    /// Returns a [`VarBinViewArray`] view, materializing zero-copy views over
    /// `bytes` once if this dictionary is backed directly by [`FlatDict`].
    ///
    /// # Panics
    ///
    /// Panics if `VarBinArray` canonicalization fails on an already-validated
    /// [`FlatDict`], which cannot happen.
    #[must_use]
    pub(crate) fn array(&self) -> &VarBinViewArray {
        use vortex::array::VortexSessionExecute as _;

        match &self.backing {
            DecodedDictBacking::VarBinView(arr) => arr,
            DecodedDictBacking::Flat { flat, lazy_vbv } => lazy_vbv.get_or_init(|| {
                let nullability = if flat.has_nulls() {
                    Nullability::Nullable
                } else {
                    Nullability::NonNullable
                };
                let vx_dtype = if flat.flat().is_binary {
                    DType::Binary(nullability)
                } else {
                    DType::Utf8(nullability)
                };
                let vx_arr = varbin_array_from_retained_flat_dict(flat.clone(), vx_dtype);
                let mut ctx = crate::vortex::bifrost_process_session().create_execution_ctx();
                vx_arr
                    .execute::<VarBinViewArray>(&mut ctx)
                    .expect("VarBinArray from validated FlatDict canonicalizes cleanly")
            }),
        }
    }

    /// Returns the borrower-pinned [`FlatDict`] cache entry when backed by
    /// [`ImmutableFileCache`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn flat_dict(&self) -> Option<&Arc<ChargedEntry<FlatDict>>> {
        match &self.backing {
            DecodedDictBacking::VarBinView(_) => None,
            DecodedDictBacking::Flat { flat, .. } => flat.as_cached(),
        }
    }

    /// Returns the underlying [`RetainedFlatDict`] (cached or refused), if any.
    #[inline]
    #[must_use]
    pub(crate) const fn retained_flat_dict(&self) -> Option<&RetainedFlatDict> {
        match &self.backing {
            DecodedDictBacking::VarBinView(_) => None,
            DecodedDictBacking::Flat { flat, .. } => Some(flat),
        }
    }

    /// Returns the full retained backing-allocation bytes of this dictionary.
    #[inline]
    #[must_use]
    pub(crate) const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Returns the heap bytes currently retained by lazily computed
    /// `entry_hashes` on this dictionary (`0` before first access).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn entry_hashes_bytes(&self) -> usize {
        match &self.backing {
            DecodedDictBacking::Flat { flat, .. } => flat.entry_hashes_bytes(),
            DecodedDictBacking::VarBinView(_) => self
                .vbv_entry_hashes
                .get()
                .map_or(0, |c| c.hashes.len().saturating_mul(size_of::<u64>())),
        }
    }

    /// Returns `true` when this decoded dictionary is already charged against
    /// [`OracleMetadataResources`] or a pre-bound execution reservation.
    #[inline]
    #[must_use]
    pub(crate) fn is_cache_charged(&self) -> bool {
        if self.cache_reservation.is_some() {
            return true;
        }
        match &self.backing {
            DecodedDictBacking::VarBinView(_) => false,
            DecodedDictBacking::Flat { flat, .. } => flat.is_charged(),
        }
    }

    /// Returns the tenant-qualified 32-byte BLAKE3 cache digest when this
    /// decoded dictionary was admitted into [`DecodedOnPairCache`], or `None`
    /// for uncached/origin-free dictionaries.
    #[inline]
    #[must_use]
    pub(crate) fn cache_key_digest(&self) -> Option<[u8; 32]> {
        self.cache_key.map(|k| k.digest)
    }
}

impl std::ops::Deref for CachedDecodedVarBinView {
    type Target = VarBinViewArray;

    /// Borrows the canonical [`VarBinViewArray`] (materializing zero-copy views
    /// lazily when backed directly by [`FlatDict`]).
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.array()
    }
}
