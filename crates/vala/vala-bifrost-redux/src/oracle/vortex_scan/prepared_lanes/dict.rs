//! Prepared 1,024-row dictionary lanes, unified process-seeded SipHash-2-4-128
//! fingerprint binding, and Q27 zero-render length+code tile views.

use std::ops::Range;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
use vortex::array::arrays::{
    Constant, Dict, PrimitiveArray, Slice, VarBin, VarBinArray, VarBinView, VarBinViewArray,
};
use vortex::array::dtype::{DType, PType};
use vortex::array::scalar::Scalar;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef, ExecutionCtx, IntoArray as _};
use vortex::buffer::BitBuffer;
use vortex::encodings::fastlanes::{PreparedPrimitive, PrimitiveTileScratch, TileValidity};
use vortex::error::{VortexError, VortexResult, vortex_ensure, vortex_err};
use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};
use vortex::mask::Mask;
use vortex::session::{SessionExt as _, VortexSession};
use vortex_onpair::OnPair;

use super::super::{
    CachedFrontCodedFingerprintsEntry, CachedFrontCodedLengths, ChargedByteLengths,
    FrontCodedEncodedSource, VortexFrontCodedCacheSession, extract_front_coded_fingerprints,
    extract_front_coded_lengths, extract_segment_identity_from_array, session_decoded_onpair_cache,
    try_resolve_front_coded_fingerprints,
};
use super::{PreparedLaneStorage, TILE_ROWS};
use crate::oracle::engine::key::FingerprintKeys;
use crate::oracle::fused::distinct_exec::plan::TextPart;
use crate::oracle::fused::memory::FusedReservation;
use crate::storage::file_cache::{
    CacheAdmissionError, CacheAdmissionOutcome, FlatDict, FlatDictFp128Table, NullableFlatDict,
    RetainedFlatDict, extract_retained_flat_dict_any, varbin_array_from_retained_flat_dict,
};

/// Poll cancellation at most once every `CANCEL_POLL_STRIDE` entries.
const CANCEL_POLL_STRIDE: usize = 1_024;

/// Decoded 1,024-row dictionary codes tile borrowing directly from
/// [`PreparedLaneStorage`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct PreparedDictCodeTile<'a> {
    /// Decoded `u32` dictionary codes for valid rows in `0..len`.
    pub(crate) codes: &'a [u32],
    /// Conjoined ancestor, codes, and dictionary-values validity.
    pub(crate) validity: TileValidity<'a>,
}

/// Decoded 1,024-row SipHash-2-4-128 fingerprint tile borrowing directly from
/// [`PreparedLaneStorage`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct PreparedFingerprintTile<'a> {
    /// Process-seeded `[lo, hi]` 128-bit fingerprints (`[0, 0]` on NULL rows).
    pub(crate) fingerprints: &'a [[u64; 2]],
    /// Conjoined ancestor, codes, and dictionary-values validity.
    pub(crate) validity: TileValidity<'a>,
}

/// Q27 late-materialization tile exposing selected dictionary codes and byte
/// lengths without rendering output text.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PreparedQ27Tile<'a> {
    /// Selected tile-local row indices (`0..tile_len`).
    pub(crate) selected_rows: &'a [u32],
    /// Dictionary codes for each selected row.
    pub(crate) selected_codes: &'a [u32],
    /// Exact byte lengths for each selected row.
    pub(crate) selected_lengths: &'a [u32],
    /// Total logical rows inspected in this tile (`<= 1,024`).
    pub(crate) tile_rows: usize,
}

/// Options governing dictionary binding preparation: SipHash keys, requested
/// tables, front-coded hint, optional pool admission, and cancellation token.
#[derive(Clone, Copy)]
pub(crate) struct PreparedDictOptions<'a> {
    /// SipHash-2-4-128 key pair for fingerprint tables.
    pub(crate) keys: FingerprintKeys,
    /// Whether to bind per-code 128-bit fingerprints.
    pub(crate) compute_fingerprints: bool,
    /// Whether to bind per-code byte lengths.
    pub(crate) compute_byte_lengths: bool,
    /// Hint that dictionary values use front-coding (`OnPair`).
    pub(crate) front_coded: bool,
    /// Optional query memory pool governing uncached buffer allocations.
    pub(crate) pool: Option<&'a Arc<dyn MemoryPool>>,
    /// Optional cancellation token polled during construction.
    pub(crate) cancel: Option<&'a CancellationToken>,
}

impl<'a> PreparedDictOptions<'a> {
    /// Constructs options with no pool or cancellation token bound.
    #[must_use]
    pub(crate) const fn new(
        keys: FingerprintKeys,
        compute_fingerprints: bool,
        compute_byte_lengths: bool,
        front_coded: bool,
    ) -> Self {
        Self {
            keys,
            compute_fingerprints,
            compute_byte_lengths,
            front_coded,
            pool: None,
            cancel: None,
        }
    }

    /// Binds a governing query [`MemoryPool`] for uncached table allocations.
    #[must_use]
    pub(crate) const fn with_pool(mut self, pool: &'a Arc<dyn MemoryPool>) -> Self {
        self.pool = Some(pool);
        self
    }

    /// Binds a [`CancellationToken`] polled during construction.
    #[must_use]
    pub(crate) const fn with_cancel(mut self, cancel: &'a CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Owned, query-pool-governed buffer retaining its reservation until the last
/// borrower drops (field order guarantees `buf` drops before `_charge`).
#[derive(Clone)]
struct OwnedAdmittedVec<T> {
    buf: Arc<Vec<T>>,
    _charge: Option<Arc<FusedReservation>>,
}

/// Backing storage for per-code 128-bit fingerprints, borrowing cached tables
/// zero-copy and retaining their governing cache or pool handles.
#[derive(Clone)]
enum FingerprintsBacking {
    /// Zero-copy borrow of a cache- or pool-governed `FlatDictFp128Table`.
    FlatDict {
        table: Arc<FlatDictFp128Table>,
        range: Range<usize>,
    },
    /// Zero-copy borrow of a `CachedFrontCodedFingerprintsEntry`.
    FrontCoded {
        entry: Arc<CachedFrontCodedFingerprintsEntry>,
        range: Range<usize>,
    },
    /// Owned, query-pool-governed uncached fingerprint vector.
    Owned {
        owned: OwnedAdmittedVec<[u64; 2]>,
        range: Range<usize>,
    },
}

impl FingerprintsBacking {
    /// Borrows the sliced `[u64; 2]` fingerprint slice with zero copying.
    #[inline]
    fn as_slice(&self) -> &[[u64; 2]] {
        match self {
            Self::FlatDict { table, range } => &table.as_slice()[range.clone()],
            Self::FrontCoded { entry, range } => &entry.table.fingerprints[range.clone()],
            Self::Owned { owned, range } => &owned.buf[range.clone()],
        }
    }

    /// Narrows the borrowed range without copying or releasing the backing handle.
    fn slice(self, sub: Range<usize>) -> Self {
        match self {
            Self::FlatDict { table, range } => Self::FlatDict {
                table,
                range: (range.start + sub.start)..(range.start + sub.end),
            },
            Self::FrontCoded { entry, range } => Self::FrontCoded {
                entry,
                range: (range.start + sub.start)..(range.start + sub.end),
            },
            Self::Owned { owned, range } => Self::Owned {
                owned,
                range: (range.start + sub.start)..(range.start + sub.end),
            },
        }
    }
}

/// Backing storage for per-code `u32` byte lengths, borrowing charged cache
/// owners zero-copy or retaining query-pool reservations for uncached builds.
#[derive(Clone)]
enum ByteLengthsBacking {
    /// Zero-copy borrow of a shared [`ChargedByteLengths`] owner.
    Charged {
        owner: Arc<ChargedByteLengths>,
        range: Range<usize>,
    },
    /// Owned, query-pool-governed uncached byte-length vector.
    Owned {
        owned: OwnedAdmittedVec<u32>,
        range: Range<usize>,
    },
}

impl ByteLengthsBacking {
    /// Borrows the sliced `u32` byte-length slice with zero copying.
    #[inline]
    fn as_slice(&self) -> &[u32] {
        match self {
            Self::Charged { owner, range } => &owner.as_slice()[range.clone()],
            Self::Owned { owned, range } => &owned.buf[range.clone()],
        }
    }

    /// Narrows the borrowed range without copying or releasing the backing handle.
    fn slice(self, sub: Range<usize>) -> Self {
        match self {
            Self::Charged { owner, range } => Self::Charged {
                owner,
                range: (range.start + sub.start)..(range.start + sub.end),
            },
            Self::Owned { owned, range } => Self::Owned {
                owned,
                range: (range.start + sub.start)..(range.start + sub.end),
            },
        }
    }
}

/// Converts a [`VortexError`] into [`DataFusionError::External`].
#[inline]
pub(super) fn df_vortex_err(err: VortexError) -> DataFusionError {
    DataFusionError::External(Box::new(err))
}

/// Polls `cancel` and returns an execution error if cancelled.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is already cancelled.
#[inline]
pub(super) fn poll_cancel(
    cancel: Option<&CancellationToken>,
    context: &str,
) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution(format!("{context} cancelled")));
    }
    Ok(())
}

