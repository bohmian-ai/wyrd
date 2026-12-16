/// Test-only counter recording how many times demand-specific front-coded
/// length and emptiness decoding ran without expanding a full [`FlatDict`].
#[cfg(test)]
static FRONT_CODED_LENGTHS_DECODE_CALLS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Memory-governance owner backing a shared [`ChargedByteLengths`] array until
/// its final borrower drops.
#[derive(Debug)]
enum ByteLengthsCharge {
    /// No governed pool attached (for example, uncharged unit-test fixtures).
    Uncharged,
    /// Query-execution [`MemoryReservation`] charged to the producing attempt's
    /// memory pool until the final borrower drops or ownership transfers to
    /// resident metadata.
    Query {
        /// Retained query-pool reservation released on drop or drained during
        /// atomic resident handoff.
        reservation: MemoryReservation,
    },
    /// Process-wide [`MetadataReservation`] charged to
    /// [`OracleMetadataResources`] when promoted into a resident store,
    /// surviving cache eviction until the final borrower drops.
    Resident {
        /// Retained metadata-ledger reservation released when this owner drops.
        _reservation: MetadataReservation,
    },
}

/// Single shared allocation owner pairing an immutable per-code `u32`
/// byte-length slice with its independent memory reservation.
///
/// Shared across [`CachedFrontCodedFingerprintsEntry`],
/// [`ResidentFrontCodedFingerprints`], and [`CachedFrontCodedLengths`] via
/// `Arc<ChargedByteLengths>` so the length allocation is charged once and
/// released strictly when the final borrower drops—even if the producing entry
/// drops or is evicted earlier.
#[derive(Debug)]
pub(crate) struct ChargedByteLengths {
    /// Immutable per-code byte lengths (`0` for NULL entries).
    lengths: Arc<[u32]>,
    /// Independent memory reservation governing [`Self::lengths`],
    /// atomically transferable from query-pool to resident-metadata ownership
    /// on successful cross-query admission without double-charging.
    charge: std::sync::Mutex<ByteLengthsCharge>,
}

impl ChargedByteLengths {
    /// Converts `lengths` into an `Arc<ChargedByteLengths>`, pre-admitting the
    /// transient `Vec<u32> -> Arc<[u32]>` conversion overlap against
    /// `reservation`, shrinking back to retained bytes, and retaining
    /// `reservation` inside the returned owner.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if reserving the transient copy peak exceeds the
    /// bound query execution memory pool.
    fn from_vec_with_peak(
        lengths: Vec<u32>,
        mut reservation: Option<MemoryReservation>,
    ) -> VortexResult<Arc<Self>> {
        let arc = into_arc_u32_with_peak(lengths, &mut reservation)?;
        let charge = reservation.map_or(ByteLengthsCharge::Uncharged, |res| {
            ByteLengthsCharge::Query { reservation: res }
        });
        Ok(Arc::new(Self {
            lengths: arc,
            charge: std::sync::Mutex::new(charge),
        }))
    }

    /// Returns `true` when this shared owner is already governed by a resident
    /// [`MetadataReservation`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_resident(&self) -> bool {
        matches!(
            *self
                .charge
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ByteLengthsCharge::Resident { .. }
        )
    }

    /// Reserves `bytes` on `resources`, invoking `evict_one_lru` until
    /// reservation succeeds or no evictable entry remains.
    fn reserve_metadata_with_eviction(
        resources: &OracleMetadataResources,
        bytes: usize,
        evict_one_lru: &mut dyn FnMut() -> bool,
    ) -> Option<MetadataReservation> {
        loop {
            if let Ok(res) = resources.try_reserve_metadata(bytes) {
                return Some(res);
            }
            if !evict_one_lru() {
                return None;
            }
        }
    }

    /// Atomically promotes governance of this shared allocation to resident
    /// ownership under `resources` without ever holding a transient `2x`
    /// reservation on the same governor or process ledger.
    ///
    /// When currently governed by a query [`MemoryReservation`] on the same
    /// governor as `resources`, performs an atomic in-place ledger handoff
    /// requiring zero additional headroom and producing zero peak spike. When
    /// governed by an independent external `MemoryPool` (or uncharged),
    /// reserves `byte_lengths_bytes` on `resources` (evicting via
    /// `evict_one_lru` under pressure) and releases the prior query reservation
    /// strictly after installing resident ownership. On refusal, leaves
    /// existing query ownership untouched and returns `false`.
    fn try_promote_to_resident(
        &self,
        resources: &OracleMetadataResources,
        byte_lengths_bytes: usize,
        evict_one_lru: &mut dyn FnMut() -> bool,
    ) -> bool {
        let mut guard = self
            .charge
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = match &mut *guard {
            ByteLengthsCharge::Resident { .. } => return true,
            ByteLengthsCharge::Uncharged => {
                if byte_lengths_bytes == 0 {
                    return true;
                }
                let Some(meta_res) = Self::reserve_metadata_with_eviction(
                    resources,
                    byte_lengths_bytes,
                    evict_one_lru,
                ) else {
                    return false;
                };
                std::mem::replace(
                    &mut *guard,
                    ByteLengthsCharge::Resident {
                        _reservation: meta_res,
                    },
                )
            }
            ByteLengthsCharge::Query { reservation } => {
                if byte_lengths_bytes == 0 {
                    std::mem::replace(&mut *guard, ByteLengthsCharge::Uncharged)
                } else {
                    let meta_res = loop {
                        match resources.try_transfer_query_reservation_to_metadata(reservation) {
                            Ok(Some(res)) => break Some(res),
                            Ok(None) => {
                                break Self::reserve_metadata_with_eviction(
                                    resources,
                                    byte_lengths_bytes,
                                    evict_one_lru,
                                );
                            }
                            Err(crate::resources::BifrostResourceError::Occupied { .. }) => {
                                if !evict_one_lru() {
                                    break None;
                                }
                            }
                            Err(_) => break None,
                        }
                    };
                    let Some(meta_res) = meta_res else {
                        return false;
                    };
                    std::mem::replace(
                        &mut *guard,
                        ByteLengthsCharge::Resident {
                            _reservation: meta_res,
                        },
                    )
                }
            }
        };
        drop(guard);
        drop(previous);
        true
    }

    /// Wraps an uncharged `Arc<[u32]>` for unit tests without a memory pool.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn uncharged(lengths: Arc<[u32]>) -> Arc<Self> {
        Arc::new(Self {
            lengths,
            charge: std::sync::Mutex::new(ByteLengthsCharge::Uncharged),
        })
    }

    /// Returns the number of dictionary codes covered by this length table.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.lengths.len()
    }

    /// Returns the underlying shared `Arc<[u32]>` slice.
    #[inline]
    #[must_use]
    pub(crate) fn as_arc(&self) -> &Arc<[u32]> {
        &self.lengths
    }

    /// Returns the underlying immutable `u32` byte-length slice.
    #[inline]
    #[must_use]
    pub(crate) fn as_slice(&self) -> &[u32] {
        &self.lengths
    }

    /// Returns the byte length at `code`, or `None` if out of bounds.
    #[inline]
    #[must_use]
    pub(crate) fn get(&self, code: usize) -> Option<&u32> {
        self.lengths.get(code)
    }
}

/// Compact demand-specific length and emptiness metadata decoded directly from
/// a front-coded UTF-8/binary dictionary without reconstructing full string
/// payloads (`FlatDict`).
///
/// Byte lengths are computed in a single `O(N)` pass via `prefix_len + suffix_len`,
/// emptiness is detected from `byte_len == 0` on valid entries, and UTF-8
/// character lengths reuse `byte_lengths` zero-copy when every valid entry is
/// ASCII.
pub(crate) struct CachedFrontCodedLengths {
    /// Shared charged byte-length owner (`0` for NULL entries) retaining its
    /// own independent memory reservation until the last borrower drops.
    byte_lengths: Arc<ChargedByteLengths>,
    /// Exact UTF-8 character lengths when at least one valid entry contains
    /// non-ASCII bytes; `None` when every valid entry is pure ASCII (in which
    /// case `char_len[i] == byte_lengths[i]`).
    char_lengths: Option<Arc<[u32]>>,
    /// Exact validity mask when the front-coded dictionary contains NULLs;
    /// `None` when every entry is valid.
    validity: Option<vortex::mask::Mask>,
    /// Dictionary code of the first valid empty string (`""`), if any.
    empty_code: Option<u32>,
    /// Total number of valid empty-string entries in the dictionary.
    empty_count: u32,
    /// Lazily materialized `PrimitiveArray` of `u64` byte lengths (one per
    /// dictionary entry), retaining its own query memory-pool reservation via
    /// [`ReservedLengthBufferOwner`].
    byte_lengths_u64: std::sync::OnceLock<vortex::array::ArrayRef>,
    /// Lazily materialized `PrimitiveArray` of `u64` UTF-8 character lengths
    /// when [`Self::char_lengths`] is `Some`; pure-ASCII dictionaries share
    /// [`Self::byte_lengths_u64`] zero-copy.
    char_lengths_u64: std::sync::OnceLock<vortex::array::ArrayRef>,
    /// Serializes cold-path fallible initialization of
    /// [`Self::byte_lengths_u64`] and [`Self::char_lengths_u64`] so concurrent
    /// readers never duplicate query-pool reservations on a tight pool.
    u64_init_lock: std::sync::Mutex<()>,
    /// Query execution memory reservation covering this struct, optional
    /// `char_lengths`, optional `validity`, and the compact `VarBinView` views
    /// buffer retained alongside this entry (`byte_lengths` carries its own
    /// independent reservation inside [`ChargedByteLengths`]).
    _reservation: Option<MemoryReservation>,
}

