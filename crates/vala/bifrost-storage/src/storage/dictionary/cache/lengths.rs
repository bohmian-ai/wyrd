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
pub struct ChargedByteLengths {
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
    pub fn from_vec_with_peak(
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
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn is_resident(&self) -> bool {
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
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn uncharged(lengths: Arc<[u32]>) -> Arc<Self> {
        Arc::new(Self {
            lengths,
            charge: std::sync::Mutex::new(ByteLengthsCharge::Uncharged),
        })
    }

    /// Returns the number of dictionary codes covered by this length table.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.lengths.len()
    }

    /// Reports whether this length table covers no dictionary codes.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lengths.is_empty()
    }

    /// Returns the underlying shared `Arc<[u32]>` slice.
    #[inline]
    #[must_use]
    pub fn as_arc(&self) -> &Arc<[u32]> {
        &self.lengths
    }

    /// Returns the underlying immutable `u32` byte-length slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u32] {
        &self.lengths
    }

    /// Returns the byte length at `code`, or `None` if out of bounds.
    #[inline]
    #[must_use]
    pub fn get(&self, code: usize) -> Option<&u32> {
        self.lengths.get(code)
    }
}

/// Converts `lengths` into an `Arc<[u32]>` while pre-admitting the transient
/// copy buffer (`lengths.len() * size_of::<u32>()`) against `reservation` and
/// releasing it once the source vector drops.
///
/// # Errors
///
/// Returns a Vortex error if reserving the transient copy peak exceeds the
/// bound query execution memory pool.
pub fn into_arc_u32_with_peak(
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