/// Reserves `elem_count * size_of::<T>()` bytes against `pool` before
/// reserving exact capacity in `Vec<T>`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
/// pre-admission charge or the system allocator fails `try_reserve_exact`.
pub(super) fn alloc_admitted_vec<T>(
    elem_count: usize,
    consumer_name: &'static str,
    pool: Option<&Arc<dyn MemoryPool>>,
) -> DataFusionResult<(Vec<T>, Option<Arc<FusedReservation>>)> {
    let bytes = elem_count.saturating_mul(size_of::<T>());
    let charge = if let Some(p) = pool {
        let mut res = FusedReservation::new(consumer_name, p);
        res.sync_exact(bytes)?;
        Some(Arc::new(res))
    } else {
        None
    };
    let mut buf = Vec::new();
    if elem_count > 0 {
        buf.try_reserve_exact(elem_count).map_err(|_| {
            DataFusionError::ResourcesExhausted(format!(
                "{consumer_name} failed to allocate {bytes} bytes"
            ))
        })?;
    }
    Ok((buf, charge))
}

/// Wraps an allocated `Vec<T>` and its optional reservation into an
/// [`OwnedAdmittedVec`].
fn finish_owned_vec<T>(buf: Vec<T>, charge: Option<Arc<FusedReservation>>) -> OwnedAdmittedVec<T> {
    OwnedAdmittedVec {
        buf: Arc::new(buf),
        _charge: charge,
    }
}

/// Grows `rolling` to accommodate `needed_len` bytes while admitting full
/// `old + next` reallocation overlap against `scratch_res` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `scratch_res` or the
/// allocator refuses the growth or post-reallocation reconciliation.
pub(super) fn grow_rolling_scratch(
    rolling: &mut Vec<u8>,
    scratch_res: &mut Option<FusedReservation>,
    needed_len: usize,
) -> DataFusionResult<()> {
    if needed_len <= rolling.capacity() {
        return Ok(());
    }
    let next_cap = needed_len.checked_next_power_of_two().unwrap_or(needed_len);
    let before_reserved = scratch_res.as_ref().map_or(0, FusedReservation::reserved);
    if let Some(res) = scratch_res.as_mut() {
        res.try_grow(next_cap)?;
    }
    if rolling
        .try_reserve_exact(next_cap.saturating_sub(rolling.len()))
        .is_err()
    {
        if let Some(res) = scratch_res.as_mut() {
            let _ = res.sync_exact(before_reserved);
        }
        return Err(DataFusionError::ResourcesExhausted(format!(
            "allocator refused growing front-coded rolling scratch to {next_cap} bytes"
        )));
    }
    if let Some(res) = scratch_res.as_mut() {
        res.sync_exact(rolling.capacity())?;
    }
    Ok(())
}

/// Unified prepared dictionary metadata binding fingerprints, lengths, and
/// validity across all supported Vortex and cached dictionary representations.
#[derive(Clone)]
pub(crate) struct PreparedDictBinding {
    fingerprints: Option<FingerprintsBacking>,
    byte_lengths: Option<ByteLengthsBacking>,
    validity: Option<BitBuffer>,
    retained_lengths: Option<Arc<CachedFrontCodedLengths>>,
    dict_len: usize,
    all_valid: bool,
}

impl std::fmt::Debug for PreparedDictBinding {
    /// Formats summary dictionary binding metadata without dumping retained buffers.
    ///
    /// # Errors
    ///
    /// Returns [`std::fmt::Error`] if writing into `f` fails.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedDictBinding")
            .field("dict_len", &self.dict_len)
            .field("all_valid", &self.all_valid)
            .field("has_fingerprints", &self.fingerprints.is_some())
            .field("has_byte_lengths", &self.byte_lengths.is_some())
            .field("validity", &self.validity)
            .field("has_retained_lengths", &self.retained_lengths.is_some())
            .finish_non_exhaustive()
    }
}