impl CachedFrontCodedLengths {
    /// Returns the number of entries in this dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.byte_lengths.len()
    }

    /// Returns the shared per-entry byte length slice (`0` for NULLs).
    #[inline]
    #[must_use]
    pub(crate) fn byte_lengths(&self) -> &Arc<[u32]> {
        self.byte_lengths.as_arc()
    }

    /// Returns the shared charged byte-length owner (`0` for NULLs) retaining
    /// its independent memory reservation.
    #[inline]
    #[must_use]
    pub(crate) fn charged_byte_lengths(&self) -> &Arc<ChargedByteLengths> {
        &self.byte_lengths
    }

    /// Returns the shared per-entry UTF-8 character length slice (`0` for NULLs),
    /// reusing [`Self::byte_lengths`] zero-copy when the dictionary is pure ASCII.
    #[inline]
    #[must_use]
    pub(crate) fn char_lengths(&self) -> &Arc<[u32]> {
        self.char_lengths
            .as_ref()
            .unwrap_or_else(|| self.byte_lengths.as_arc())
    }

    /// Returns the dictionary validity mask when NULL entries exist, or `None`
    /// when all entries are valid.
    #[inline]
    #[must_use]
    pub(crate) fn validity(&self) -> Option<&vortex::mask::Mask> {
        self.validity.as_ref()
    }

    /// Returns the code of the first valid empty string (`""`), if any.
    #[inline]
    #[must_use]
    pub(crate) fn empty_code(&self) -> Option<u32> {
        self.empty_code
    }

    /// Returns the count of valid empty-string entries in this dictionary.
    #[inline]
    #[must_use]
    pub(crate) fn empty_count(&self) -> u32 {
        self.empty_count
    }

    /// Returns `true` when every valid entry is pure ASCII and character
    /// lengths share [`Self::byte_lengths`] zero-copy.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn is_ascii(&self) -> bool {
        self.char_lengths.is_none()
    }

    /// Returns a cached `PrimitiveArray` of `u64` dictionary lengths for `kind`
    /// matching `values_nullable`, materializing and pre-admitting it once per
    /// dictionary on first demand.
    ///
    /// Pure-ASCII dictionaries share the byte-length `u64` buffer zero-copy for
    /// character lengths. Subsequent segments reuse the cached `PrimitiveArray`
    /// in `O(1)` without allocating or gathering per row.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory-pool admission for the `u64`
    /// dictionary-length buffer fails.
    fn get_or_build_u64_values(
        &self,
        kind: DictLengthKind,
        values_nullable: bool,
        attempt: Option<&VortexAttemptContext>,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray};
        use vortex::array::dtype::Nullability;
        use vortex::array::validity::Validity;

        let (slot, src_u32) = match kind {
            DictLengthKind::Byte => (&self.byte_lengths_u64, self.byte_lengths.as_slice()),
            DictLengthKind::Char => {
                if let Some(ref chars) = self.char_lengths {
                    (&self.char_lengths_u64, chars.as_ref())
                } else {
                    (&self.byte_lengths_u64, self.byte_lengths.as_slice())
                }
            }
        };
        let reuse_cached = |cached: &vortex::array::ArrayRef| -> Option<vortex::array::ArrayRef> {
            if cached.dtype().is_nullable() == values_nullable {
                return Some(cached.clone());
            }
            if self.validity.is_none()
                && let Some(prim) = cached.as_opt::<Primitive>()
            {
                let validity = if values_nullable {
                    Validity::AllValid
                } else {
                    Validity::NonNullable
                };
                return Some(PrimitiveArray::new(prim.to_buffer::<u64>(), validity).into_array());
            }
            None
        };
        if let Some(cached) = slot.get()
            && let Some(reused) = reuse_cached(cached)
        {
            return Ok(reused);
        }

        let _init_guard = self
            .u64_init_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = slot.get()
            && let Some(reused) = reuse_cached(cached)
        {
            return Ok(reused);
        }

        let dict_len = src_u32.len();
        let out_bytes = dict_len.saturating_mul(std::mem::size_of::<u64>());
        let valid_bytes = if self.validity.is_some() {
            dict_len.div_ceil(8)
        } else {
            0
        };
        let reservation = if let Some(att) = attempt {
            reserve_execution_before_alloc(
                att,
                "bifrost-vortex-dict-length-values",
                out_bytes.saturating_add(valid_bytes),
                "allocating cached dictionary u64 length values",
            )?
        } else {
            None
        };
        let mut out = Vec::<u64>::with_capacity(dict_len);
        for &v in src_u32 {
            out.push(u64::from(v));
        }
        let validity = match &self.validity {
            Some(mask) => Validity::from_mask(mask.clone(), Nullability::Nullable),
            None if values_nullable => Validity::AllValid,
            None => Validity::NonNullable,
        };
        let built =
            PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), validity).into_array();
        let _ = slot.set(built.clone());
        Ok(built)
    }
}

/// Zero-copy external buffer owner attaching a
/// [`CachedFrontCodedFingerprintsEntry`] to the 1-byte `'x'` backing buffer of
/// an emptiness-preserving `VarBinViewArray` so Vortex pushed predicates
/// (`= ''`, `<> ''`, `IS [NOT] NULL`) evaluate natively while downstream
/// grouping operators extract the `16 B/code` fingerprint table in `O(1)`.
struct FrontCodedFingerprintsOwner {
    /// Retained `16 B/code` fingerprint entry kept alive for the lifetime of
    /// the returned `VarBinViewArray`.
    entry: Arc<CachedFrontCodedFingerprintsEntry>,
    /// Execution-pool reservation covering the compact `BinaryView` descriptor
    /// array (`len * 16` bytes) for the lifetime of the returned `VarBinViewArray`.
    _views_reservation: Option<MemoryReservation>,
}

impl AsRef<[u8]> for FrontCodedFingerprintsOwner {
    fn as_ref(&self) -> &[u8] {
        b"x"
    }
}

/// Extracts [`CachedFrontCodedFingerprintsEntry`] in `O(1)` when `array` is an
/// emptiness-preserving `VarBinViewArray` produced by
/// [`varbinview_from_front_coded_fingerprints_emptiness`].
#[must_use]
pub(crate) fn extract_front_coded_fingerprints(
    array: &vortex::array::ArrayRef,
) -> Option<Arc<CachedFrontCodedFingerprintsEntry>> {
    use vortex::array::arrays::VarBinView;
    let vbv = array.as_opt::<VarBinView>()?;
    let host = vbv.data_buffers().first()?.as_host_opt()?;
    let owner = host.external_owner::<FrontCodedFingerprintsOwner>()?;
    if vbv.len() != owner.entry.table.len() {
        return None;
    }
    Some(Arc::clone(&owner.entry))
}

/// Wraps a [`CachedFrontCodedFingerprintsEntry`] into a compact
/// emptiness-preserving `VarBinViewArray` (`""` for empty/NULL entries, inlined
/// `"x"` for non-empty entries, exact `Validity`, and exact `dtype`) so Vortex
/// pushed emptiness/nullability predicates evaluate natively without expanding
/// full front-coded string payloads.
///
/// # Errors
///
/// Returns a Vortex error if reserving the compact `BinaryView` descriptor
/// buffer against `attempt`'s memory pool fails.
fn varbinview_from_front_coded_fingerprints_emptiness(
    entry: &Arc<CachedFrontCodedFingerprintsEntry>,
    dtype: vortex::array::dtype::DType,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::arrays::varbinview::BinaryView;
    use vortex::array::validity::Validity;

    let n = entry.table.len();
    let views_bytes = n.saturating_mul(std::mem::size_of::<BinaryView>());
    let views_reservation = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fp-emptiness-views",
        views_bytes,
        "allocating emptiness-preserving BinaryView descriptors for fingerprint-only dict",
    )?;
    let mut views = Vec::<BinaryView>::new();
    if views.try_reserve_exact(n).is_err() {
        return Err(vortex::error::vortex_err!(
            "allocator refused emptiness-preserving BinaryView descriptors"
        ));
    }
    let non_empty_view = BinaryView::make_view(b"x", 0, 0);
    for idx in 0..n {
        let code = u32::try_from(idx).unwrap_or(u32::MAX);
        if !entry.table.is_valid(code) || entry.is_empty_code(code) {
            views.push(BinaryView::empty_view());
        } else {
            views.push(non_empty_view);
        }
    }
    let (dtype, validity) = match &entry.table.validity {
        None => {
            let validity = Validity::from(dtype.nullability());
            (dtype, validity)
        }
        Some(bits) => (dtype.as_nullable(), Validity::from(bits.clone())),
    };
    let data_buf = ByteBuffer::from_external_owner(
        FrontCodedFingerprintsOwner {
            entry: Arc::clone(entry),
            _views_reservation: views_reservation,
        },
        Alignment::of::<u8>(),
    );
    let views_buf = vortex::buffer::Buffer::<BinaryView>::from(views).into_byte_buffer();
    let arr = VarBinViewArray::new_handle(
        BufferHandle::new_host(views_buf),
        Arc::from([BufferHandle::new_host(data_buf)]),
        dtype,
        validity,
    );
    Ok(arr.into_array())
}

