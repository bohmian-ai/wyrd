//! Query-scoped cache of native [`PrefixDelimPattern`] `16 B/code` derived
//! `Fp128` key-image tables keyed by [`DictValuesSlice::identity_key`].

use std::collections::HashMap;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use super::{DictValuesSlice, RADIX_CANCEL_POLL_MASK};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::vortex_engine::dict_eval::{PrefixDelimPattern, extract_prefix_delim_bytes};
use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;

/// Cached per-dictionary [`PrefixDelimPattern`] `16 B/code` derived `Fp128`
/// key-image table built in a single sweep with adjacent-value fingerprint
/// reuse and representative code provenance (zero intermediary canonicalization
/// hash tables).
///
/// Pins `_pin` so the underlying dictionary address cannot suffer ABA reuse
/// while cached, and holds `_reservation` so every allocated byte is
/// continuously accounted for against the query [`MemoryPool`].
pub(crate) struct CachedPrefixDelimDict {
    /// Per-code 128-bit derived key fingerprints (`[fp_lo, fp_hi]`, 16 B/code)
    /// where `fp_lo` matches `LocalByteHasher::with_seed(BYTE_HASHER_SEED)`.
    pub(super) fingerprints: Vec<[u64; 2]>,
    /// Optional per-code validity bitmap (`None` when all dictionary codes are
    /// valid), distinguishing SQL `NULL` codes from valid derived entries.
    pub(super) validity: Option<vortex::buffer::BitBuffer>,
    /// Pinned dictionary backing storage preventing pointer ABA reuse.
    pub(super) _pin: DictValuesSlice,
    /// Continuous memory reservation covering [`Self::fingerprints`],
    /// [`Self::validity`], and pinned `dict_slice.owned_heap_bytes()`.
    pub(super) _reservation: FusedReservation,
    /// Diagnostic count of adjacent-value fingerprint reuses during the
    /// single-pass build.
    #[cfg(test)]
    pub(super) adjacent_reuses: usize,
    /// Diagnostic count of dictionary entries visited during the single-pass
    /// build (proving `entries_visited == dict_len`).
    #[cfg(test)]
    pub(super) entries_visited: usize,
}

impl CachedPrefixDelimDict {
    /// Returns the 128-bit derived key fingerprint `[fp_lo, fp_hi]` for `code`,
    /// or `None` when `code` is out of bounds or SQL `NULL`.
    #[inline]
    #[must_use]
    pub(super) fn fp128(&self, code: u32) -> Option<[u64; 2]> {
        let idx = usize::try_from(code).ok()?;
        let fp = *self.fingerprints.get(idx)?;
        if self.validity.as_ref().is_some_and(|bits| !bits.value(idx)) {
            return None;
        }
        Some(fp)
    }

    /// Returns the number of dictionary codes covered by this key-image table.
    #[cfg(test)]
    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.fingerprints.len()
    }

    /// Returns the number of adjacent-value fingerprint reuses recorded during
    /// the single-pass build.
    #[cfg(test)]
    #[must_use]
    pub(super) fn adjacent_reuses(&self) -> usize {
        self.adjacent_reuses
    }

    /// Returns the number of dictionary entries visited during the single-pass
    /// build.
    #[cfg(test)]
    #[must_use]
    pub(super) fn entries_visited(&self) -> usize {
        self.entries_visited
    }
}

/// Per-dictionary single-flight slot inside [`DerivedDictKeyCache`].
///
/// Concurrent misses for the same dictionary identity serialize on
/// [`Self::build_gate`] so only one worker builds and hashes the derived table,
/// while subsequent reads hit [`Self::ready`] lock-free without touching the
/// build gate.
pub(super) struct PrefixDelimCacheSlot {
    /// Published cached dictionary once built (lock-free read on hits).
    pub(super) ready: OnceLock<Arc<CachedPrefixDelimDict>>,
    /// Single-flight gate ensuring at most one concurrent builder per key.
    build_gate: Mutex<()>,
}

impl PrefixDelimCacheSlot {
    /// Creates an empty single-flight cache slot.
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            ready: OnceLock::new(),
            build_gate: Mutex::new(()),
        }
    }
}