impl PreparedDictBinding {
    /// Builds a [`PreparedDictBinding`] from a cached [`RetainedFlatDict`]
    /// using `opts` (propagating cache errors, borrowing cached process-seeded
    /// `entry_fp128` zero-copy while retaining its charged handle, pre-admitting
    /// uncached buffers, and polling cancellation).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache or pool
    /// admission fails, or [`DataFusionError::Execution`] if cancelled or a
    /// dictionary length overflows `u32`.
    pub(crate) fn from_retained_flat_dict(
        retained: &RetainedFlatDict,
        opts: PreparedDictOptions<'_>,
    ) -> DataFusionResult<Self> {
        poll_cancel(opts.cancel, "flat dictionary binding")?;
        let flat = retained.flat();
        let dict_len = flat.len();
        let all_valid = !retained.has_nulls();
        let validity = match retained {
            RetainedFlatDict::CachedNullable(entry) => entry.value().validity.clone(),
            RetainedFlatDict::UncachedNullable(entry) => entry.dict.validity.clone(),
            RetainedFlatDict::Cached(_) | RetainedFlatDict::Uncached(_) => None,
        };
        let fingerprints =
            Self::bind_flat_dict_fingerprints(retained, validity.as_ref(), dict_len, opts)?;
        let byte_lengths = if opts.compute_byte_lengths {
            let (mut lens, charge) = alloc_admitted_vec(
                dict_len,
                "bifrost-vortex-prepared-flat-dict-lengths",
                opts.pool,
            )?;
            let offsets = flat.offsets.as_slice();
            for idx in 0..dict_len {
                if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                    poll_cancel(opts.cancel, "flat dictionary length binding")?;
                }
                if validity.as_ref().is_none_or(|v| v.value(idx)) {
                    let start = offsets.get(idx).copied().unwrap_or(0);
                    let end = offsets.get(idx + 1).copied().unwrap_or(start);
                    lens.push(end.saturating_sub(start));
                } else {
                    lens.push(0_u32);
                }
            }
            Some(ByteLengthsBacking::Owned {
                owned: finish_owned_vec(lens, charge),
                range: 0..dict_len,
            })
        } else {
            None
        };
        Ok(Self {
            fingerprints,
            byte_lengths,
            validity,
            retained_lengths: None,
            dict_len,
            all_valid,
        })
    }

    /// Resolves fingerprint backing for a [`RetainedFlatDict`], borrowing cached
    /// or pool-admitted `FlatDictFp128Table` zero-copy when process-keyed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if cache admission, pool admission, or
    /// cancellation fails.
    fn bind_flat_dict_fingerprints(
        retained: &RetainedFlatDict,
        validity: Option<&BitBuffer>,
        dict_len: usize,
        opts: PreparedDictOptions<'_>,
    ) -> DataFusionResult<Option<FingerprintsBacking>> {
        if !opts.compute_fingerprints {
            return Ok(None);
        }
        if opts.keys == FingerprintKeys::process() {
            let table = match retained {
                RetainedFlatDict::Cached(entry) => Some(entry.entry_fp128(opts.cancel)?),
                RetainedFlatDict::CachedNullable(entry) => Some(entry.entry_fp128(opts.cancel)?),
                RetainedFlatDict::Uncached(_) | RetainedFlatDict::UncachedNullable(_) => opts
                    .pool
                    .map(|pool| retained.entry_fp128(pool, opts.cancel))
                    .transpose()?,
            };
            if let Some(table) = table {
                return Ok(Some(FingerprintsBacking::FlatDict {
                    table,
                    range: 0..dict_len,
                }));
            }
        }
        let flat = retained.flat();
        let (mut fps, charge) =
            alloc_admitted_vec(dict_len, "bifrost-vortex-prepared-flat-dict-fps", opts.pool)?;
        for idx in 0..dict_len {
            if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                poll_cancel(opts.cancel, "flat dictionary fingerprint binding")?;
            }
            if validity.is_none_or(|v| v.value(idx)) {
                let code = u32::try_from(idx).map_err(|_| {
                    DataFusionError::Execution(format!("dictionary length {dict_len} exceeds u32"))
                })?;
                let bytes = flat.get_bytes(code).unwrap_or(&[]);
                fps.push(opts.keys.fingerprint(bytes));
            } else {
                fps.push([0_u64, 0_u64]);
            }
        }
        Ok(Some(FingerprintsBacking::Owned {
            owned: finish_owned_vec(fps, charge),
            range: 0..dict_len,
        }))
    }

    /// Builds a [`PreparedDictBinding`] from any supported dictionary `values`
    /// array (`CachedFrontCodedFingerprintsEntry`, `CachedFrontCodedLengths`,
    /// `OnPair`, `VarBinView`, `VarBin`, `Constant`, or `Slice` wrapping any of
    /// them).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory admission fails, execution is
    /// cancelled, or decoding front-coded streams, slicing, or validity fails.
    pub(crate) fn from_values_array(
        values: &ArrayRef,
        opts: PreparedDictOptions<'_>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        poll_cancel(opts.cancel, "dictionary values binding")?;
        let mut cur = values.clone();
        let mut slice_bounds: Option<Range<usize>> = None;
        loop {
            cur = crate::oracle::vortex_engine::vector::unwrap_shared(cur);
            if let Some(sliced) = cur.as_opt::<Slice>() {
                let r = sliced.slice_range().clone();
                slice_bounds = Some(match slice_bounds {
                    None => r,
                    Some(outer) => (r.start + outer.start)..(r.start + outer.end),
                });
                cur = sliced.child().clone();
                continue;
            }
            break;
        }
        let mut binding = Self::from_unsliced_values(&cur, opts, ctx)?;
        if let Some(range) = slice_bounds {
            binding = binding.slice_range(range)?;
        }
        Ok(binding)
    }

    /// Narrows all retained per-code tables to `range` zero-copy.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::External`] if `range` is out of bounds for
    /// `self.dict_len`.
    fn slice_range(self, range: Range<usize>) -> DataFusionResult<Self> {
        if range.start > range.end || range.end > self.dict_len {
            return Err(df_vortex_err(vortex_err!(
                "dictionary values slice {:?} out of bounds for len {}",
                range,
                self.dict_len
            )));
        }
        let new_len = range.len();
        let fingerprints = self.fingerprints.map(|b| b.slice(range.clone()));
        let byte_lengths = self.byte_lengths.map(|b| b.slice(range.clone()));
        let validity = self.validity.map(|bits| bits.slice(range));
        let all_valid = validity
            .as_ref()
            .is_none_or(|bits| bits.true_count() == new_len);
        Ok(Self {
            fingerprints,
            byte_lengths,
            validity: if all_valid { None } else { validity },
            retained_lengths: self.retained_lengths,
            dict_len: new_len,
            all_valid,
        })
    }

    /// Wraps [`CachedFrontCodedFingerprintsEntry`] zero-copy, sharing its
    /// retained fingerprint and byte-length tables across workers and slices.
    fn from_front_coded_entry(
        entry: &Arc<CachedFrontCodedFingerprintsEntry>,
        opts: PreparedDictOptions<'_>,
    ) -> Self {
        let dict_len = entry.table.len();
        let all_valid = entry.table.validity.is_none();
        let validity = entry.table.validity.clone();
        let fingerprints = opts
            .compute_fingerprints
            .then(|| FingerprintsBacking::FrontCoded {
                entry: Arc::clone(entry),
                range: 0..dict_len,
            });
        let byte_lengths = opts
            .compute_byte_lengths
            .then(|| ByteLengthsBacking::Charged {
                owner: Arc::clone(&entry.byte_lengths),
                range: 0..dict_len,
            });
        Self {
            fingerprints,
            byte_lengths,
            validity,
            retained_lengths: None,
            dict_len,
            all_valid,
        }
    }

    /// Resolves retained [`ImmutableFileCache`] or [`DecodedOnPairCache`]
    /// dictionary state before decoding `OnPair`, `VarBin`, or `VarBinView`
    /// values so the parent fingerprint table is built once and shared.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if cache admission, decoding, or
    /// cancellation fails.
    fn try_bind_from_retained_session(
        values: &ArrayRef,
        opts: PreparedDictOptions<'_>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Self>> {
        if !opts.front_coded
            && values.as_opt::<OnPair>().is_some()
            && extract_segment_identity_from_array(values).is_some()
            && let Some(onpair_cache) = session_decoded_onpair_cache(ctx.session())
        {
            let cached = onpair_cache.get_or_decode_varbinview_with_context(
                values,
                ctx,
                None,
                opts.cancel,
            )?;
            if let Some(retained) = cached.retained_flat_dict() {
                return Self::from_retained_flat_dict(retained, opts).map(Some);
            }
            return Self::from_varbinview(cached.array(), opts, ctx).map(Some);
        }
        if opts.front_coded
            || !opts.compute_fingerprints
            || opts.keys != FingerprintKeys::process()
            || values.is_empty()
        {
            return Ok(None);
        }
        let Some(fc_var) = ctx
            .session()
            .get_opt::<VortexFrontCodedCacheSession>()
            .map(|v| Arc::clone(&v.0))
        else {
            return Ok(None);
        };
        let Some(identity) = extract_segment_identity_from_array(values) else {
            return Ok(None);
        };
        let is_binary = match values.dtype() {
            DType::Binary(_) => true,
            DType::Utf8(_) => false,
            _ => return Ok(None),
        };
        let (flat_key, _is_mapped) = fc_var.resolve_key_mapped(identity);
        let file_cache = &fc_var.immutable_file_cache;
        if let Some(retained) = file_cache.get_flat_dict_any(&flat_key)
            && retained.flat().len() == values.len()
            && retained.flat().is_binary == is_binary
        {
            return Self::from_retained_flat_dict(&retained, opts).map(Some);
        }
        let Some((flat, validity, est_bytes)) = build_flat_dict_parts_for_cache(values, ctx)?
        else {
            return Ok(None);
        };
        if let Some(bits) = validity {
            let mut opt = Some(NullableFlatDict {
                flat,
                validity: Some(bits),
            });
            match file_cache.try_get_or_insert_nullable_flat_dict_cancellable(
                flat_key,
                est_bytes,
                opts.cancel,
                || -> Result<NullableFlatDict, std::convert::Infallible> {
                    file_cache.record_flat_dict_build();
                    Ok(opt.take().expect("nullable flat dict moved once"))
                },
            ) {
                Ok(CacheAdmissionOutcome::Cached(entry)) => {
                    let retained = RetainedFlatDict::CachedNullable(entry);
                    return Self::from_retained_flat_dict(&retained, opts).map(Some);
                }
                Ok(CacheAdmissionOutcome::Uncached(_) | CacheAdmissionOutcome::Refused) => {
                    return Ok(None);
                }
                Err(CacheAdmissionError::Cancelled) => {
                    return Err(DataFusionError::Execution(
                        "dictionary binding cancelled".to_owned(),
                    ));
                }
                Err(CacheAdmissionError::Build(never)) => match never {},
            }
        }
        let mut opt = Some(flat);
        match file_cache.try_get_or_insert_flat_dict_cancellable(
            flat_key,
            est_bytes,
            opts.cancel,
            || -> Result<FlatDict, std::convert::Infallible> {
                file_cache.record_flat_dict_build();
                Ok(opt.take().expect("flat dict moved once"))
            },
        ) {
            Ok(CacheAdmissionOutcome::Cached(entry)) => {
                let retained = RetainedFlatDict::Cached(entry);
                Self::from_retained_flat_dict(&retained, opts).map(Some)
            }
            Ok(CacheAdmissionOutcome::Uncached(_) | CacheAdmissionOutcome::Refused) => Ok(None),
            Err(CacheAdmissionError::Cancelled) => Err(DataFusionError::Execution(
                "dictionary binding cancelled".to_owned(),
            )),
            Err(CacheAdmissionError::Build(never)) => match never {},
        }
    }

    /// Resolves an unsliced dictionary `values` array.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding, admission, cancellation, or
    /// validity evaluation fails.
    fn from_unsliced_values(
        values: &ArrayRef,
        opts: PreparedDictOptions<'_>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        poll_cancel(opts.cancel, "unsliced dictionary binding")?;
        if let Some(entry) = extract_front_coded_fingerprints(values)
            && opts.keys == FingerprintKeys::process()
        {
            return Ok(Self::from_front_coded_entry(&entry, opts));
        }
        if !opts.compute_fingerprints
            && let Some(cached_len) = extract_front_coded_lengths(values)
        {
            return Ok(Self::from_cached_lengths(
                cached_len,
                opts.compute_byte_lengths,
            ));
        }
        if let Some(retained) = extract_retained_flat_dict_any(values) {
            return Self::from_retained_flat_dict(&retained, opts);
        }
        if opts.keys == FingerprintKeys::process()
            && let Some(entry) = try_resolve_front_coded_fingerprints(values, ctx)?
        {
            return Ok(Self::from_front_coded_entry(&entry, opts));
        }
        if let Some(constant) = values.as_opt::<Constant>() {
            return Self::from_constant(constant.scalar(), constant.len(), opts);
        }
        if let Some(cached_binding) = Self::try_bind_from_retained_session(values, opts, ctx)? {
            return Ok(cached_binding);
        }
        if opts.front_coded || values.as_opt::<OnPair>().is_some() {
            return Self::from_front_coded(values, opts, ctx);
        }
        if let Some(vbv) = values.as_opt::<VarBinView>() {
            return Self::from_varbinview(&vbv.into_owned(), opts, ctx);
        }
        if let Some(vb) = values.as_opt::<VarBin>() {
            return Self::from_varbin(&vb.into_owned(), opts, ctx);
        }
        let vbv = values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(df_vortex_err)?;
        Self::from_varbinview(&vbv, opts, ctx)
    }

    /// Wraps [`CachedFrontCodedLengths`] zero-copy without touching row strings.
    fn from_cached_lengths(
        cached_len: Arc<CachedFrontCodedLengths>,
        compute_byte_lengths: bool,
    ) -> Self {
        let dict_len = cached_len.len();
        let (validity, all_valid) = match cached_len.validity() {
            None | Some(Mask::AllTrue(_)) => (None, true),
            Some(Mask::AllFalse(_)) => (Some(BitBuffer::new_unset(dict_len)), false),
            Some(Mask::Values(vals)) => {
                let bits = vals.bit_buffer().clone();
                let all_ok = bits.true_count() == dict_len;
                (if all_ok { None } else { Some(bits) }, all_ok)
            }
        };
        let byte_lengths = compute_byte_lengths.then(|| ByteLengthsBacking::Charged {
            owner: Arc::clone(cached_len.charged_byte_lengths()),
            range: 0..dict_len,
        });
        Self {
            fingerprints: None,
            byte_lengths,
            validity,
            retained_lengths: Some(cached_len),
            dict_len,
            all_valid,
        }
    }

    /// Builds binding tables from a `ConstantArray` dictionary values array.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission fails,
    /// [`DataFusionError::Execution`] if cancelled, or
    /// [`DataFusionError::External`] if `scalar` has an unsupported dtype or
    /// overflows `u32`.
    fn from_constant(
        scalar: &Scalar,
        len: usize,
        opts: PreparedDictOptions<'_>,
    ) -> DataFusionResult<Self> {
        let (fp_val, len_val, is_null) = if scalar.is_null() {
            ([0_u64, 0_u64], 0_u32, true)
        } else {
            with_constant_scalar_bytes(scalar, |bytes| -> DataFusionResult<_> {
                let blen = u32::try_from(bytes.len())
                    .map_err(|_| df_vortex_err(vortex_err!("constant dict entry overflows u32")))?;
                let fp = if opts.compute_fingerprints {
                    opts.keys.fingerprint(bytes)
                } else {
                    [0_u64, 0_u64]
                };
                Ok((fp, blen, false))
            })??
        };
        let fingerprints = if opts.compute_fingerprints {
            let (mut fps, charge) =
                alloc_admitted_vec(len, "bifrost-vortex-prepared-const-dict-fps", opts.pool)?;
            for idx in 0..len {
                if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                    poll_cancel(opts.cancel, "constant dictionary binding")?;
                }
                fps.push(fp_val);
            }
            Some(FingerprintsBacking::Owned {
                owned: finish_owned_vec(fps, charge),
                range: 0..len,
            })
        } else {
            None
        };
        let byte_lengths = if opts.compute_byte_lengths {
            let (mut lens, charge) =
                alloc_admitted_vec(len, "bifrost-vortex-prepared-const-dict-lengths", opts.pool)?;
            for idx in 0..len {
                if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                    poll_cancel(opts.cancel, "constant dictionary length binding")?;
                }
                lens.push(len_val);
            }
            Some(ByteLengthsBacking::Owned {
                owned: finish_owned_vec(lens, charge),
                range: 0..len,
            })
        } else {
            None
        };
        Ok(Self {
            fingerprints,
            byte_lengths,
            validity: is_null.then(|| BitBuffer::new_unset(len)),
            retained_lengths: None,
            dict_len: len,
            all_valid: !is_null,
        })
    }

    /// Builds binding tables from a plain `VarBinViewArray`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory admission fails, execution is
    /// cancelled, or Vortex validity execution fails.
    fn from_varbinview(
        vbv: &VarBinViewArray,
        opts: PreparedDictOptions<'_>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        let len = vbv.len();
        let mask = vbv
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(len, ctx)
            .map_err(df_vortex_err)?;
        let (validity, all_valid) = mask_to_bit_buffer(&mask, len);
        let fingerprints = if opts.compute_fingerprints {
            let (mut fps, charge) =
                alloc_admitted_vec(len, "bifrost-vortex-prepared-vbv-dict-fps", opts.pool)?;
            for i in 0..len {
                if i.is_multiple_of(CANCEL_POLL_STRIDE) {
                    poll_cancel(opts.cancel, "VarBinView dictionary fingerprint binding")?;
                }
                if !all_valid && !mask.value(i) {
                    fps.push([0_u64, 0_u64]);
                } else {
                    fps.push(opts.keys.fingerprint(vbv.bytes_at(i).as_slice()));
                }
            }
            Some(FingerprintsBacking::Owned {
                owned: finish_owned_vec(fps, charge),
                range: 0..len,
            })
        } else {
            None
        };
        let byte_lengths = if opts.compute_byte_lengths {
            let (mut lens, charge) =
                alloc_admitted_vec(len, "bifrost-vortex-prepared-vbv-dict-lengths", opts.pool)?;
            for (i, view) in vbv.views().iter().enumerate() {
                if i.is_multiple_of(CANCEL_POLL_STRIDE) {
                    poll_cancel(opts.cancel, "VarBinView dictionary length binding")?;
                }
                lens.push(if !all_valid && !mask.value(i) {
                    0_u32
                } else {
                    view.len()
                });
            }
            Some(ByteLengthsBacking::Owned {
                owned: finish_owned_vec(lens, charge),
                range: 0..len,
            })
        } else {
            None
        };
        Ok(Self {
            fingerprints,
            byte_lengths,
            validity,
            retained_lengths: None,
            dict_len: len,
            all_valid,
        })
    }

    /// Builds binding tables from a `VarBinArray` without copying entry payloads.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if memory admission fails, execution is
    /// cancelled, or offsets/validity are invalid or out of bounds.
    fn from_varbin(
        vb: &VarBinArray,
        opts: PreparedDictOptions<'_>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        let len = vb.len();
        let mask = vb
            .validity()
            .map_err(df_vortex_err)?
            .execute_mask(len, ctx)
            .map_err(df_vortex_err)?;
        let (validity, all_valid) = mask_to_bit_buffer(&mask, len);
        let offsets = vb
            .offsets()
            .clone()
            .execute::<PrimitiveArray>(ctx)
            .map_err(df_vortex_err)?;
        let bytes = vb.bytes();
        let (mut fps, fp_charge) = if opts.compute_fingerprints {
            alloc_admitted_vec(len, "bifrost-vortex-prepared-vb-dict-fps", opts.pool)?
        } else {
            (Vec::new(), None)
        };
        let (mut lens, len_charge) = if opts.compute_byte_lengths {
            alloc_admitted_vec(len, "bifrost-vortex-prepared-vb-dict-lengths", opts.pool)?
        } else {
            (Vec::new(), None)
        };
        for i in 0..len {
            if i.is_multiple_of(CANCEL_POLL_STRIDE) {
                poll_cancel(opts.cancel, "VarBin dictionary binding")?;
            }
            if !all_valid && !mask.value(i) {
                if opts.compute_fingerprints {
                    fps.push([0_u64, 0_u64]);
                }
                if opts.compute_byte_lengths {
                    lens.push(0_u32);
                }
                continue;
            }
            let (start, end) = varbin_offset_pair(&offsets, i).map_err(df_vortex_err)?;
            if opts.compute_fingerprints {
                let slice = bytes.get(start..end).ok_or_else(|| {
                    df_vortex_err(vortex_err!("VarBin offsets {start}..{end} out of bounds"))
                })?;
                fps.push(opts.keys.fingerprint(slice));
            }
            if opts.compute_byte_lengths {
                let blen = u32::try_from(end.saturating_sub(start))
                    .map_err(|_| df_vortex_err(vortex_err!("VarBin entry overflows u32")))?;
                lens.push(blen);
            }
        }
        Ok(Self {
            fingerprints: opts
                .compute_fingerprints
                .then(|| FingerprintsBacking::Owned {
                    owned: finish_owned_vec(fps, fp_charge),
                    range: 0..len,
                }),
            byte_lengths: opts
                .compute_byte_lengths
                .then(|| ByteLengthsBacking::Owned {
                    owned: finish_owned_vec(lens, len_charge),
                    range: 0..len,
                }),
            validity,
            retained_lengths: None,
            dict_len: len,
            all_valid,
        })
    }

    /// Streams front-coded (`OnPair`, `VarBin`, or `VarBinView`) entries with a
    /// single bounded rolling buffer, hashing via `opts.keys` without full
    /// `FlatDict` expansion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if table/scratch pool admission fails,
    /// execution is cancelled, or front-coded prefix decoding fails.
    fn from_front_coded(
        values: &ArrayRef,
        opts: PreparedDictOptions<'_>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Self> {
        let source = open_front_coded_source(values, ctx).map_err(df_vortex_err)?;
        let len = values.len();
        let mask = source.validity_mask(ctx).map_err(df_vortex_err)?;
        let (validity, all_valid) = mask_to_bit_buffer(&mask, len);
        let (mut fps, fp_charge) = if opts.compute_fingerprints {
            alloc_admitted_vec(len, "bifrost-vortex-prepared-fc-dict-fps", opts.pool)?
        } else {
            (Vec::new(), None)
        };
        let (mut lens, len_charge) = if opts.compute_byte_lengths {
            alloc_admitted_vec(len, "bifrost-vortex-prepared-fc-dict-lengths", opts.pool)?
        } else {
            (Vec::new(), None)
        };
        let mut scratch_res = opts
            .pool
            .map(|p| FusedReservation::new("bifrost-vortex-prepared-fc-rolling", p));
        let mut rolling = Vec::new();
        let mut prev_len = 0_usize;
        for idx in 0..len {
            if idx.is_multiple_of(CANCEL_POLL_STRIDE) {
                poll_cancel(opts.cancel, "front-coded dictionary binding")?;
            }
            if !all_valid && !mask.value(idx) {
                rolling.clear();
                prev_len = 0;
                if opts.compute_fingerprints {
                    fps.push([0_u64, 0_u64]);
                }
                if opts.compute_byte_lengths {
                    lens.push(0_u32);
                }
                continue;
            }
            let encoded = source
                .encoded_slice(idx)
                .ok_or_else(|| df_vortex_err(vortex_err!("corrupt front-coded entry at {idx}")))?;
            let cur_len = step_front_coded_entry(
                idx,
                encoded,
                prev_len,
                opts.compute_fingerprints,
                &mut rolling,
                &mut scratch_res,
            )?;
            if opts.compute_fingerprints {
                fps.push(opts.keys.fingerprint(&rolling));
            }
            prev_len = cur_len;
            if opts.compute_byte_lengths {
                let blen = u32::try_from(cur_len)
                    .map_err(|_| df_vortex_err(vortex_err!("front-coded entry overflows u32")))?;
                lens.push(blen);
            }
        }
        Ok(Self {
            fingerprints: opts
                .compute_fingerprints
                .then(|| FingerprintsBacking::Owned {
                    owned: finish_owned_vec(fps, fp_charge),
                    range: 0..len,
                }),
            byte_lengths: opts
                .compute_byte_lengths
                .then(|| ByteLengthsBacking::Owned {
                    owned: finish_owned_vec(lens, len_charge),
                    range: 0..len,
                }),
            validity,
            retained_lengths: None,
            dict_len: len,
            all_valid,
        })
    }

    /// Returns the number of entries in this dictionary binding.
    #[inline]
    #[must_use]
    pub(crate) const fn dict_len(&self) -> usize {
        self.dict_len
    }

    /// Returns `true` when entry `code` is non-null.
    #[inline]
    #[must_use]
    pub(crate) fn is_valid(&self, code: u32) -> bool {
        let idx = code as usize;
        idx < self.dict_len
            && (self.all_valid || self.validity.as_ref().is_some_and(|v| v.value(idx)))
    }

    /// Returns the 128-bit fingerprint for valid `code`.
    #[inline]
    #[must_use]
    pub(crate) fn fingerprint(&self, code: u32) -> Option<[u64; 2]> {
        self.is_valid(code)
            .then(|| {
                self.fingerprints
                    .as_ref()?
                    .as_slice()
                    .get(code as usize)
                    .copied()
            })
            .flatten()
    }

    /// Returns the byte length for valid `code`.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn byte_length(&self, code: u32) -> Option<u32> {
        self.is_valid(code)
            .then(|| {
                self.byte_lengths
                    .as_ref()?
                    .as_slice()
                    .get(code as usize)
                    .copied()
            })
            .flatten()
    }

    /// Returns the bound `[lo, hi]` 128-bit fingerprint slice when computed.
    #[inline]
    #[must_use]
    pub(crate) fn fingerprints_slice(&self) -> Option<&[[u64; 2]]> {
        self.fingerprints
            .as_ref()
            .map(FingerprintsBacking::as_slice)
    }

    /// Returns the bound per-code byte-length slice when computed.
    #[inline]
    #[must_use]
    pub(crate) fn byte_lengths_slice(&self) -> Option<&[u32]> {
        self.byte_lengths.as_ref().map(ByteLengthsBacking::as_slice)
    }

    /// Exposes the underlying fingerprint slice pointer for zero-copy assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn fingerprints_ptr(&self) -> Option<*const [u64; 2]> {
        self.fingerprints.as_ref().map(|b| b.as_slice().as_ptr())
    }

    /// Exposes the underlying byte-length slice pointer for zero-copy assertions.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn byte_lengths_ptr(&self) -> Option<*const u32> {
        self.byte_lengths.as_ref().map(|b| b.as_slice().as_ptr())
    }
}