/// Test-only wrapper building an emptiness-preserving `VarBinView` backed by
/// [`FrontCodedFingerprintsOwner`] for unit tests outside `vortex_scan`.
#[cfg(test)]
pub(crate) fn varbinview_from_front_coded_fingerprints_emptiness_for_test(
    entry: &Arc<CachedFrontCodedFingerprintsEntry>,
    dtype: vortex::array::dtype::DType,
    attempt: &VortexAttemptContext,
) -> VortexResult<vortex::array::ArrayRef> {
    varbinview_from_front_coded_fingerprints_emptiness(entry, dtype, attempt)
}

/// Zero-copy external buffer owner attaching [`CachedFrontCodedLengthsEntry`]
/// to the tiny shared ASCII `'x'` backing buffer of a length- and
/// emptiness-preserving `VarBinViewArray`.
struct FrontCodedLengthsOwner {
    /// Retained length/emptiness entry (shared `'x'` bytes, views, metadata,
    /// and execution-pool reservation), kept alive for the exact lifetime of
    /// the returned `VarBinViewArray`s so `FrontCodedDictCache::lengths_cache`
    /// can hold a `Weak` reference without pinning query-pool reservations
    /// after scan completion.
    entry: Arc<CachedFrontCodedLengthsEntry>,
}

impl AsRef<[u8]> for FrontCodedLengthsOwner {
    fn as_ref(&self) -> &[u8] {
        self.entry.backing_bytes.as_ref()
    }
}

/// Cached demand-specific front-coded lengths paired with the prebuilt compact
/// `BinaryView` buffer and tiny shared `'x'` backing buffer so concurrent or
/// repeated readers wrap in `O(1)`.
struct CachedFrontCodedLengthsEntry {
    /// Decoded length, emptiness, and validity metadata.
    cached: Arc<CachedFrontCodedLengths>,
    /// Shared ASCII `'x'` backing buffer (`max_view_len.max(1)` bytes).
    backing_bytes: Arc<[u8]>,
    /// Compact `BinaryView` descriptors encoding each entry's exact demanded
    /// length (`byte_len` or `char_len`) and emptiness (`0` vs `> 0`) for
    /// Vortex pushed-down projections and filters.
    views: vortex::buffer::Buffer<vortex::array::arrays::varbinview::BinaryView>,
}

/// Extracts [`CachedFrontCodedLengths`] in `O(1)` when `array` is an unsliced
/// compact `VarBinView` produced by demand-specific front-coded length decoding
/// with matching length and validity.
#[must_use]
pub(crate) fn extract_front_coded_lengths(
    array: &vortex::array::ArrayRef,
) -> Option<Arc<CachedFrontCodedLengths>> {
    use vortex::array::arrays::VarBinView;
    use vortex::array::validity::Validity;

    let vbv = array.as_opt::<VarBinView>()?;
    let host = vbv.data_buffers().first()?.as_host_opt()?;
    let owner = host.external_owner::<FrontCodedLengthsOwner>()?;
    let cached = &owner.entry.cached;
    if vbv.len() != cached.len() {
        return None;
    }
    let validity = vbv.validity().ok()?;
    let validity_ok = match cached.validity() {
        None => matches!(validity, Validity::NonNullable | Validity::AllValid),
        Some(mask) => {
            if mask.all_false() {
                matches!(validity, Validity::AllInvalid | Validity::Array(_))
            } else {
                matches!(validity, Validity::Array(_))
            }
        }
    };
    validity_ok.then(|| Arc::clone(cached))
}

/// Wraps a [`CachedFrontCodedLengthsEntry`] into a compact `VarBinViewArray`
/// preserving exact emptiness (`""` vs `"x"`), `NULL` validity, and `dtype`
/// without expanding full front-coded string payloads.
fn varbinview_from_front_coded_lengths(
    entry: &Arc<CachedFrontCodedLengthsEntry>,
    dtype: vortex::array::dtype::DType,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::dtype::Nullability;
    use vortex::array::validity::Validity;

    let (dtype, validity) = match entry.cached.validity() {
        None => {
            let validity = Validity::from(dtype.nullability());
            (dtype, validity)
        }
        Some(mask) => (
            dtype.as_nullable(),
            Validity::from_mask(mask.clone(), Nullability::Nullable),
        ),
    };
    let data_buf = ByteBuffer::from_external_owner(
        FrontCodedLengthsOwner {
            entry: Arc::clone(entry),
        },
        Alignment::of::<u8>(),
    );
    let views_buf = entry.views.clone().into_byte_buffer();
    let arr = VarBinViewArray::new_handle(
        BufferHandle::new_host(views_buf),
        Arc::from([BufferHandle::new_host(data_buf)]),
        dtype,
        validity,
    );
    arr.into_array()
}

/// Counts UTF-8 scalar values (non-continuation bytes) in `bytes`.
#[inline]
fn utf8_lead_byte_count(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
}

/// Converts `lengths` into an `Arc<[u32]>` while pre-admitting the transient
/// copy buffer (`lengths.len() * size_of::<u32>()`) against `reservation` and
/// releasing it once the source vector drops.
///
/// # Errors
///
/// Returns a Vortex error if reserving the transient copy peak exceeds the
/// bound query execution memory pool.
fn into_arc_u32_with_peak(
    lengths: Vec<u32>,
    reservation: &mut Option<MemoryReservation>,
) -> VortexResult<Arc<[u32]>> {
    let copy_bytes = lengths.len().saturating_mul(std::mem::size_of::<u32>());
    if let Some(res) = reservation.as_mut() {
        res.try_grow(copy_bytes).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted finalizing front-coded dictionary lengths: {err}"
            )
        })?;
    }
    let arc: Arc<[u32]> = Arc::from(lengths.into_boxed_slice());
    if let Some(res) = reservation.as_mut() {
        res.shrink(copy_bytes.min(res.size()));
    }
    Ok(arc)
}

/// Builds one compact `BinaryView` descriptor of exact length `len` pointing
/// into the shared ASCII `'x'` backing buffer at buffer index `0`, offset `0`.
#[inline]
fn make_length_view(len: u32) -> vortex::array::arrays::varbinview::BinaryView {
    use vortex::array::arrays::varbinview::BinaryView;

    const INLINE_X: [u8; 12] = [b'x'; 12];
    if len == 0 {
        BinaryView::empty_view()
    } else if (len as usize) <= BinaryView::MAX_INLINED_SIZE {
        BinaryView::new_inlined(&INLINE_X[..len as usize])
    } else {
        BinaryView::new_ref(len, *b"xxxx", 0, 0)
    }
}

/// Stages `values` as a canonical `VarBinViewArray` for front-coded length
/// decoding, pre-admitting staging memory against `attempt` when `values` is
/// compressed.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` on memory-pool refusal or
/// decompression failure.
fn stage_front_coded_lengths_vbv(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
) -> Result<
    (
        vortex::array::arrays::VarBinViewArray,
        Option<MemoryReservation>,
    ),
    FrontCodedDecodeErr,
> {
    use vortex::array::arrays::{VarBinView, VarBinViewArray};

    if let Some(existing) = values.as_opt::<VarBinView>() {
        return Ok((existing.into_owned(), None));
    }
    let n = values.len();
    let staging_est = usize::try_from(values.nbytes())
        .unwrap_or(0)
        .max(n.saturating_mul(std::mem::size_of::<u128>()));
    let mut staging_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-lengths-staging",
        staging_est,
        "staging compressed front-coded dictionary for lengths",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;
    let vbv = values
        .clone()
        .execute::<VarBinViewArray>(exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    let actual_staging = usize::try_from(vbv.nbytes()).unwrap_or(staging_est);
    if let Some(ref mut res) = staging_res {
        let current = res.size();
        if actual_staging > current {
            res.try_grow(actual_staging - current).map_err(|err| {
                FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "query memory pool exhausted staging compressed front-coded dictionary for lengths: {err}"
                ))
            })?;
        } else if actual_staging < current {
            res.shrink(current - actual_staging);
        }
    }
    Ok((vbv, staging_res))
}