/// Map of single-flight slots paired with its continuous cache-level
/// [`FusedReservation`].
pub(super) struct DerivedDictKeyCacheMap {
    /// Map from `DictValuesSlice::identity_key()` to its single-flight slot.
    pub(super) slots: HashMap<(u8, usize, usize), Arc<PrefixDelimCacheSlot>>,
    /// Continuous memory reservation covering [`Self::slots`] capacity and all
    /// inserted [`PrefixDelimCacheSlot`] allocations.
    map_res: FusedReservation,
}

impl DerivedDictKeyCacheMap {
    /// Estimates bytes required for `self.slots` plus `extra_slots` new
    /// [`PrefixDelimCacheSlot`] entries, conservatively accounting for
    /// `HashMap` capacity doubling and power-of-two bucket/control-byte
    /// overhead when `self.slots.len() + extra_slots > self.slots.capacity()`.
    #[inline]
    #[must_use]
    fn estimated_bytes(&self, extra_slots: usize) -> usize {
        let next_len = self.slots.len().saturating_add(extra_slots);
        let cur_cap = self.slots.capacity();
        let next_cap = if extra_slots > 0 && next_len > cur_cap {
            cur_cap.max(4).saturating_mul(2).max(next_len)
        } else {
            cur_cap.max(next_len)
        };
        let table_buckets = if next_cap == 0 {
            0
        } else {
            next_cap.saturating_mul(8).div_ceil(7).next_power_of_two()
        };
        let entry_stride =
            size_of::<((u8, usize, usize), Arc<PrefixDelimCacheSlot>)>().saturating_add(1);
        table_buckets
            .saturating_mul(entry_stride)
            .saturating_add(next_len.saturating_mul(size_of::<PrefixDelimCacheSlot>()))
    }
}

/// Mutable accumulation state for building a single [`CachedPrefixDelimDict`]
/// in one sweep over dictionary codes.
struct PrefixDelimBuildState {
    /// Output per-code 128-bit fingerprints.
    fingerprints: Vec<[u64; 2]>,
    /// Lazy validity bitmap allocated only if a SQL `NULL` code is encountered.
    validity_builder: Option<vortex::buffer::BitBufferMut>,
    /// Total dictionary length.
    dict_len: usize,
    /// Whether values may contain trailing newlines requiring newline checks.
    check_tail_newline: bool,
    /// Diagnostic count of adjacent-value fingerprint reuses.
    #[cfg(test)]
    adjacent_reuses: usize,
    /// Diagnostic count of dictionary entries visited.
    #[cfg(test)]
    entries_visited: usize,
}

impl PrefixDelimBuildState {
    /// Marks `idx` as SQL `NULL` in the lazy validity bitmap and pushes a zero
    /// fingerprint placeholder.
    #[inline]
    fn push_null(&mut self, idx: usize) {
        let dict_len = self.dict_len;
        let bits = self.validity_builder.get_or_insert_with(|| {
            let mut b = vortex::buffer::BitBufferMut::new_set(dict_len);
            b.unset(idx);
            b
        });
        bits.unset(idx);
        self.fingerprints.push([0_u64, 0_u64]);
    }
}

/// Reusable adjacent-value buffer for streaming front-coded dictionary entries
/// with exact memory-pool pre-admission.
struct StreamedPrevDerivedBuf {
    /// Previously extracted derived key bytes.
    bytes: Vec<u8>,
    /// Fingerprint of [`Self::bytes`] when valid.
    fp: Option<[u64; 2]>,
    /// Continuous memory reservation covering [`Self::bytes`] capacity.
    reservation: FusedReservation,
}