/// Borrows UTF-8 or Binary bytes from a non-null `Constant` dictionary scalar
/// without allocating a temporary `Vec<u8>`.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if `scalar` is null or uses an
/// unsupported dtype.
pub(super) fn with_constant_scalar_bytes<R>(
    scalar: &Scalar,
    f: impl FnOnce(&[u8]) -> R,
) -> DataFusionResult<R> {
    match scalar.dtype() {
        DType::Utf8(_) => {
            let s = scalar
                .as_utf8_opt()
                .and_then(|u| u.value())
                .ok_or_else(|| df_vortex_err(vortex_err!("expected non-null Utf8 scalar")))?;
            Ok(f(s.as_bytes()))
        }
        DType::Binary(_) => {
            let b = scalar
                .as_binary_opt()
                .and_then(|b| b.value())
                .ok_or_else(|| df_vortex_err(vortex_err!("expected non-null Binary scalar")))?;
            Ok(f(b.as_slice()))
        }
        other => Err(df_vortex_err(vortex_err!(
            "unsupported Constant dictionary value dtype {other}"
        ))),
    }
}

/// Borrows or decodes a [`FrontCodedEncodedSource`] for `values`.
///
/// # Errors
///
/// Returns a Vortex error if decoding `OnPair` or executing `VarBinView` fails.
pub(super) fn open_front_coded_source(
    values: &ArrayRef,
    ctx: &mut ExecutionCtx,
) -> VortexResult<FrontCodedEncodedSource> {
    if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, ctx) {
        return Ok(borrowed);
    }
    if let Some(decoded) = FrontCodedEncodedSource::try_decode_onpair(values, ctx)? {
        return Ok(decoded);
    }
    let vbv = values.clone().execute::<VarBinViewArray>(ctx)?;
    Ok(FrontCodedEncodedSource::VarBinView { vbv })
}