/// Summary produced by the single-pass byte-length scan over front-coded
/// dictionary entries.
struct FrontCodedByteLengthScan {
    /// Collected per-code byte lengths when no pre-existing lengths slice was shared.
    byte_lengths: Vec<u32>,
    /// First valid code whose decoded string is empty, if any.
    empty_code: Option<u32>,
    /// Count of valid empty strings in the dictionary.
    empty_count: u32,
    /// Whether every valid entry is pure ASCII (`byte_len == char_len`).
    all_ascii: bool,
    /// Maximum decoded byte length across all valid entries.
    max_entry_len: usize,
}

/// Resolves the raw encoded bytes of a single `VarBinView` entry.
#[inline]
fn encoded_view_bytes<'a>(
    view: &'a vortex::array::arrays::varbinview::BinaryView,
    buffers: &'a [&'a [u8]],
) -> &'a [u8] {
    if view.is_inlined() {
        view.as_inlined().value()
    } else {
        let vref = view.as_view();
        &buffers[vref.buffer_index as usize][vref.as_range()]
    }
}

/// Walks front-coded `src_views` once to compute byte lengths, emptiness
/// counts, ASCII fast-path eligibility, and maximum entry length without
/// expanding strings.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any entry overflows
/// `u32`, or `FrontCodedDecodeErr::Vortex` on corrupt prefix headers.
fn scan_front_coded_byte_lengths(
    src_views: &[vortex::array::arrays::varbinview::BinaryView],
    buffers: &[&[u8]],
    mask: &vortex::mask::Mask,
    all_valid: bool,
    collect_lengths: bool,
) -> Result<FrontCodedByteLengthScan, FrontCodedDecodeErr> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let mut byte_lengths = if collect_lengths {
        Vec::with_capacity(src_views.len())
    } else {
        Vec::new()
    };
    let mut prev_len = 0_usize;
    let mut empty_code = None;
    let mut empty_count = 0_u32;
    let mut all_ascii = true;
    let mut max_entry_len = 0_usize;

    for (idx, view) in src_views.iter().enumerate() {
        if !all_valid && !mask.value(idx) {
            if collect_lengths {
                byte_lengths.push(0);
            }
            prev_len = 0;
            continue;
        }
        let encoded = encoded_view_bytes(view, buffers);
        let (cur_len, payload_for_ascii) = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            (encoded.len(), encoded)
        } else {
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)
                .map_err(FrontCodedDecodeErr::Vortex)?;
            (shared.saturating_add(suffix.len()), suffix)
        };
        if all_ascii && !payload_for_ascii.is_ascii() {
            all_ascii = false;
        }
        let cur_len_u32 =
            u32::try_from(cur_len).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?;
        if cur_len_u32 == 0 {
            if empty_code.is_none() {
                empty_code = u32::try_from(idx).ok();
            }
            empty_count = empty_count.saturating_add(1);
        }
        max_entry_len = max_entry_len.max(cur_len);
        if collect_lengths {
            byte_lengths.push(cur_len_u32);
        }
        prev_len = cur_len;
    }

    Ok(FrontCodedByteLengthScan {
        byte_lengths,
        empty_code,
        empty_count,
        all_ascii,
        max_entry_len,
    })
}

/// Computes exact UTF-8 character lengths for a non-ASCII front-coded UTF-8
/// dictionary using a single `O(max_entry_len)` rolling prefix buffer governed
/// by `reservation`.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any character length
/// overflows `u32`, or `FrontCodedDecodeErr::Vortex` on memory-pool refusal or
/// corrupt prefix headers.
fn scan_front_coded_char_lengths(
    src_views: &[vortex::array::arrays::varbinview::BinaryView],
    buffers: &[&[u8]],
    mask: &vortex::mask::Mask,
    all_valid: bool,
    max_entry_len: usize,
    reservation: &mut Option<MemoryReservation>,
) -> Result<Arc<[u32]>, FrontCodedDecodeErr> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let n = src_views.len();
    let len_bytes = n.saturating_mul(std::mem::size_of::<u32>());
    let char_alloc_bytes = len_bytes.saturating_add(max_entry_len);
    if let Some(res) = reservation.as_mut() {
        res.try_grow(char_alloc_bytes).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted decoding non-ASCII front-coded character lengths: {err}"
            ))
        })?;
    }
    let mut chars = Vec::with_capacity(n);
    let mut prev_buf = Vec::<u8>::with_capacity(max_entry_len);
    let mut prev_char_len = 0_usize;

    for (idx, view) in src_views.iter().enumerate() {
        if !all_valid && !mask.value(idx) {
            chars.push(0);
            prev_buf.clear();
            prev_char_len = 0;
            continue;
        }
        let encoded = encoded_view_bytes(view, buffers);
        let cur_chars = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            prev_buf.clear();
            prev_buf.extend_from_slice(encoded);
            utf8_lead_byte_count(encoded)
        } else {
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_buf.len())
                .map_err(FrontCodedDecodeErr::Vortex)?;
            let shared_chars = if shared <= prev_buf.len() / 2 {
                utf8_lead_byte_count(&prev_buf[..shared])
            } else {
                prev_char_len.saturating_sub(utf8_lead_byte_count(&prev_buf[shared..]))
            };
            let suffix_chars = utf8_lead_byte_count(suffix);
            prev_buf.truncate(shared);
            prev_buf.extend_from_slice(suffix);
            shared_chars.saturating_add(suffix_chars)
        };
        prev_char_len = cur_chars;
        chars.push(u32::try_from(cur_chars).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?);
    }
    drop(prev_buf);
    if let Some(res) = reservation.as_mut() {
        res.shrink(max_entry_len.min(res.size()));
    }
    into_arc_u32_with_peak(chars, reservation).map_err(FrontCodedDecodeErr::Vortex)
}

/// Builds the shared `'x'` backing buffer and compact length `BinaryView`
/// vector for `view_lens` under `reservation` admission.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` if `reservation` refuses backing
/// buffer admission.
fn build_length_views_and_backing(
    view_lens: &[u32],
    mask: &vortex::mask::Mask,
    all_valid: bool,
    reservation: &mut Option<MemoryReservation>,
) -> Result<
    (
        Arc<[u8]>,
        vortex::buffer::Buffer<vortex::array::arrays::varbinview::BinaryView>,
    ),
    FrontCodedDecodeErr,
> {
    use vortex::array::arrays::varbinview::BinaryView;

    let max_view_len = view_lens.iter().copied().max().unwrap_or(0) as usize;
    let backing_len = max_view_len.max(1);
    let backing_peak = backing_len.saturating_mul(2);
    if let Some(res) = reservation.as_mut() {
        res.try_grow(backing_peak).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted allocating front-coded lengths backing buffer: {err}"
            ))
        })?;
    }
    let backing_bytes: Arc<[u8]> = Arc::from(vec![b'x'; backing_len].into_boxed_slice());
    if let Some(res) = reservation.as_mut() {
        res.shrink(backing_len.min(res.size()));
    }

    let mut out_views = Vec::with_capacity(view_lens.len());
    for (idx, &vlen) in view_lens.iter().enumerate() {
        if !all_valid && !mask.value(idx) {
            out_views.push(BinaryView::empty_view());
        } else {
            out_views.push(make_length_view(vlen));
        }
    }
    Ok((
        backing_bytes,
        vortex::buffer::Buffer::<BinaryView>::from(out_views),
    ))
}