impl StreamedPrevDerivedBuf {
    /// Creates an empty buffer backed by `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            bytes: Vec::new(),
            fp: None,
            reservation: FusedReservation::new("FusedDictGroupExec[derived_prev_scratch]", pool),
        }
    }

    /// Clears the cached adjacent value and fingerprint after a `NULL` code.
    #[inline]
    fn clear(&mut self) {
        self.fp = None;
        self.bytes.clear();
    }

    /// Returns the fingerprint for `out_slice`, reusing the adjacent value's
    /// fingerprint on byte match or growing the buffer with pre-admission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `self.reservation`
    /// or the allocator refuses buffer growth.
    fn resolve_or_update(&mut self, out_slice: &[u8]) -> DataFusionResult<(bool, [u64; 2])> {
        if let Some(pfp) = self.fp
            && self.bytes.as_slice() == out_slice
        {
            return Ok((true, pfp));
        }
        let computed = crate::oracle::vortex_scan::fp128_bytes(out_slice);
        if out_slice.len() > self.bytes.capacity() {
            let old_cap = self.bytes.capacity();
            let next_cap = out_slice.len().next_power_of_two();
            // Admit full `old + next` reallocation overlap BEFORE growing.
            if self
                .reservation
                .sync_exact(old_cap.saturating_add(next_cap))
                .is_err()
            {
                return Err(DataFusionError::ResourcesExhausted(
                    "memory pool exhausted growing derived adjacent-value buffer".to_owned(),
                ));
            }
            if self
                .bytes
                .try_reserve_exact(next_cap.saturating_sub(self.bytes.len()))
                .is_err()
            {
                let _ = self.reservation.sync_exact(old_cap);
                return Err(DataFusionError::ResourcesExhausted(
                    "allocator refused derived adjacent-value buffer".to_owned(),
                ));
            }
            let _ = self.reservation.sync_exact(self.bytes.capacity());
        }
        self.bytes.clear();
        self.bytes.extend_from_slice(out_slice);
        self.fp = Some(computed);
        Ok((false, computed))
    }
}

/// Query-scoped shared cache of native [`PrefixDelimPattern`] dictionary
/// evaluations keyed by [`DictValuesSlice::identity_key`].
///
/// Ensures each shared dictionary's URL host extraction and 64-bit hashing is
/// computed at most once across all worker flushes in the query (even under
/// concurrent misses via per-key single-flight coordination), while
/// pre-admitting map/slot storage, cache entries, and pinned `DictValuesSlice`
/// heap bytes against `pool` and gracefully skipping caching (falling back to
/// zero-copy uncached extraction) when `pool` headroom is tight.
pub(crate) struct DerivedDictKeyCache {
    /// Query memory pool governing cache entry pre-admission.
    pool: Arc<dyn MemoryPool>,
    /// RwLock-protected map of single-flight slots and its cache-level
    /// reservation.
    pub(super) entries: RwLock<DerivedDictKeyCacheMap>,
    /// Diagnostic count of cross-flush / cross-worker cache hits.
    #[cfg(test)]
    hits: AtomicUsize,
    /// Diagnostic count of cache misses that populated a new dictionary entry.
    #[cfg(test)]
    misses: AtomicUsize,
}

impl DerivedDictKeyCache {
    /// Creates an empty query-scoped [`DerivedDictKeyCache`] backed by `pool`.
    #[must_use]
    pub(crate) fn new(pool: Arc<dyn MemoryPool>) -> Self {
        let map_res = FusedReservation::new("FusedDictGroupExec[derived_key_cache_map]", &pool);
        Self {
            pool,
            entries: RwLock::new(DerivedDictKeyCacheMap {
                slots: HashMap::new(),
                map_res,
            }),
            #[cfg(test)]
            hits: AtomicUsize::new(0),
            #[cfg(test)]
            misses: AtomicUsize::new(0),
        }
    }