/// Advances front-coded entry `idx`, updating `rolling` (with pre-admitted
/// growth against `scratch_res`) when needed and returning the decoded entry
/// byte length.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `scratch_res` refuses
/// rolling buffer growth, or [`DataFusionError::External`] if prefix parsing
/// fails.
pub(super) fn step_front_coded_entry(
    idx: usize,
    encoded: &[u8],
    prev_len: usize,
    compute_fingerprints: bool,
    rolling: &mut Vec<u8>,
    scratch_res: &mut Option<FusedReservation>,
) -> DataFusionResult<usize> {
    if compute_fingerprints {
        let (shared, suffix) = if idx.is_multiple_of(FRONT_CODE_BLOCK_SIZE) {
            (0_usize, encoded)
        } else {
            parse_front_coded_prefix(encoded, idx, rolling.len()).map_err(df_vortex_err)?
        };
        let next_len = shared.checked_add(suffix.len()).ok_or_else(|| {
            df_vortex_err(vortex_err!("front-coded entry length overflows usize"))
        })?;
        grow_rolling_scratch(rolling, scratch_res, next_len)?;
        rolling.truncate(shared);
        rolling.extend_from_slice(suffix);
        Ok(rolling.len())
    } else if idx.is_multiple_of(FRONT_CODE_BLOCK_SIZE) {
        Ok(encoded.len())
    } else {
        let (shared, suffix) =
            parse_front_coded_prefix(encoded, idx, prev_len).map_err(df_vortex_err)?;
        Ok(shared.saturating_add(suffix.len()))
    }
}

/// Converts a Vortex `Mask` into `(Option<BitBuffer>, all_valid)`.
fn mask_to_bit_buffer(mask: &Mask, len: usize) -> (Option<BitBuffer>, bool) {
    match mask {
        Mask::AllTrue(_) => (None, true),
        Mask::AllFalse(_) => (Some(BitBuffer::new_unset(len)), false),
        Mask::Values(vals) => {
            if vals.true_count() == len {
                (None, true)
            } else {
                (Some(vals.bit_buffer().clone()), false)
            }
        }
    }
}

/// Reads `(start, end)` byte offsets for `idx` from a `PrimitiveArray`.
///
/// # Errors
///
/// Returns a Vortex error if `offsets` uses an unsupported integer type or if
/// an offset is negative or overflows `usize`.
pub(super) fn varbin_offset_pair(
    offsets: &PrimitiveArray,
    idx: usize,
) -> VortexResult<(usize, usize)> {
    let pair = match offsets.ptype() {
        PType::U32 => {
            let s = offsets.as_slice::<u32>();
            (s[idx] as usize, s[idx + 1] as usize)
        }
        PType::U64 => {
            let s = offsets.as_slice::<u64>();
            (
                usize::try_from(s[idx]).map_err(|_| vortex_err!("offset overflow"))?,
                usize::try_from(s[idx + 1]).map_err(|_| vortex_err!("offset overflow"))?,
            )
        }
        PType::I32 => {
            let s = offsets.as_slice::<i32>();
            (
                usize::try_from(s[idx]).map_err(|_| vortex_err!("negative offset"))?,
                usize::try_from(s[idx + 1]).map_err(|_| vortex_err!("negative offset"))?,
            )
        }
        PType::I64 => {
            let s = offsets.as_slice::<i64>();
            (
                usize::try_from(s[idx]).map_err(|_| vortex_err!("negative offset"))?,
                usize::try_from(s[idx + 1]).map_err(|_| vortex_err!("negative offset"))?,
            )
        }
        other => return Err(vortex_err!("unsupported VarBin offset type {other}")),
    };
    Ok(pair)
}

/// Prepared integer dictionary codes preserving `BitPacked`, `BitPackedV2`,
/// `FoR`, `RLE`, `Constant`, `Patches`, `Slice`, and ancestor validity.
pub(crate) enum PreparedDictCodes {
    /// Unsigned 8-bit codes.
    U8(PreparedPrimitive<u8>),
    /// Unsigned 16-bit codes.
    U16(PreparedPrimitive<u16>),
    /// Unsigned 32-bit codes.
    U32(PreparedPrimitive<u32>),
    /// Unsigned 64-bit codes.
    U64(PreparedPrimitive<u64>),
}

impl PreparedDictCodes {
    /// Prepares dictionary `codes` and `ancestors` once before tile loops.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if preparing the underlying codes or ancestor
    /// validity fails.
    pub(crate) fn try_open(
        codes: ArrayRef,
        ancestors: &[Validity],
        ctx: &mut ExecutionCtx,
    ) -> VortexResult<Option<Self>> {
        match codes.dtype() {
            DType::Primitive(PType::U8, _) => {
                Ok(PreparedPrimitive::<u8>::try_new(codes, ancestors, ctx)?.map(Self::U8))
            }
            DType::Primitive(PType::U16, _) => {
                Ok(PreparedPrimitive::<u16>::try_new(codes, ancestors, ctx)?.map(Self::U16))
            }
            DType::Primitive(PType::U32, _) => {
                Ok(PreparedPrimitive::<u32>::try_new(codes, ancestors, ctx)?.map(Self::U32))
            }
            DType::Primitive(PType::U64, _) => {
                Ok(PreparedPrimitive::<u64>::try_new(codes, ancestors, ctx)?.map(Self::U64))
            }
            _ => Ok(None),
        }
    }