/// Pre-admits the initial memory charge for [`CachedFrontCodedLengths`]
/// (struct metadata, compact `BinaryView` table, and validity bitmap; shared
/// `byte_lengths` are governed independently by [`ChargedByteLengths`]).
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` on memory-pool refusal.
fn reserve_front_coded_lengths_initial(
    attempt: &VortexAttemptContext,
    n: usize,
) -> Result<(Option<MemoryReservation>, usize), FrontCodedDecodeErr> {
    use vortex::array::arrays::varbinview::BinaryView;

    let views_bytes = n.saturating_mul(std::mem::size_of::<BinaryView>());
    let mask_bytes = n.div_ceil(8);
    let initial_bytes = std::mem::size_of::<CachedFrontCodedLengths>()
        .saturating_add(views_bytes)
        .saturating_add(mask_bytes);
    let reservation = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-lengths",
        initial_bytes,
        "decoding front-coded dictionary lengths",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;
    Ok((reservation, mask_bytes))
}

/// Decodes byte lengths, emptiness metadata, and UTF-8 character lengths
/// directly from a front-coded dictionary `values` array without expanding a
/// full [`FlatDict`] string buffer.
///
/// Pre-admits staging, independent [`ChargedByteLengths`] storage (when not
/// shared), compact length/emptiness views, shared ASCII `'x'` backing buffer
/// (`max_view_len.max(1)` bytes), optional non-ASCII rolling scratch, and
/// transient `Arc<[u32]>` copy peaks against `attempt`'s [`MemoryPool`] before
/// allocating.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any entry overflows
/// `u32` byte length, or `FrontCodedDecodeErr::Vortex` on memory-pool refusal,
/// decompression failure, or corrupt front-coded stream data.
fn build_front_coded_lengths(
    values: &vortex::array::ArrayRef,
    dtype: &vortex::array::dtype::DType,
    demand: FrontCodedLengthDemand,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
    existing_byte_lengths: Option<Arc<ChargedByteLengths>>,
) -> Result<CachedFrontCodedLengthsEntry, FrontCodedDecodeErr> {
    use vortex::array::dtype::DType;

    let n = values.len();
    let (vbv, _staging_res) = stage_front_coded_lengths_vbv(values, exec_ctx, attempt)?;
    let shared_byte_lengths = existing_byte_lengths.filter(|lens| lens.len() == n);
    let lengths_res = if shared_byte_lengths.is_some() {
        None
    } else {
        reserve_execution_before_alloc(
            attempt,
            "bifrost-vortex-front-coded-byte-lengths",
            n.saturating_mul(std::mem::size_of::<u32>()),
            "decoding front-coded dictionary byte lengths",
        )
        .map_err(FrontCodedDecodeErr::Vortex)?
    };
    let (mut reservation, mask_bytes) = reserve_front_coded_lengths_initial(attempt, n)?;

    let mask = vbv
        .validity()
        .map_err(FrontCodedDecodeErr::Vortex)?
        .execute_mask(n, exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    let all_valid = mask.all_true();
    if all_valid && let Some(ref mut res) = reservation {
        res.shrink(mask_bytes.min(res.size()));
    }

    let src_views = vbv.views();
    let host_buffers: Vec<_> = vbv
        .data_buffers()
        .iter()
        .map(BufferHandle::as_host)
        .collect();
    let buffer_slices: Vec<&[u8]> = host_buffers.iter().map(AsRef::as_ref).collect();

    let scan = scan_front_coded_byte_lengths(
        src_views,
        &buffer_slices,
        &mask,
        all_valid,
        shared_byte_lengths.is_none(),
    )?;
    let charged_byte_lengths = match shared_byte_lengths {
        Some(existing) => existing,
        None => ChargedByteLengths::from_vec_with_peak(scan.byte_lengths, lengths_res)
            .map_err(FrontCodedDecodeErr::Vortex)?,
    };
    let char_lengths = if !scan.all_ascii && matches!(dtype, DType::Utf8(_)) {
        Some(scan_front_coded_char_lengths(
            src_views,
            &buffer_slices,
            &mask,
            all_valid,
            scan.max_entry_len,
            &mut reservation,
        )?)
    } else {
        None
    };

    let view_lens: &[u32] = match demand {
        FrontCodedLengthDemand::ByteLengthsAndEmptiness => charged_byte_lengths.as_slice(),
        FrontCodedLengthDemand::CharLengthsAndEmptiness => char_lengths
            .as_deref()
            .unwrap_or_else(|| charged_byte_lengths.as_slice()),
    };
    let (backing_bytes, views) =
        build_length_views_and_backing(view_lens, &mask, all_valid, &mut reservation)?;

    #[cfg(test)]
    FRONT_CODED_LENGTHS_DECODE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let cached = Arc::new(CachedFrontCodedLengths {
        byte_lengths: charged_byte_lengths,
        char_lengths,
        validity: (!all_valid).then_some(mask),
        empty_code: scan.empty_code,
        empty_count: scan.empty_count,
        byte_lengths_u64: std::sync::OnceLock::new(),
        char_lengths_u64: std::sync::OnceLock::new(),
        u64_init_lock: std::sync::Mutex::new(()),
        _reservation: reservation,
    });
    Ok(CachedFrontCodedLengthsEntry {
        cached,
        backing_bytes,
        views,
    })
}

#[cfg(test)]
static DICT_LENGTH_KERNEL_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Returns the cumulative number of times [`DictByteLengthKernel`] or
/// [`DictCharLengthKernel`] executed a pushed `byte_length` / `char_length`
/// directly over a dictionary without `VarBinView` expansion.
#[cfg(test)]
pub(crate) fn dict_length_kernel_hits() -> u64 {
    DICT_LENGTH_KERNEL_HITS.load(std::sync::atomic::Ordering::Relaxed)
}

/// External owner retaining a query [`MemoryReservation`] for the exact
/// lifetime of a `u64` length output buffer returned by
/// [`DictByteLengthKernel`], [`DictCharLengthKernel`], or
/// [`VarBinByteLengthKernel`].
struct ReservedLengthBufferOwner {
    /// Backing aligned byte buffer of `u64` lengths.
    bytes: ByteBuffer,
    /// Query memory-pool reservation released when the last buffer handle drops.
    _reservation: MemoryReservation,
}

impl AsRef<[u8]> for ReservedLengthBufferOwner {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_ref()
    }
}

/// Wraps `out` into a Vortex [`vortex::buffer::Buffer<u64>`], attaching
/// `reservation` (when `Some`) to its external buffer owner so the query memory
/// pool stays charged until the last reference to the output buffer drops.
fn wrap_reserved_u64_buffer(
    out: Vec<u64>,
    reservation: Option<MemoryReservation>,
) -> vortex::buffer::Buffer<u64> {
    let buf = vortex::buffer::Buffer::from(out);
    let Some(res) = reservation else {
        return buf;
    };
    let bytes = buf.into_byte_buffer();
    let align = bytes.alignment();
    let owned = ByteBuffer::from_external_owner(
        ReservedLengthBufferOwner {
            bytes,
            _reservation: res,
        },
        align,
    );
    vortex::buffer::Buffer::<u64>::from_byte_buffer(owned)
}

/// Extracts the active [`VortexAttemptContext`] bound to `ctx`'s session, if any.
fn attempt_context_from_exec_ctx(
    ctx: &vortex::array::ExecutionCtx,
) -> Option<Arc<VortexAttemptContext>> {
    use vortex::session::SessionExt as _;

    ctx.session()
        .get_opt::<VortexAttemptSession>()
        .map(|var| Arc::clone(&var.0))
}

/// Counts Unicode scalar values in valid UTF-8 `bytes` with an ASCII fast path.
#[inline]
fn count_utf8_chars_u64(bytes: &[u8]) -> u64 {
    if bytes.is_ascii() {
        bytes.len() as u64
    } else {
        bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count() as u64
    }
}

/// Metric evaluated by the dictionary length parent-execution kernels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DictLengthKind {
    /// UTF-8 / binary byte length (`vortex.byte_length`).
    Byte,
    /// UTF-8 Unicode scalar value count (`vortex.char_length`).
    Char,
}

/// Unwraps any outer `vortex.shared` wrappers from `array`.
fn unwrap_shared_array(mut array: vortex::array::ArrayRef) -> vortex::array::ArrayRef {
    use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};

    while let Some(shared) = array.as_opt::<Shared>() {
        array = shared.current_array_ref().clone();
    }
    array
}

/// Dictionary value backing recognized by [`eval_dict_length_kernel`] for
/// direct code-indexed length gathering without `VarBinView` row expansion.
enum DictLengthValues {
    /// Cached [`crate::storage::file_cache::RetainedFlatDict`] offsets/bytes.
    FlatDict {
        /// Retained flat dictionary owning contiguous offsets and UTF-8 bytes.
        retained: crate::storage::file_cache::RetainedFlatDict,
        /// Optional validity mask (`None` = all valid).
        validity: Option<vortex::mask::Mask>,
    },
    /// Direct `VarBinView` dictionary values.
    VarBinView {
        /// Canonical `VarBinView` values array.
        array: vortex::array::arrays::VarBinViewArray,
        /// Optional validity mask (`None` = all valid).
        validity: Option<vortex::mask::Mask>,
    },
}

impl DictLengthValues {
    /// Number of entries in the dictionary.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::FlatDict { retained, .. } => retained.flat().len(),
            Self::VarBinView { array, .. } => array.len(),
        }
    }

    /// Optional validity mask of dictionary entries (`None` means all valid).
    #[inline]
    fn validity(&self) -> Option<&vortex::mask::Mask> {
        match self {
            Self::FlatDict { validity, .. } | Self::VarBinView { validity, .. } => {
                validity.as_ref()
            }
        }
    }

    /// Reads the length of dictionary entry `code` for `kind`.
    #[inline]
    fn length_at(&self, code: usize, kind: DictLengthKind) -> Option<u64> {
        match self {
            Self::FlatDict { retained, .. } => {
                let flat = retained.flat();
                let start = *flat.offsets.get(code)? as usize;
                let end = *flat.offsets.get(code + 1)? as usize;
                let byte_len = end.checked_sub(start)?;
                match kind {
                    DictLengthKind::Byte => Some(byte_len as u64),
                    DictLengthKind::Char => {
                        let slice = flat.bytes.get(start..end)?;
                        Some(count_utf8_chars_u64(slice))
                    }
                }
            }
            Self::VarBinView { array, .. } => match kind {
                DictLengthKind::Byte => array.views().get(code).map(|v| u64::from(v.len())),
                DictLengthKind::Char => {
                    if code >= array.len() {
                        return None;
                    }
                    Some(count_utf8_chars_u64(array.bytes_at(code).as_slice()))
                }
            },
        }
    }
}

/// Builds a dictionary-sized `PrimitiveArray` of `u64` lengths for `dict_vals`
/// with exact query memory-pool admission via [`ReservedLengthBufferOwner`].
///
/// # Errors
///
/// Returns a Vortex error if query memory-pool admission fails.
fn build_dict_values_u64_prim(
    dict_vals: &DictLengthValues,
    kind: DictLengthKind,
    values_nullable: bool,
    attempt: Option<&VortexAttemptContext>,
) -> VortexResult<Option<vortex::array::ArrayRef>> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::dtype::Nullability;
    use vortex::array::validity::Validity;

    let dict_len = dict_vals.len();
    let values_mask = dict_vals.validity();
    let out_bytes = dict_len.saturating_mul(std::mem::size_of::<u64>());
    let valid_bytes = if values_mask.is_some() {
        dict_len.div_ceil(8)
    } else {
        0
    };
    let reservation = if let Some(att) = attempt {
        reserve_execution_before_alloc(
            att,
            "bifrost-vortex-dict-length-values",
            out_bytes.saturating_add(valid_bytes),
            "allocating dictionary u64 length values",
        )?
    } else {
        None
    };

    let mut out = Vec::<u64>::with_capacity(dict_len);
    for code in 0..dict_len {
        if let Some(vm) = values_mask
            && !vm.value(code)
        {
            out.push(0);
            continue;
        }
        let Some(v) = dict_vals.length_at(code, kind) else {
            return Ok(None);
        };
        out.push(v);
    }
    let validity = match values_mask {
        Some(mask) => Validity::from_mask(mask.clone(), Nullability::Nullable),
        None if values_nullable => Validity::AllValid,
        None => Validity::NonNullable,
    };
    Ok(Some(
        PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), validity).into_array(),
    ))
}

/// Stateful row-gather accumulator for [`eval_dict_length_kernel`] when
/// gathering lengths for a small slice over a much larger uncached dictionary.
struct DictLengthGatherer<'a> {
    /// Dictionary values backing length lookups.
    dict_vals: &'a DictLengthValues,
    /// Byte or character length mode.
    kind: DictLengthKind,
    /// Validity mask over the dictionary codes array.
    codes_mask: &'a vortex::mask::Mask,
    /// Whether all dictionary codes are valid.
    codes_all_valid: bool,
    /// Accumulated `u64` output lengths.
    out: Vec<u64>,
    /// Output validity bit buffer when either codes or values have nulls.
    valid_bits: Option<vortex::buffer::BitBufferMut>,
    /// Whether any gathered row produced a null output.
    any_null: bool,
    /// Whether any code was negative or out of bounds for `dict_vals`.
    out_of_bounds: bool,
}

impl<'a> DictLengthGatherer<'a> {
    /// Creates an output gatherer sized for `len` rows.
    fn new(
        dict_vals: &'a DictLengthValues,
        kind: DictLengthKind,
        codes_mask: &'a vortex::mask::Mask,
        len: usize,
    ) -> Self {
        let codes_all_valid = codes_mask.all_true();
        let values_all_valid = dict_vals.validity().is_none();
        Self {
            dict_vals,
            kind,
            codes_mask,
            codes_all_valid,
            out: Vec::with_capacity(len),
            valid_bits: (!(codes_all_valid && values_all_valid))
                .then(|| vortex::buffer::BitBufferMut::with_capacity(len)),
            any_null: false,
            out_of_bounds: false,
        }
    }

    /// Resets accumulated output buffers before falling back from FastLanes
    /// chunk unpacking to canonical primitive codes.
    fn reset(&mut self, len: usize) {
        self.out.clear();
        self.any_null = false;
        self.out_of_bounds = false;
        if let Some(bits) = self.valid_bits.as_mut() {
            *bits = vortex::buffer::BitBufferMut::with_capacity(len);
        }
    }

    /// Gathers lengths for a contiguous slice of codes starting at `row_base`.
    fn gather_slice<T: Copy>(
        &mut self,
        slice: &[T],
        row_base: usize,
        to_usize: impl Fn(T) -> Option<usize>,
    ) {
        let values_mask = self.dict_vals.validity();
        if self.codes_all_valid && values_mask.is_none() {
            for &raw in slice {
                let Some(code) = to_usize(raw) else {
                    self.out_of_bounds = true;
                    return;
                };
                if let Some(v) = self.dict_vals.length_at(code, self.kind) {
                    self.out.push(v);
                } else {
                    self.out_of_bounds = true;
                    return;
                }
            }
            return;
        }
        let Some(bits) = self.valid_bits.as_mut() else {
            return;
        };
        let dict_len = self.dict_vals.len();
        for (i, &raw) in slice.iter().enumerate() {
            let r = row_base + i;
            if !self.codes_all_valid && !self.codes_mask.value(r) {
                self.out.push(0);
                bits.append(false);
                self.any_null = true;
                continue;
            }
            let Some(code) = to_usize(raw) else {
                self.out_of_bounds = true;
                return;
            };
            if code >= dict_len {
                self.out_of_bounds = true;
                return;
            }
            if let Some(vm) = values_mask
                && !vm.value(code)
            {
                self.out.push(0);
                bits.append(false);
                self.any_null = true;
                continue;
            }
            if let Some(v) = self.dict_vals.length_at(code, self.kind) {
                self.out.push(v);
                bits.append(true);
            } else {
                self.out_of_bounds = true;
                return;
            }
        }
    }

    /// Gathers lengths for one FastLanes unpacked chunk and advances `row_base`.
    fn gather_chunk<T: Copy>(
        &mut self,
        chunk: &[T],
        row_base: &mut usize,
        to_usize: impl Fn(T) -> Option<usize>,
    ) {
        if !self.out_of_bounds {
            self.gather_slice(chunk, *row_base, to_usize);
        }
        *row_base += chunk.len();
    }

    /// Gathers lengths from a canonical `PrimitiveArray` of integer codes.
    /// Returns `false` if `prim` has a non-integer `PType`.
    fn gather_primitive(&mut self, prim: &vortex::array::arrays::PrimitiveArray) -> bool {
        use vortex::array::dtype::PType;

        match prim.ptype() {
            PType::U8 => self.gather_slice(prim.as_slice::<u8>(), 0, |v| Some(usize::from(v))),
            PType::U16 => self.gather_slice(prim.as_slice::<u16>(), 0, |v| Some(usize::from(v))),
            PType::U32 => self.gather_slice(prim.as_slice::<u32>(), 0, |v| usize::try_from(v).ok()),
            PType::U64 => self.gather_slice(prim.as_slice::<u64>(), 0, |v| usize::try_from(v).ok()),
            PType::I8 => self.gather_slice(prim.as_slice::<i8>(), 0, |v| usize::try_from(v).ok()),
            PType::I16 => self.gather_slice(prim.as_slice::<i16>(), 0, |v| usize::try_from(v).ok()),
            PType::I32 => self.gather_slice(prim.as_slice::<i32>(), 0, |v| usize::try_from(v).ok()),
            PType::I64 => self.gather_slice(prim.as_slice::<i64>(), 0, |v| usize::try_from(v).ok()),
            _ => return false,
        }
        true
    }

    /// Streams FastLanes-encoded `codes` into `self` without full code
    /// canonicalization, returning `Ok(false)` when `codes` is not a supported
    /// FastLanes integer encoding.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if FastLanes unpacking fails.
    fn gather_fastlanes_codes(
        &mut self,
        codes: &vortex::array::ArrayRef,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<bool> {
        use vortex::array::dtype::{DType, PType};
        use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, unpack_primitive_chunks};

        let mut row_base = 0_usize;
        match codes.dtype() {
            DType::Primitive(PType::U8, _) => {
                let mut s = [0_u8; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| Some(usize::from(v)));
                })
            }
            DType::Primitive(PType::U16, _) => {
                let mut s = [0_u16; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| Some(usize::from(v)));
                })
            }
            DType::Primitive(PType::U32, _) => {
                let mut s = [0_u32; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| usize::try_from(v).ok());
                })
            }
            DType::Primitive(PType::U64, _) => {
                let mut s = [0_u64; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| usize::try_from(v).ok());
                })
            }
            DType::Primitive(PType::I8, _) => {
                let mut s = [0_i8; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| usize::try_from(v).ok());
                })
            }
            DType::Primitive(PType::I16, _) => {
                let mut s = [0_i16; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| usize::try_from(v).ok());
                })
            }
            DType::Primitive(PType::I32, _) => {
                let mut s = [0_i32; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| usize::try_from(v).ok());
                })
            }
            DType::Primitive(PType::I64, _) => {
                let mut s = [0_i64; FL_CHUNK_SIZE];
                unpack_primitive_chunks(codes, &mut s, ctx, |c| {
                    self.gather_chunk(c, &mut row_base, |v| usize::try_from(v).ok());
                })
            }
            _ => Ok(false),
        }
    }

    /// Gathers lengths for all rows of `codes`, trying direct primitive access,
    /// FastLanes chunk unpacking, and governed primitive canonicalization in
    /// order. Returns `Ok(false)` if `codes` has an unsupported primitive type.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory admission, FastLanes unpacking,
    /// or code canonicalization fails.
    fn gather_codes(
        &mut self,
        codes: &vortex::array::ArrayRef,
        attempt: Option<&VortexAttemptContext>,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<bool> {
        use vortex::array::arrays::{Primitive, PrimitiveArray};
        use vortex::array::dtype::DType;
        use vortex::encodings::fastlanes::FL_CHUNK_SIZE;

        if let Some(prim) = codes.as_opt::<Primitive>() {
            return Ok(self.gather_primitive(&prim.into_owned()));
        }
        let len = codes.len();
        let elem_bytes = match codes.dtype() {
            DType::Primitive(pt, _) => pt.byte_width(),
            _ => std::mem::size_of::<u64>(),
        };
        let unpack_scratch_res = if let Some(att) = attempt {
            let unpack_scratch_bytes = len
                .saturating_mul(std::mem::size_of::<u64>().saturating_add(2 * elem_bytes))
                .saturating_add(FL_CHUNK_SIZE.saturating_mul(elem_bytes));
            reserve_execution_before_alloc(
                att,
                "bifrost-vortex-dict-length-unpack-scratch",
                unpack_scratch_bytes,
                "unpacking FastLanes dictionary codes for length kernel",
            )?
        } else {
            None
        };
        let unpacked = self.gather_fastlanes_codes(codes, ctx)?;
        drop(unpack_scratch_res);
        if unpacked {
            return Ok(true);
        }
        self.reset(len);
        let codes_scratch_res = if let Some(att) = attempt {
            reserve_execution_before_alloc(
                att,
                "bifrost-vortex-dict-length-codes-scratch",
                len.saturating_mul(elem_bytes),
                "canonicalizing dictionary codes for length kernel",
            )?
        } else {
            None
        };
        let prim = codes.clone().execute::<PrimitiveArray>(ctx)?;
        let ok = self.gather_primitive(&prim);
        drop(prim);
        drop(codes_scratch_res);
        Ok(ok)
    }
}

/// Resolves an uncached dictionary values array into a [`DictLengthValues`]
/// handle together with its governed validity-mask scratch reservation.
///
/// # Errors
///
/// Returns a Vortex error if query memory admission or validity extraction
/// fails.
fn resolve_dict_length_values(
    values: &vortex::array::ArrayRef,
    codes_len: usize,
    attempt: Option<&VortexAttemptContext>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<Option<(DictLengthValues, Option<MemoryReservation>)>> {
    use vortex::array::arrays::VarBinView;

    let mask_scratch_res = if let Some(att) = attempt {
        let mask_bytes = if values.len() <= codes_len.saturating_mul(4) {
            values.len().div_ceil(8)
        } else {
            codes_len
                .div_ceil(8)
                .saturating_add(values.len().div_ceil(8))
        };
        reserve_execution_before_alloc(
            att,
            "bifrost-vortex-dict-length-mask-scratch",
            mask_bytes,
            "materializing dictionary length validity masks",
        )?
    } else {
        None
    };
    let dict_vals = if let Some(retained) =
        crate::storage::file_cache::extract_retained_flat_dict_any(values)
    {
        let mask = values.validity()?.execute_mask(values.len(), ctx)?;
        let validity = (!mask.all_true()).then_some(mask);
        DictLengthValues::FlatDict { retained, validity }
    } else if let Some(vbv) = values.as_opt::<VarBinView>() {
        let mask = vbv.validity()?.execute_mask(vbv.len(), ctx)?;
        let validity = (!mask.all_true()).then_some(mask);
        DictLengthValues::VarBinView {
            array: vbv.into_owned(),
            validity,
        }
    } else {
        return Ok(None);
    };
    Ok(Some((dict_vals, mask_scratch_res)))
}

/// Gathers row lengths directly from `dict_vals` for small slices over a much
/// larger uncached dictionary, returning a `Primitive(U64)` array backed by
/// its governed [`MemoryReservation`].
///
/// # Errors
///
/// Returns a Vortex error if query memory admission, validity extraction,
/// FastLanes code unpacking, or code canonicalization fails.
fn gather_dict_lengths_fallback(
    codes: &vortex::array::ArrayRef,
    dict_vals: DictLengthValues,
    mask_scratch_res: Option<MemoryReservation>,
    out_nullability: vortex::array::dtype::Nullability,
    kind: DictLengthKind,
    attempt: Option<&VortexAttemptContext>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<Option<vortex::array::ArrayRef>> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::validity::Validity;

    let len = codes.len();
    let codes_mask = codes.validity()?.execute_mask(len, ctx)?;
    let out_bytes = len.saturating_mul(std::mem::size_of::<u64>());
    let valid_bytes = if codes_mask.all_true() && dict_vals.validity().is_none() {
        0
    } else {
        len.div_ceil(8)
    };
    let mut reservation = if let Some(att) = attempt {
        reserve_execution_before_alloc(
            att,
            "bifrost-vortex-dict-length-kernel",
            out_bytes.saturating_add(valid_bytes),
            "allocating dictionary length kernel output",
        )?
    } else {
        None
    };

    let mut gatherer = DictLengthGatherer::new(&dict_vals, kind, &codes_mask, len);
    let supported = gatherer.gather_codes(codes, attempt, ctx)?;
    let DictLengthGatherer {
        out,
        valid_bits,
        any_null,
        out_of_bounds,
        ..
    } = gatherer;
    drop(codes_mask);
    drop(dict_vals);
    drop(mask_scratch_res);

    if !supported || out_of_bounds || out.len() != len {
        return Ok(None);
    }

    #[cfg(test)]
    DICT_LENGTH_KERNEL_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    if !any_null
        && valid_bytes > 0
        && let Some(ref mut res) = reservation
    {
        res.shrink(valid_bytes.min(res.size()));
    }

    let out_validity = if any_null {
        let Some(bits) = valid_bits else {
            return Ok(None);
        };
        Validity::from(bits.freeze())
    } else if out_nullability.is_nullable() {
        Validity::AllValid
    } else {
        Validity::NonNullable
    };
    Ok(Some(
        PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), out_validity).into_array(),
    ))
}

/// Evaluates `vortex.byte_length` or `vortex.char_length` over a dictionary
/// array directly from dictionary length metadata or offsets without
/// `VarBinView` row expansion.
///
/// Returns a dictionary-encoded `DictArray(codes, Primitive(U64))` whenever the
/// dictionary values are backed by [`CachedFrontCodedLengths`] (reused in `O(1)`
/// across all segments of the dictionary) or when an uncached dictionary is not
/// more than 4x larger than `codes.len()`. Falls back to a compact `codes.len()`
/// gather only for tiny slices over much larger uncached dictionaries.
///
/// # Errors
///
/// Returns a Vortex error if query memory admission, validity execution,
/// FastLanes code unpacking, `DictArray` construction, or fallback code
/// canonicalization fails.
fn eval_dict_length_kernel(
    array: vortex::array::ArrayView<'_, vortex::array::arrays::Dict>,
    out_nullability: vortex::array::dtype::Nullability,
    kind: DictLengthKind,
    ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<Option<vortex::array::ArrayRef>> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::dict::DictArraySlotsExt as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray};
    use vortex::array::dtype::DType;
    use vortex::array::validity::Validity;
    use vortex::buffer::Buffer;

    let dtype_ok = match kind {
        DictLengthKind::Byte => matches!(array.dtype(), DType::Utf8(_) | DType::Binary(_)),
        DictLengthKind::Char => matches!(array.dtype(), DType::Utf8(_)),
    };
    if !dtype_ok {
        return Ok(None);
    }

    let codes = array.codes();
    let len = codes.len();
    if len == 0 {
        let out_validity = if out_nullability.is_nullable() {
            Validity::AllValid
        } else {
            Validity::NonNullable
        };
        return Ok(Some(
            PrimitiveArray::new(Buffer::<u64>::empty(), out_validity).into_array(),
        ));
    }

    let attempt = attempt_context_from_exec_ctx(ctx);
    let values = unwrap_shared_array(array.values().clone());
    let values_nullable = values.dtype().is_nullable()
        || (out_nullability.is_nullable() && !codes.dtype().is_nullable());

    // O(1) cached dictionary-encoded `U64` return for front-coded length
    // dictionaries: builds `values_u64` once per dictionary and returns
    // `DictArray(codes, cached_values_u64)` with zero per-segment allocation,
    // zero code unpacking, and zero row gather.
    if let Some(fc_lens) = extract_front_coded_lengths(&values) {
        let values_u64 =
            fc_lens.get_or_build_u64_values(kind, values_nullable, attempt.as_deref())?;
        let dict_out = DictArray::try_new(codes.clone(), values_u64)?.into_array();
        #[cfg(test)]
        DICT_LENGTH_KERNEL_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Ok(Some(dict_out));
    }

    let Some((dict_vals, mask_scratch_res)) =
        resolve_dict_length_values(&values, len, attempt.as_deref(), ctx)?
    else {
        return Ok(None);
    };
    if dict_vals.len() <= len.saturating_mul(4) {
        let Some(values_u64) =
            build_dict_values_u64_prim(&dict_vals, kind, values_nullable, attempt.as_deref())?
        else {
            return Ok(None);
        };
        drop(dict_vals);
        drop(mask_scratch_res);
        let dict_out = DictArray::try_new(codes.clone(), values_u64)?.into_array();
        #[cfg(test)]
        DICT_LENGTH_KERNEL_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Ok(Some(dict_out));
    }

    gather_dict_lengths_fallback(
        codes,
        dict_vals,
        mask_scratch_res,
        out_nullability,
        kind,
        attempt.as_deref(),
        ctx,
    )
}

/// Parent-execution kernel evaluating `vortex.byte_length` directly over
/// dictionary-encoded string/binary arrays without `VarBinView` row expansion.
#[derive(Default, Debug)]
struct DictByteLengthKernel;

impl vortex::array::kernel::ExecuteParentKernel<vortex::array::arrays::Dict>
    for DictByteLengthKernel
{
    type Parent =
        vortex::array::arrays::scalar_fn::ExactScalarFn<vortex::functions::byte_length::ByteLength>;

    /// Evaluates `vortex.byte_length` over a dictionary array directly from
    /// dictionary length metadata or offsets without expanding rows to `VarBinView`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory admission fails, validity
    /// execution fails, or dictionary code unpacking fails.
    fn execute_parent(
        &self,
        array: vortex::array::ArrayView<'_, vortex::array::arrays::Dict>,
        parent: vortex::array::arrays::scalar_fn::ScalarFnArrayView<
            '_,
            vortex::functions::byte_length::ByteLength,
        >,
        child_idx: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<vortex::array::ArrayRef>> {
        if child_idx != 0 {
            return Ok(None);
        }
        eval_dict_length_kernel(
            array,
            parent.dtype().nullability(),
            DictLengthKind::Byte,
            ctx,
        )
    }
}

/// Parent-execution kernel evaluating `vortex.char_length` directly over
/// dictionary-encoded UTF-8 arrays without `VarBinView` row expansion.
#[derive(Default, Debug)]
struct DictCharLengthKernel;

impl vortex::array::kernel::ExecuteParentKernel<vortex::array::arrays::Dict>
    for DictCharLengthKernel
{
    type Parent =
        vortex::array::arrays::scalar_fn::ExactScalarFn<vortex::functions::char_length::CharLength>;

    /// Evaluates `vortex.char_length` over a UTF-8 dictionary array directly
    /// from dictionary character-length metadata or UTF-8 bytes without
    /// expanding rows to `VarBinView`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory admission fails, validity
    /// execution fails, or dictionary code unpacking fails.
    fn execute_parent(
        &self,
        array: vortex::array::ArrayView<'_, vortex::array::arrays::Dict>,
        parent: vortex::array::arrays::scalar_fn::ScalarFnArrayView<
            '_,
            vortex::functions::char_length::CharLength,
        >,
        child_idx: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<vortex::array::ArrayRef>> {
        if child_idx != 0 {
            return Ok(None);
        }
        eval_dict_length_kernel(
            array,
            parent.dtype().nullability(),
            DictLengthKind::Char,
            ctx,
        )
    }
}

/// Parent-execution kernel evaluating `vortex.byte_length` directly from
/// [`vortex::array::arrays::VarBin`] offsets without converting to `VarBinView`.
#[derive(Default, Debug)]
struct VarBinByteLengthKernel;

/// Pushes adjacent offset differences `w[1] - w[0]` into `out`, returning
/// `false` on any negative or non-monotonic offset pair.
fn push_varbin_offset_diffs<T: Copy>(
    slice: &[T],
    out: &mut Vec<u64>,
    diff: impl Fn(T, T) -> Option<u64>,
) -> bool {
    slice.windows(2).all(|w| {
        let Some(d) = diff(w[1], w[0]) else {
            return false;
        };
        out.push(d);
        true
    })
}

/// Computes `len` byte lengths from adjacent `VarBin` offsets in `offsets_prim`,
/// returning `None` if `offsets_prim` has an unsupported type or non-monotonic
/// offsets.
fn compute_varbin_byte_lengths(
    offsets_prim: &vortex::array::arrays::PrimitiveArray,
    len: usize,
) -> Option<Vec<u64>> {
    use vortex::array::dtype::PType;

    let mut out = Vec::<u64>::with_capacity(len);
    let ok = match offsets_prim.ptype() {
        PType::U32 => push_varbin_offset_diffs(offsets_prim.as_slice::<u32>(), &mut out, |b, a| {
            b.checked_sub(a).map(u64::from)
        }),
        PType::U64 => {
            push_varbin_offset_diffs(offsets_prim.as_slice::<u64>(), &mut out, u64::checked_sub)
        }
        PType::I32 => push_varbin_offset_diffs(offsets_prim.as_slice::<i32>(), &mut out, |b, a| {
            b.checked_sub(a).and_then(|v| u64::try_from(v).ok())
        }),
        PType::I64 => push_varbin_offset_diffs(offsets_prim.as_slice::<i64>(), &mut out, |b, a| {
            b.checked_sub(a).and_then(|v| u64::try_from(v).ok())
        }),
        _ => false,
    };
    ok.then_some(out)
}

impl vortex::array::kernel::ExecuteParentKernel<vortex::array::arrays::VarBin>
    for VarBinByteLengthKernel
{
    type Parent =
        vortex::array::arrays::scalar_fn::ExactScalarFn<vortex::functions::byte_length::ByteLength>;

    /// Evaluates `vortex.byte_length` directly from adjacent `VarBin` offsets
    /// without converting to `VarBinView`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if query memory admission fails, validity
    /// extraction fails, or offset canonicalization fails.
    fn execute_parent(
        &self,
        array: vortex::array::ArrayView<'_, vortex::array::arrays::VarBin>,
        parent: vortex::array::arrays::scalar_fn::ScalarFnArrayView<
            '_,
            vortex::functions::byte_length::ByteLength,
        >,
        child_idx: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<vortex::array::ArrayRef>> {
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::varbin::VarBinArraySlotsExt as _;
        use vortex::array::arrays::{Primitive, PrimitiveArray};
        use vortex::array::dtype::DType;
        use vortex::buffer::Buffer;

        if child_idx != 0 || !matches!(array.dtype(), DType::Utf8(_) | DType::Binary(_)) {
            return Ok(None);
        }
        let len = array.len();
        let validity = array
            .validity()?
            .union_nullability(parent.dtype().nullability());
        if len == 0 {
            return Ok(Some(
                PrimitiveArray::new(Buffer::<u64>::empty(), validity).into_array(),
            ));
        }
        let attempt = attempt_context_from_exec_ctx(ctx);
        let out_bytes = len.saturating_mul(std::mem::size_of::<u64>());
        let reservation = if let Some(ref att) = attempt {
            reserve_execution_before_alloc(
                att,
                "bifrost-vortex-varbin-length-kernel",
                out_bytes,
                "allocating VarBin byte_length kernel output",
            )?
        } else {
            None
        };
        let (offsets_prim, _offsets_scratch_res) =
            if let Some(prim) = array.offsets().as_opt::<Primitive>() {
                (prim.into_owned(), None)
            } else {
                let scratch_res = if let Some(ref att) = attempt {
                    let elem_bytes = match array.offsets().dtype() {
                        DType::Primitive(pt, _) => pt.byte_width(),
                        _ => std::mem::size_of::<u64>(),
                    };
                    reserve_execution_before_alloc(
                        att,
                        "bifrost-vortex-varbin-length-offsets-scratch",
                        len.saturating_add(1).saturating_mul(elem_bytes),
                        "canonicalizing VarBin offsets for byte_length kernel",
                    )?
                } else {
                    None
                };
                (
                    array.offsets().clone().execute::<PrimitiveArray>(ctx)?,
                    scratch_res,
                )
            };
        if offsets_prim.len() != len + 1 {
            return Ok(None);
        }
        let Some(out) = compute_varbin_byte_lengths(&offsets_prim, len) else {
            return Ok(None);
        };
        Ok(Some(
            PrimitiveArray::new(wrap_reserved_u64_buffer(out, reservation), validity).into_array(),
        ))
    }
}

/// Registers zero-expansion `byte_length` and `char_length` parent-execution
/// kernels for `Dict` and `VarBin` arrays on `session`.
fn register_dict_length_kernels(session: &VortexSession) {
    use vortex::array::arrays::{Dict, VarBin};
    use vortex::array::optimizer::kernels::ArrayKernelsExt as _;
    use vortex::array::scalar_fn::ScalarFnVTable as _;
    use vortex::functions::byte_length::ByteLength;
    use vortex::functions::char_length::CharLength;

    let kernels = session.kernels();
    kernels.register_execute_parent_kernel(ByteLength.id(), Dict, DictByteLengthKernel);
    kernels.register_execute_parent_kernel(CharLength.id(), Dict, DictCharLengthKernel);
    kernels.register_execute_parent_kernel(ByteLength.id(), VarBin, VarBinByteLengthKernel);
}