    /// Returns `(hits, misses)` recorded by this cache (for unit tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn hit_miss_counts(&self) -> (usize, usize) {
        (
            self.hits.load(AtomicOrdering::Relaxed),
            self.misses.load(AtomicOrdering::Relaxed),
        )
    }

    /// Looks up an already-built [`CachedPrefixDelimDict`] by dictionary
    /// identity without populating on miss.
    pub(super) fn get_if_cached(
        &self,
        key: (u8, usize, usize),
    ) -> Option<Arc<CachedPrefixDelimDict>> {
        let guard = self.entries.read().ok()?;
        let slot = guard.slots.get(&key)?;
        let found = slot.ready.get().map(Arc::clone);
        #[cfg(test)]
        if found.is_some() {
            self.hits.fetch_add(1, AtomicOrdering::Relaxed);
        }
        found
    }

    /// Obtains or inserts the per-key single-flight slot under a brief write
    /// lock, pre-admitting map + slot storage BEFORE inserting on miss.
    fn acquire_slot(&self, key: (u8, usize, usize)) -> Option<Arc<PrefixDelimCacheSlot>> {
        let mut guard = self.entries.write().ok()?;
        if let Some(existing_slot) = guard.slots.get(&key) {
            return Some(Arc::clone(existing_slot));
        }
        let target_map_bytes = guard.estimated_bytes(1);
        if guard.map_res.sync_exact(target_map_bytes).is_err() {
            return None;
        }
        let new_slot = Arc::new(PrefixDelimCacheSlot::new());
        guard.slots.insert(key, Arc::clone(&new_slot));
        let exact_map_bytes = guard.estimated_bytes(0);
        if guard.map_res.sync_exact(exact_map_bytes).is_err() {
            guard.slots.remove(&key);
            let shrunk_bytes = guard.estimated_bytes(0);
            let _ = guard.map_res.sync_exact(shrunk_bytes);
            return None;
        }
        Some(new_slot)
    }

    /// Streams front-coded dictionary entries into `state` with an
    /// `O(max_derived_len)` adjacent-value buffer and zero full `FlatDict`
    /// expansion.
    ///
    /// Returns `Ok(true)` on completion or `Ok(false)` when memory-pool
    /// exhaustion requires falling back to uncached extraction.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates non-OOM dictionary streaming errors.
    fn populate_front_coded_fingerprints(
        &self,
        fp_entry: &CachedFrontCodedFingerprintsEntry,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
        state: &mut PrefixDelimBuildState,
    ) -> DataFusionResult<bool> {
        let mut prev = StreamedPrevDerivedBuf::new(&self.pool);
        let stream_res =
            fp_entry.visit_entries_streamed(Some(&self.pool), cancel, |code, opt_bytes| {
                let idx = code as usize;
                #[cfg(test)]
                {
                    state.entries_visited = state.entries_visited.saturating_add(1);
                }
                let Some(bytes) = opt_bytes else {
                    state.push_null(idx);
                    prev.clear();
                    return Ok(());
                };
                let (out_slice, _) =
                    extract_prefix_delim_bytes(bytes, pattern, state.check_tail_newline);
                let (reused, fp) = prev.resolve_or_update(out_slice)?;
                #[cfg(test)]
                if reused {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
                #[cfg(not(test))]
                let _ = reused;
                state.fingerprints.push(fp);
                Ok(())
            });
        drop(prev);
        match stream_res {
            Ok(()) => Ok(true),
            Err(DataFusionError::ResourcesExhausted(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Sweeps a flat or `VarBinView` dictionary slice in one pass into `state`,
    /// reusing adjacent prefix matches when the dictionary is sorted.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    fn populate_slice_fingerprints(
        dict_slice: &DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
        state: &mut PrefixDelimBuildState,
    ) -> DataFusionResult<()> {
        let is_sorted = dict_slice.is_sorted();
        let mut prev_match: Option<(&[u8], [u64; 2])> = None;
        let mut prev_out: Option<(&[u8], [u64; 2])> = None;
        for idx in 0..state.dict_len {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            #[cfg(test)]
            {
                state.entries_visited = state.entries_visited.saturating_add(1);
            }
            let code = u32::try_from(idx).expect("dictionary code fits in u32");
            let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                state.push_null(idx);
                prev_match = None;
                prev_out = None;
                continue;
            };
            if is_sorted
                && let Some((prefix_bytes, prev_fp)) = prev_match
                && bytes.starts_with(prefix_bytes)
                && (!state.check_tail_newline || !bytes[prefix_bytes.len()..].contains(&b'\n'))
            {
                state.fingerprints.push(prev_fp);
                #[cfg(test)]
                {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
                continue;
            }
            let (out_slice, matched_span) =
                extract_prefix_delim_bytes(bytes, pattern, state.check_tail_newline);
            let fp = if let Some((p_out, p_fp)) = prev_out
                && p_out == out_slice
            {
                #[cfg(test)]
                {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
                p_fp
            } else {
                let computed = crate::oracle::vortex_scan::fp128_bytes(out_slice);
                prev_out = Some((out_slice, computed));
                computed
            };
            state.fingerprints.push(fp);
            prev_match = if is_sorted && let Some((_, slash_pos)) = matched_span {
                Some((&bytes[..=slash_pos], fp))
            } else {
                None
            };
        }
        Ok(())
    }

    /// Returns the cached [`CachedPrefixDelimDict`] for `dict_slice`,
    /// coordinating concurrent misses per `identity_key()` via a single-flight
    /// slot so only one worker builds and hashes the table.
    ///
    /// Pre-admits map/slot storage on the cache-level `map_res` BEFORE
    /// inserting a new slot, and charges `entries` capacity plus pinned
    /// `dict_slice.owned_heap_bytes()` on `CachedPrefixDelimDict._reservation`
    /// for the full cache lifetime. Returns `Ok(None)` without error if
    /// `self.pool` cannot admit either reservation so callers fall back
    /// seamlessly to uncached zero-copy per-code extraction.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    pub(super) fn get_or_build_prefix_delim(
        &self,
        dict_slice: &DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Option<Arc<CachedPrefixDelimDict>>> {
        let key = dict_slice.identity_key();
        if let Some(cached) = self.get_if_cached(key) {
            return Ok(Some(cached));
        }

        let Some(slot) = self.acquire_slot(key) else {
            return Ok(None);
        };

        // Serialize concurrent misses for the same dictionary identity so only
        // one worker builds/hashes while peers wait and reuse the published Arc.
        let Ok(_build_guard) = slot.build_gate.lock() else {
            return Ok(None);
        };
        if let Some(existing) = slot.ready.get() {
            #[cfg(test)]
            self.hits.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(Some(Arc::clone(existing)));
        }

        let dict_len = dict_slice.len();
        let validity_max_bytes = dict_len.div_ceil(8);
        let alloc_bytes = dict_len
            .saturating_mul(size_of::<[u64; 2]>())
            .saturating_add(validity_max_bytes)
            .saturating_add(dict_slice.owned_heap_bytes());
        let mut reservation =
            FusedReservation::new("FusedDictGroupExec[derived_key_cache]", &self.pool);
        if reservation.sync_exact(alloc_bytes).is_err() {
            return Ok(None);
        }
        let mut fingerprints: Vec<[u64; 2]> = Vec::new();
        if fingerprints.try_reserve_exact(dict_len).is_err() {
            return Ok(None);
        }

        let check_tail_newline = match dict_slice {
            DictValuesSlice::Flat(retained) => retained.flat().bytes.contains(&b'\n'),
            DictValuesSlice::VarBinView { .. } | DictValuesSlice::FrontCodedFingerprints(_) => true,
        };
        let mut state = PrefixDelimBuildState {
            fingerprints,
            validity_builder: None,
            dict_len,
            check_tail_newline,
            #[cfg(test)]
            adjacent_reuses: 0,
            #[cfg(test)]
            entries_visited: 0,
        };

        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
            if !self.populate_front_coded_fingerprints(fp_entry, pattern, cancel, &mut state)? {
                return Ok(None);
            }
        } else {
            Self::populate_slice_fingerprints(dict_slice, pattern, cancel, &mut state)?;
        }

        let validity = state
            .validity_builder
            .map(vortex::buffer::BitBufferMut::freeze);
        let actual_validity_bytes = validity.as_ref().map_or(0, |_| dict_len.div_ceil(8));
        let exact_bytes = state
            .fingerprints
            .capacity()
            .saturating_mul(size_of::<[u64; 2]>())
            .saturating_add(actual_validity_bytes)
            .saturating_add(dict_slice.owned_heap_bytes());
        if reservation.sync_exact(exact_bytes).is_err() {
            return Ok(None);
        }

        let built = Arc::new(CachedPrefixDelimDict {
            fingerprints: state.fingerprints,
            validity,
            _pin: dict_slice.clone(),
            _reservation: reservation,
            #[cfg(test)]
            adjacent_reuses: state.adjacent_reuses,
            #[cfg(test)]
            entries_visited: state.entries_visited,
        });
        let _ = slot.ready.set(Arc::clone(&built));
        #[cfg(test)]
        self.misses.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Some(built))
    }
}