    /// Returns the number of logical rows covered by these codes.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::U8(p) => p.len(),
            Self::U16(p) => p.len(),
            Self::U32(p) => p.len(),
            Self::U64(p) => p.len(),
        }
    }

    /// Decodes `rows` (`<= 1,024`) into `storage.codes_u32` and `storage.code_valid`
    /// with zero heap allocations.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `rows` is out of bounds, exceeds `TILE_ROWS`,
    /// or a `u64` code overflows `u32`.
    pub(super) fn decode_into_storage(
        &self,
        rows: Range<usize>,
        storage: &mut PreparedLaneStorage,
    ) -> VortexResult<(usize, TileValidityMode)> {
        let tile_len = rows.len();
        vortex_ensure!(
            tile_len <= TILE_ROWS,
            "tile length {tile_len} exceeds {TILE_ROWS}"
        );
        match self {
            Self::U8(p) => decode_u8_codes(
                p,
                rows,
                &mut storage.u8_scratch,
                &mut storage.codes_u32,
                &mut storage.code_valid,
            ),
            Self::U16(p) => decode_u16_codes(
                p,
                rows,
                &mut storage.u16_scratch,
                &mut storage.codes_u32,
                &mut storage.code_valid,
            ),
            Self::U32(p) => decode_u32_codes(
                p,
                rows,
                &mut storage.u32_scratch,
                &mut storage.codes_u32,
                &mut storage.code_valid,
            ),
            Self::U64(p) => decode_u64_codes(
                p,
                rows,
                &mut storage.u64_scratch,
                &mut storage.codes_u32,
                &mut storage.code_valid,
            ),
        }
    }
}

/// Compact representation of code validity prior to dict-values conjunction.
#[derive(Clone, Copy)]
pub(super) enum TileValidityMode {
    AllValid,
    AllNull,
    Mask,
}

impl TileValidityMode {
    /// Materializes a [`TileValidity`] view borrowing `storage_mask` when mixed.
    #[inline]
    pub(super) fn as_tile_validity(self, storage_mask: &[bool]) -> TileValidity<'_> {
        match self {
            Self::AllValid => TileValidity::AllValid,
            Self::AllNull => TileValidity::AllNull,
            Self::Mask => TileValidity::Mask(storage_mask),
        }
    }

    /// Returns whether row `idx` is valid under this mode and `storage_mask`.
    #[inline]
    pub(super) fn is_valid(self, storage_mask: &[bool], idx: usize) -> bool {
        match self {
            Self::AllValid => true,
            Self::AllNull => false,
            Self::Mask => storage_mask[idx],
        }
    }
}

/// Copies tile validity into `valid_out[..mask.len()]` when a per-row mask
/// is present and returns the resulting [`TileValidityMode`].
///
/// # Panics
///
/// Panics if `validity` is [`TileValidity::Mask`] with `mask.len() > TILE_ROWS`.
fn copy_validity(
    validity: TileValidity<'_>,
    valid_out: &mut [bool; TILE_ROWS],
) -> TileValidityMode {
    match validity {
        TileValidity::AllValid => TileValidityMode::AllValid,
        TileValidity::AllNull => TileValidityMode::AllNull,
        TileValidity::Mask(mask) => {
            valid_out[..mask.len()].copy_from_slice(mask);
            TileValidityMode::Mask
        }
    }
}

/// Decodes a `u8` code tile into `codes_out` and `valid_out`.
///
/// # Errors
///
/// Returns a Vortex error if `p.decode_tile` fails.
fn decode_u8_codes(
    p: &PreparedPrimitive<u8>,
    rows: Range<usize>,
    scratch: &mut PrimitiveTileScratch<u8>,
    codes_out: &mut [u32; TILE_ROWS],
    valid_out: &mut [bool; TILE_ROWS],
) -> VortexResult<(usize, TileValidityMode)> {
    let tile = p.decode_tile(rows, scratch)?;
    for (dst, &src) in codes_out[..tile.values.len()].iter_mut().zip(tile.values) {
        *dst = u32::from(src);
    }
    Ok((tile.values.len(), copy_validity(tile.validity, valid_out)))
}

/// Decodes a `u16` code tile into `codes_out` and `valid_out`.
///
/// # Errors
///
/// Returns a Vortex error if `p.decode_tile` fails.
fn decode_u16_codes(
    p: &PreparedPrimitive<u16>,
    rows: Range<usize>,
    scratch: &mut PrimitiveTileScratch<u16>,
    codes_out: &mut [u32; TILE_ROWS],
    valid_out: &mut [bool; TILE_ROWS],
) -> VortexResult<(usize, TileValidityMode)> {
    let tile = p.decode_tile(rows, scratch)?;
    for (dst, &src) in codes_out[..tile.values.len()].iter_mut().zip(tile.values) {
        *dst = u32::from(src);
    }
    Ok((tile.values.len(), copy_validity(tile.validity, valid_out)))
}

/// Decodes a `u32` code tile into `codes_out` and `valid_out`.
///
/// # Errors
///
/// Returns a Vortex error if `p.decode_tile` fails.
fn decode_u32_codes(
    p: &PreparedPrimitive<u32>,
    rows: Range<usize>,
    scratch: &mut PrimitiveTileScratch<u32>,
    codes_out: &mut [u32; TILE_ROWS],
    valid_out: &mut [bool; TILE_ROWS],
) -> VortexResult<(usize, TileValidityMode)> {
    let tile = p.decode_tile(rows, scratch)?;
    codes_out[..tile.values.len()].copy_from_slice(tile.values);
    Ok((tile.values.len(), copy_validity(tile.validity, valid_out)))
}

/// Decodes a `u64` code tile into `codes_out` and `valid_out`.
///
/// # Errors
///
/// Returns a Vortex error if `p.decode_tile` fails or any valid code exceeds
/// `u32::MAX`.
fn decode_u64_codes(
    p: &PreparedPrimitive<u64>,
    rows: Range<usize>,
    scratch: &mut PrimitiveTileScratch<u64>,
    codes_out: &mut [u32; TILE_ROWS],
    valid_out: &mut [bool; TILE_ROWS],
) -> VortexResult<(usize, TileValidityMode)> {
    let tile = p.decode_tile(rows, scratch)?;
    let mode = copy_validity(tile.validity, valid_out);
    for (idx, (dst, &src)) in codes_out[..tile.values.len()]
        .iter_mut()
        .zip(tile.values)
        .enumerate()
    {
        let row_valid = match mode {
            TileValidityMode::AllValid => true,
            TileValidityMode::AllNull => false,
            TileValidityMode::Mask => valid_out[idx],
        };
        if row_valid {
            *dst = u32::try_from(src).map_err(|_| vortex_err!("dict code {src} exceeds u32"))?;
        } else {
            *dst = 0;
        }
    }
    Ok((tile.values.len(), mode))
}

/// Prepared 1,024-row dictionary column lane decoupling codes, validity,
/// fingerprints, and lengths from output text materialization.
pub(crate) struct PreparedDictLane {
    codes: PreparedDictCodes,
    binding: PreparedDictBinding,
}

impl PreparedDictLane {
    /// Opens a `Dict` (or `Slice(Dict)`) array with `ancestors` validity once
    /// before tile loops.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if code preparation, slicing, memory
    /// admission, cancellation, or dictionary binding fails.
    pub(crate) fn try_open(
        array: &ArrayRef,
        ancestors: &[Validity],
        opts: PreparedDictOptions<'_>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<Self>> {
        poll_cancel(opts.cancel, "prepared dictionary lane")?;
        let mut cur = array.clone();
        let mut slice_bounds: Option<Range<usize>> = None;
        loop {
            cur = crate::oracle::vortex_engine::vector::unwrap_shared(cur);
            if let Some(sliced) = cur.as_opt::<Slice>() {
                let r = sliced.slice_range().clone();
                slice_bounds = Some(match slice_bounds {
                    None => r,
                    Some(outer) => (r.start + outer.start)..(r.start + outer.end),
                });
                cur = sliced.child().clone();
                continue;
            }
            break;
        }
        let Some(dict) = cur.as_opt::<Dict>() else {
            return Ok(None);
        };
        let codes_unwrapped =
            crate::oracle::vortex_engine::vector::unwrap_shared(dict.codes().clone());
        let codes_raw = match slice_bounds {
            Some(range) => codes_unwrapped.slice(range).map_err(df_vortex_err)?,
            None => codes_unwrapped,
        };
        let Some(codes) =
            PreparedDictCodes::try_open(codes_raw, ancestors, ctx).map_err(df_vortex_err)?
        else {
            return Ok(None);
        };
        let values_unwrapped =
            crate::oracle::vortex_engine::vector::unwrap_shared(dict.values().clone());
        let binding = PreparedDictBinding::from_values_array(&values_unwrapped, opts, ctx)?;
        Ok(Some(Self { codes, binding }))
    }

    /// Returns the number of logical rows in this dictionary lane.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.codes.len()
    }

    /// Returns the prepared [`PreparedDictBinding`] for this lane.
    #[inline]
    #[must_use]
    pub(crate) const fn binding(&self) -> &PreparedDictBinding {
        &self.binding
    }

    /// Decodes `rows` (`<= 1,024`) into `storage` and conjoins ancestor, code,
    /// and dictionary-value validity with zero heap allocations.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `rows` is out of bounds, exceeds `TILE_ROWS`,
    /// or decoding the underlying dictionary codes fails.
    fn decode_conjoined_mode(
        &self,
        rows: Range<usize>,
        storage: &mut PreparedLaneStorage,
    ) -> VortexResult<(usize, TileValidityMode)> {
        let (tile_len, mode) = self.codes.decode_into_storage(rows, storage)?;
        if tile_len == 0 || matches!(mode, TileValidityMode::AllNull) {
            return Ok((
                tile_len,
                if tile_len == 0 {
                    TileValidityMode::AllValid
                } else {
                    TileValidityMode::AllNull
                },
            ));
        }
        if self.binding.all_valid {
            return Ok((tile_len, mode));
        }
        let mut all_valid = true;
        let mut any_valid = false;
        for i in 0..tile_len {
            let code_ok = mode.is_valid(storage.code_valid.as_ref(), i);
            let ok = code_ok && self.binding.is_valid(storage.codes_u32[i]);
            storage.code_valid[i] = ok;
            all_valid &= ok;
            any_valid |= ok;
        }
        let out_mode = if all_valid {
            TileValidityMode::AllValid
        } else if !any_valid {
            TileValidityMode::AllNull
        } else {
            TileValidityMode::Mask
        };
        Ok((tile_len, out_mode))
    }

    /// Decodes a 1,024-row tile of dictionary codes + conjoined validity with
    /// zero heap allocations.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `rows` is out of bounds or exceeds 1,024 rows.
    pub(crate) fn decode_codes_tile<'a>(
        &self,
        rows: Range<usize>,
        storage: &'a mut PreparedLaneStorage,
    ) -> VortexResult<PreparedDictCodeTile<'a>> {
        let (tile_len, mode) = self.decode_conjoined_mode(rows, storage)?;
        Ok(PreparedDictCodeTile {
            codes: &storage.codes_u32[..tile_len],
            validity: mode.as_tile_validity(&storage.code_valid[..tile_len]),
        })
    }

    /// Decodes a 1,024-row tile of SipHash-2-4-128 fingerprints with zero heap
    /// allocations and zero output text decoding.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if fingerprints were not bound, `rows` is
    /// invalid, or a decoded code is out of bounds.
    pub(crate) fn decode_fingerprint_tile<'a>(
        &self,
        rows: Range<usize>,
        storage: &'a mut PreparedLaneStorage,
    ) -> VortexResult<PreparedFingerprintTile<'a>> {
        let fps_table = self
            .binding
            .fingerprints
            .as_ref()
            .map(FingerprintsBacking::as_slice)
            .ok_or_else(|| vortex_err!("dictionary fingerprints were not bound"))?;
        let (tile_len, mode) = self.decode_conjoined_mode(rows, storage)?;
        for i in 0..tile_len {
            if mode.is_valid(storage.code_valid.as_ref(), i) {
                let code = storage.codes_u32[i] as usize;
                storage.fingerprints[i] = *fps_table
                    .get(code)
                    .ok_or_else(|| vortex_err!("dictionary code {code} out of bounds"))?;
            } else {
                storage.fingerprints[i] = [0_u64, 0_u64];
            }
        }
        Ok(PreparedFingerprintTile {
            fingerprints: &storage.fingerprints[..tile_len],
            validity: mode.as_tile_validity(&storage.code_valid[..tile_len]),
        })
    }

    /// Decodes a Q27 1,024-row tile producing selected dictionary codes and
    /// exact byte lengths with zero heap allocations and zero text rendering.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if byte lengths were not bound, `rows` is invalid,
    /// or a decoded code is out of bounds.
    pub(crate) fn decode_q27_tile<'a>(
        &self,
        rows: Range<usize>,
        filter_non_empty: bool,
        storage: &'a mut PreparedLaneStorage,
    ) -> VortexResult<PreparedQ27Tile<'a>> {
        let len_table = self
            .binding
            .byte_lengths
            .as_ref()
            .map(ByteLengthsBacking::as_slice)
            .ok_or_else(|| vortex_err!("dictionary byte lengths were not bound"))?;
        let (tile_len, mode) = self.decode_conjoined_mode(rows, storage)?;
        let mut sel = 0_usize;
        for i in 0..tile_len {
            if !mode.is_valid(storage.code_valid.as_ref(), i) {
                continue;
            }
            let code = storage.codes_u32[i];
            let byte_len = *len_table
                .get(code as usize)
                .ok_or_else(|| vortex_err!("dictionary code {code} out of bounds"))?;
            if filter_non_empty && byte_len == 0 {
                continue;
            }
            storage.selected_rows[sel] = u32::try_from(i).unwrap_or(u32::MAX);
            storage.selected_codes[sel] = code;
            storage.lengths[sel] = byte_len;
            sel += 1;
        }
        Ok(PreparedQ27Tile {
            selected_rows: &storage.selected_rows[..sel],
            selected_codes: &storage.selected_codes[..sel],
            selected_lengths: &storage.lengths[..sel],
            tile_rows: tile_len,
        })
    }
}

/// Unpacked flat-dictionary `(offsets, bytes, mask, empty_code)` buffers.
type FlatDictParts = (Vec<u32>, Vec<u8>, Mask, Option<u32>);

/// Extracts `(offsets, bytes, mask, empty_code)` from an unsliced `VarBinView`,
/// returning `Ok(None)` if payload bytes exceed `u32::MAX`.
fn build_flat_parts_from_vbv(
    vbv: &vortex::array::ArrayView<'_, vortex::array::arrays::VarBinView>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<FlatDictParts>> {
    let len = vbv.len();
    let mask = vbv
        .validity()
        .map_err(df_vortex_err)?
        .execute_mask(len, ctx)
        .map_err(df_vortex_err)?;
    let all_valid = mask.all_true();
    let mut total_bytes = 0_usize;
    for (i, view) in vbv.views().iter().enumerate() {
        if all_valid || mask.value(i) {
            total_bytes = total_bytes.saturating_add(view.len() as usize);
        }
    }
    if u32::try_from(total_bytes).is_err() {
        return Ok(None);
    }
    let mut offsets = Vec::with_capacity(len.saturating_add(1));
    offsets.push(0_u32);
    let mut bytes = Vec::with_capacity(total_bytes);
    let mut empty_code = None;
    for i in 0..len {
        if !all_valid && !mask.value(i) {
            offsets.push(u32::try_from(bytes.len()).unwrap_or(u32::MAX));
            continue;
        }
        let slice = vbv.bytes_at(i);
        if slice.is_empty() && empty_code.is_none() {
            empty_code = u32::try_from(i).ok();
        }
        bytes.extend_from_slice(slice.as_slice());
        let Ok(end) = u32::try_from(bytes.len()) else {
            return Ok(None);
        };
        offsets.push(end);
    }
    Ok(Some((offsets, bytes, mask, empty_code)))
}

/// Extracts `(offsets, bytes, mask, empty_code)` from an unsliced `VarBin`,
/// returning `Ok(None)` if payload bytes exceed `u32::MAX`.
fn build_flat_parts_from_vb(
    vb: &vortex::array::ArrayView<'_, vortex::array::arrays::VarBin>,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<FlatDictParts>> {
    let len = vb.len();
    let mask = vb
        .validity()
        .map_err(df_vortex_err)?
        .execute_mask(len, ctx)
        .map_err(df_vortex_err)?;
    let all_valid = mask.all_true();
    let src_offsets = vb
        .offsets()
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(df_vortex_err)?;
    let src_bytes = vb.bytes();
    let mut total_bytes = 0_usize;
    for i in 0..len {
        if all_valid || mask.value(i) {
            let (s, e) = varbin_offset_pair(&src_offsets, i).map_err(df_vortex_err)?;
            total_bytes = total_bytes.saturating_add(e.saturating_sub(s));
        }
    }
    if u32::try_from(total_bytes).is_err() {
        return Ok(None);
    }
    let mut offsets = Vec::with_capacity(len.saturating_add(1));
    offsets.push(0_u32);
    let mut bytes = Vec::with_capacity(total_bytes);
    let mut empty_code = None;
    for i in 0..len {
        if !all_valid && !mask.value(i) {
            offsets.push(u32::try_from(bytes.len()).unwrap_or(u32::MAX));
            continue;
        }
        let (s, e) = varbin_offset_pair(&src_offsets, i).map_err(df_vortex_err)?;
        let slice = src_bytes
            .get(s..e)
            .ok_or_else(|| df_vortex_err(vortex_err!("VarBin offsets {s}..{e} out of bounds")))?;
        if slice.is_empty() && empty_code.is_none() {
            empty_code = u32::try_from(i).ok();
        }
        bytes.extend_from_slice(slice);
        let Ok(end) = u32::try_from(bytes.len()) else {
            return Ok(None);
        };
        offsets.push(end);
    }
    Ok(Some((offsets, bytes, mask, empty_code)))
}

/// Builds a [`FlatDict`] (and optional validity bitmask) from an unsliced
/// `VarBin` or `VarBinView` dictionary values array for single-owner
/// [`ImmutableFileCache`] admission, returning `Ok(None)` when unsupported or
/// exceeding `u32` offsets.
fn build_flat_dict_parts_for_cache(
    values: &ArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(FlatDict, Option<BitBuffer>, usize)>> {
    let is_binary = matches!(values.dtype(), DType::Binary(_));
    let parts = if let Some(vbv) = values.as_opt::<VarBinView>() {
        build_flat_parts_from_vbv(&vbv, ctx)?
    } else if let Some(vb) = values.as_opt::<VarBin>() {
        build_flat_parts_from_vb(&vb, ctx)?
    } else {
        None
    };
    let Some((offsets_vec, bytes, mask, empty_code)) = parts else {
        return Ok(None);
    };
    let flat = FlatDict {
        offsets: vortex::buffer::Buffer::<u32>::from(offsets_vec),
        bytes,
        is_sorted: false,
        empty_code,
        is_binary,
    };
    let (validity, est_bytes) = if mask.all_true() {
        (None, flat.retained_bytes())
    } else {
        let nfd = NullableFlatDict {
            flat: flat.clone(),
            validity: Some(mask.to_bit_buffer()),
        };
        let b = nfd.retained_bytes();
        (nfd.validity, b)
    };
    Ok(Some((flat, validity, est_bytes)))
}

/// Resolves `values_unwrapped` ahead of `OnPair` decompression and builds both
/// the `ArrayRef` passed to [`PreparedDictLane`] and its deferred [`TextPart`].
fn resolve_lane_values_and_part(
    values_unwrapped: &ArrayRef,
    cancel: &CancellationToken,
    session: &VortexSession,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<(ArrayRef, TextPart, bool)> {
    if let Some(entry) = try_resolve_front_coded_fingerprints(values_unwrapped, ctx)? {
        return Ok((values_unwrapped.clone(), TextPart::FrontCoded(entry), true));
    }
    if let Some(retained) = extract_retained_flat_dict_any(values_unwrapped) {
        return Ok((
            values_unwrapped.clone(),
            TextPart::FlatDict(retained),
            false,
        ));
    }
    if values_unwrapped.as_opt::<OnPair>().is_some() {
        if let Some(onpair_cache) = session_decoded_onpair_cache(ctx.session()) {
            let cached = onpair_cache.get_or_decode_varbinview_with_context(
                values_unwrapped,
                ctx,
                None,
                Some(cancel),
            )?;
            if let Some(retained) = cached.retained_flat_dict() {
                let arr = varbin_array_from_retained_flat_dict(
                    retained.clone(),
                    values_unwrapped.dtype().clone(),
                );
                return Ok((arr, TextPart::FlatDict(retained.clone()), false));
            }
            let arr = cached.array().clone();
            return Ok((
                arr.clone().into_array(),
                TextPart::DirectVarBinView(arr),
                false,
            ));
        }
        let vbv = values_unwrapped
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(df_vortex_err)?;
        return Ok((
            vbv.clone().into_array(),
            TextPart::DirectVarBinView(vbv),
            false,
        ));
    }
    let part = if let Some(vbv) = values_unwrapped.as_opt::<VarBinView>() {
        TextPart::DirectVarBinView(vbv.into_owned())
    } else {
        TextPart::LazyVortexDict {
            values: values_unwrapped.clone(),
            session: session.clone(),
        }
    };
    Ok((values_unwrapped.clone(), part, false))
}

/// Opens a Vortex dictionary column via [`PreparedDictLane`] and produces its
/// deferred [`TextPart`], resolving retained cache entries ahead of any
/// `OnPair` decompression.
///
/// # Errors
///
/// Returns [`DataFusionError`] if dictionary decoding, fingerprint resolution,
/// or memory admission fails.
pub(crate) fn open_prepared_dict_lane_and_part(
    field_arr: &ArrayRef,
    ancestors: &[Validity],
    fp_keys: FingerprintKeys,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
    session: &VortexSession,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<(PreparedDictLane, TextPart, bool)>> {
    let mut cur = field_arr.clone();
    let mut sliced_ranges = Vec::new();
    loop {
        cur = crate::oracle::vortex_engine::vector::unwrap_shared(cur);
        if let Some(sliced) = cur.as_opt::<Slice>() {
            sliced_ranges.push(sliced.slice_range().clone());
            cur = sliced.child().clone();
            continue;
        }
        break;
    }
    let Some(dict) = cur.as_opt::<Dict>() else {
        return Ok(None);
    };
    let codes_unwrapped = crate::oracle::vortex_engine::vector::unwrap_shared(dict.codes().clone());
    let values_unwrapped =
        crate::oracle::vortex_engine::vector::unwrap_shared(dict.values().clone());
    let (lane_values, text_part, is_front_coded) =
        resolve_lane_values_and_part(&values_unwrapped, cancel, session, ctx)?;
    let mut dict_for_lane =
        vortex::array::arrays::DictArray::try_new(codes_unwrapped.clone(), lane_values.clone())
            .map_err(df_vortex_err)?
            .into_array();
    for range in sliced_ranges.iter().cloned().rev() {
        dict_for_lane = dict_for_lane.slice(range).map_err(df_vortex_err)?;
    }

    let opts = PreparedDictOptions::new(fp_keys, true, false, is_front_coded)
        .with_pool(pool)
        .with_cancel(cancel);
    let lane = match PreparedDictLane::try_open(&dict_for_lane, ancestors, opts, ctx)? {
        Some(lane) => lane,
        None if codes_unwrapped.dtype().is_unsigned_int() => {
            let prim_codes = codes_unwrapped
                .execute::<PrimitiveArray>(ctx)
                .map_err(df_vortex_err)?
                .into_array();
            let mut rebuilt = vortex::array::arrays::DictArray::try_new(prim_codes, lane_values)
                .map_err(df_vortex_err)?
                .into_array();
            for range in sliced_ranges.into_iter().rev() {
                rebuilt = rebuilt.slice(range).map_err(df_vortex_err)?;
            }
            let Some(lane) = PreparedDictLane::try_open(&rebuilt, ancestors, opts, ctx)? else {
                return Ok(None);
            };
            lane
        }
        None => return Ok(None),
    };
    Ok(Some((lane, text_part, is_front_coded)))
}

#[cfg(test)]
mod a1_a2_tests {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use tokio_util::sync::CancellationToken;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray};
    use vortex::dtype::{DType, Nullability};
    use vortex::layout::arrays::shared::Shared;
    use wyrd_spec::DataTenantId;

    use super::*;
    use crate::oracle::vortex_scan::{ObjectIdentity, oracle_vortex_session};
    use crate::storage::file_cache::{
        CacheOutcome, FlatDict, FlatDictKey, ImmutableFileCache, flat_dict_fp128_builds,
    };

    fn make_test_flat_dict(entries: &[&str]) -> FlatDict {
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0_u32);
        for s in entries {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(u32::try_from(bytes.len()).expect("u32 offset"));
        }
        FlatDict {
            offsets: vortex::buffer::Buffer::from(offsets),
            bytes,
            is_sorted: false,
            empty_code: None,
            is_binary: false,
        }
    }

    #[test]
    fn prepared_dict_reuses_retained_flat_dict_slices_and_fp128_once() {
        let session = oracle_vortex_session();
        let mut ctx = session.create_execution_ctx();
        let file_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let flat = make_test_flat_dict(&["alpha", "beta", "gamma", "delta", "epsilon"]);
        let CacheOutcome::Cached(entry) = file_cache
            .get_or_insert_flat_dict(
                FlatDictKey {
                    tenant_id: DataTenantId::new_v7(),
                    object: ObjectIdentity::from_path("tenant/a1_test.vortex", None),
                    col_id: 7,
                    dict_slice_id: 0,
                },
                flat.retained_bytes(),
                || Ok::<_, ()>(flat),
            )
            .expect("admit")
        else {
            panic!("expected cached flat dict");
        };
        let parent = varbin_array_from_retained_flat_dict(
            RetainedFlatDict::Cached(Arc::clone(&entry)),
            DType::Utf8(Nullability::NonNullable),
        );
        let wrapped_parent = Shared::new(parent.clone()).into_array();
        let builds_before = flat_dict_fp128_builds();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
        let opts = PreparedDictOptions::new(FingerprintKeys::process(), true, false, false)
            .with_pool(&pool);

        let b1 = PreparedDictBinding::from_values_array(
            &parent.slice(1..4).expect("s1"),
            opts,
            &mut ctx,
        )
        .expect("b1");
        let b2 = PreparedDictBinding::from_values_array(
            &Shared::new(wrapped_parent.slice(2..5).expect("s2")).into_array(),
            opts,
            &mut ctx,
        )
        .expect("b2");
        assert_eq!(flat_dict_fp128_builds() - builds_before, 1);
        assert_eq!(b1.fingerprint(1), b2.fingerprint(0));
        assert_eq!(
            b1.fingerprint(1),
            Some(entry.entry_fp128(None).expect("fp")[2])
        );

        let codes = PrimitiveArray::from_iter([1_u32, 2, 3, 4]).into_array();
        let dict = DictArray::try_new(codes, wrapped_parent)
            .expect("dict")
            .into_array();
        let sliced_dict = Shared::new(dict.slice(1..3).expect("sd")).into_array();
        let cancel = CancellationToken::new();
        let (lane, part, is_fc) = open_prepared_dict_lane_and_part(
            &sliced_dict,
            &[],
            FingerprintKeys::process(),
            &pool,
            &cancel,
            &session,
            &mut ctx,
        )
        .expect("open")
        .expect("some lane");
        assert!(!is_fc);
        assert!(matches!(part, TextPart::FlatDict(_)));
        assert_eq!(lane.binding().fingerprint(2), b2.fingerprint(0));
    }

    #[test]
    fn prepared_dict_fp128_slot_retries_cleanly_after_cancelled_build() {
        let cache = ImmutableFileCache::new(64 << 20, None);
        let flat = make_test_flat_dict(&["k0", "k1", "k2"]);
        let CacheOutcome::Cached(entry) = cache
            .get_or_insert_flat_dict(
                FlatDictKey {
                    tenant_id: DataTenantId::new_v7(),
                    object: ObjectIdentity::from_path("tenant/a1_retry.vortex", None),
                    col_id: 9,
                    dict_slice_id: 0,
                },
                flat.retained_bytes(),
                || Ok::<_, ()>(flat),
            )
            .expect("admit")
        else {
            panic!("expected cached");
        };
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let builds_before = flat_dict_fp128_builds();
        assert!(entry.entry_fp128(Some(&cancelled)).is_err());
        let ok_table = entry
            .entry_fp128(None)
            .expect("retry after cancel succeeds");
        assert_eq!(ok_table.len(), 3);
        assert_eq!(flat_dict_fp128_builds() - builds_before, 1);
    }
}
