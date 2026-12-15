//! Native [`PrefixDelimPattern`] direct segment-local live-code folding and
//! query-scoped [`DerivedDictKeyCache`] `16 B/code` key-image tables.

#[cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
#[cfg(test)]
use std::sync::{Mutex, OnceLock, RwLock};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use tokio_util::sync::CancellationToken;

use super::{
    COMPACT_DERIVED_INLINE_MAX, CompactDerivedRep, DerivedFpGroupKeys, DerivedFpRep,
    DerivedRepResolveScratch, DictGroupAccumulator, DictGroupAggKind, DictRegistry,
    DictValuesSlice, IncomingDerivedRep, LEN_MINMAX_EMPTY, NATIVE_DERIVED_RUN_BATCH,
    RADIX_CANCEL_POLL_MASK, SliceCodeCounter, utf8_char_len,
};
use crate::oracle::fused::keys::strings::BYTE_HASHER_SEED;
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::hash_partition::table_hash;
use crate::oracle::vortex_engine::dict_eval::{PrefixDelimPattern, extract_prefix_delim_bytes};
use crate::oracle::vortex_scan::CachedFrontCodedFingerprintsEntry;

/// Test-only counter tracking full-payload flat-dictionary newline scans inside
/// [`DictGroupAccumulator::consume_native_prefix_delim_direct_borrowed`].
#[cfg(test)]
static FLAT_FULL_NEWLINE_SCANS: AtomicUsize = AtomicUsize::new(0);

/// Resets the test-only full-payload flat-dictionary newline scan counter.
#[cfg(test)]
pub(super) fn reset_flat_full_newline_scans() {
    FLAT_FULL_NEWLINE_SCANS.store(0, AtomicOrdering::Relaxed);
}

/// Returns the number of full-payload flat-dictionary newline scans executed
/// since the last [`reset_flat_full_newline_scans`].
#[cfg(test)]
#[must_use]
pub(super) fn flat_full_newline_scans() -> usize {
    FLAT_FULL_NEWLINE_SCANS.load(AtomicOrdering::Relaxed)
}

/// Independent secondary 64-bit hash seed matching
/// `crate::oracle::vortex_scan::fp128_bytes` so callers that already computed
/// `fp_lo` compute only the secondary half without hashing the primary seed
/// twice.
pub(super) const DERIVED_FP128_SECONDARY_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Pairs an already-computed primary 64-bit hash `fp_lo` with the secondary
/// 64-bit fingerprint half for `bytes`, avoiding duplicate primary hashing.
#[inline]
#[must_use]
pub(super) fn fp128_with_primary(
    fp_lo: u64,
    secondary: &LocalByteHasher,
    bytes: &[u8],
) -> [u64; 2] {
    [fp_lo, secondary.hash_bytes(bytes)]
}

/// Bundled derived key input for [`DerivedFpGroupKeys::intern_derived_bytes_fast`].
pub(super) struct FastDerivedKey<'a> {
    /// Precomputed primary 64-bit hash (`LocalByteHasher::with_seed(BYTE_HASHER_SEED)`).
    pub(super) fp_lo: u64,
    /// Borrowed exact derived key bytes.
    pub(super) bytes: &'a [u8],
    /// Dictionary-code or NULL representative provenance.
    pub(super) rep: DerivedFpRep,
}

impl DerivedFpGroupKeys {
    /// Fast single-hash interning for a live segment-local derived key slice
    /// whose primary 64-bit hash `key.fp_lo` is already computed.
    ///
    /// On hits against cached inline/arena/owned representatives, matches
    /// directly by `fp_lo` + exact bytes without computing the secondary
    /// fingerprint half or reading any dictionary. On misses (new group,
    /// unresolved/prefix-only candidate, or hash collision), computes only the
    /// secondary 64-bit half (reusing `fp_lo`) and delegates to
    /// [`Self::intern_rep_with_hint`] with `bytes: Some(key.bytes)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if group count exceeds
    /// `u32::MAX`, or propagates dictionary resolution errors.
    pub(super) fn intern_derived_bytes_fast(
        &mut self,
        key: FastDerivedKey<'_>,
        secondary: &LocalByteHasher,
        registry: &DictRegistry,
        scratch: &mut DerivedRepResolveScratch,
        allow_rep_arena_grow: bool,
    ) -> DataFusionResult<(usize, bool)> {
        if key.rep == DerivedFpRep::Null {
            return Ok(self.intern_null());
        }
        let th = table_hash(key.fp_lo);
        if let Some(&gid) = self.table.find(th, |&cand| {
            let idx = cand as usize;
            self.fps[idx][0] == key.fp_lo && self.cached_bytes_of(idx) == Some(key.bytes)
        }) {
            return Ok((gid as usize, false));
        }
        let fp = fp128_with_primary(key.fp_lo, secondary, key.bytes);
        self.intern_rep_with_hint(
            IncomingDerivedRep {
                fp,
                rep: key.rep,
                compact: CompactDerivedRep::Unresolved,
                bytes: Some(key.bytes),
            },
            registry,
            scratch,
            allow_rep_arena_grow,
        )
    }
}

/// Cached per-dictionary [`PrefixDelimPattern`] `16 B/code` derived `Fp128`
/// key-image table built in a single sweep with adjacent-value fingerprint
/// reuse and representative code provenance (zero intermediary canonicalization
/// hash tables).
///
/// Pins `_pin` so the underlying dictionary address cannot suffer ABA reuse
/// while cached, and holds `_reservation` so every allocated byte is
/// continuously accounted for against the query [`MemoryPool`].
#[cfg(test)]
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
    pub(super) adjacent_reuses: usize,
    /// Diagnostic count of dictionary entries visited during the single-pass
    /// build (proving `entries_visited == dict_len`).
    pub(super) entries_visited: usize,
}

#[cfg(test)]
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
    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.fingerprints.len()
    }

    /// Returns the number of adjacent-value fingerprint reuses recorded during
    /// the single-pass build.
    #[must_use]
    pub(super) fn adjacent_reuses(&self) -> usize {
        self.adjacent_reuses
    }

    /// Returns the number of dictionary entries visited during the single-pass
    /// build.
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
#[cfg(test)]
pub(super) struct PrefixDelimCacheSlot {
    /// Published cached dictionary once built (lock-free read on hits).
    pub(super) ready: OnceLock<Arc<CachedPrefixDelimDict>>,
    /// Single-flight gate ensuring at most one concurrent builder per key.
    build_gate: Mutex<()>,
}

#[cfg(test)]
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
#[cfg(test)]
pub(super) struct DerivedDictKeyCacheMap {
    /// Map from `DictValuesSlice::identity_key()` to its single-flight slot.
    pub(super) slots: HashMap<(u8, usize, usize), Arc<PrefixDelimCacheSlot>>,
    /// Continuous memory reservation covering [`Self::slots`] capacity and all
    /// inserted [`PrefixDelimCacheSlot`] allocations.
    map_res: FusedReservation,
}

#[cfg(test)]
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
#[cfg(test)]
struct PrefixDelimBuildState {
    /// Output per-code 128-bit fingerprints.
    fingerprints: Vec<[u64; 2]>,
    /// Lazy validity bitmap allocated only if a SQL `NULL` code is encountered.
    validity_builder: Option<vortex::buffer::BitBufferMut>,
    /// Total dictionary length.
    dict_len: usize,
    /// Whether values may contain trailing newlines requiring newline checks.
    check_tail_newline: bool,
    /// Primary 64-bit hasher (`BYTE_HASHER_SEED`).
    primary_hasher: LocalByteHasher,
    /// Secondary 64-bit hasher (`DERIVED_FP128_SECONDARY_SEED`).
    secondary_hasher: LocalByteHasher,
    /// Diagnostic count of adjacent-value fingerprint reuses.
    #[cfg(test)]
    adjacent_reuses: usize,
    /// Diagnostic count of dictionary entries visited.
    #[cfg(test)]
    entries_visited: usize,
}

#[cfg(test)]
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

    /// Computes `[fp_lo, fp_hi]` once using the state's seeded primary and
    /// secondary hashers.
    #[inline]
    fn hash_fp128(&self, bytes: &[u8]) -> [u64; 2] {
        [
            self.primary_hasher.hash_bytes(bytes),
            self.secondary_hasher.hash_bytes(bytes),
        ]
    }
}

/// Reusable adjacent-value buffer for streaming front-coded dictionary entries
/// with exact memory-pool pre-admission.
#[cfg(test)]
struct StreamedPrevDerivedBuf {
    /// Previously extracted derived key bytes.
    bytes: Vec<u8>,
    /// Fingerprint of [`Self::bytes`] when valid.
    fp: Option<[u64; 2]>,
    /// Continuous memory reservation covering [`Self::bytes`] capacity.
    reservation: FusedReservation,
}

#[cfg(test)]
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

    /// Returns `(reused, fp)` for `out_slice`, reusing the adjacent value's
    /// fingerprint on byte match or hashing once and growing the buffer with
    /// replacement-peak pre-admission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `self.reservation`
    /// or the allocator refuses buffer growth.
    fn resolve_or_update(
        &mut self,
        out_slice: &[u8],
        state: &PrefixDelimBuildState,
    ) -> DataFusionResult<(bool, [u64; 2])> {
        if let Some(pfp) = self.fp
            && self.bytes.as_slice() == out_slice
        {
            return Ok((true, pfp));
        }
        let computed = state.hash_fp128(out_slice);
        if out_slice.len() > self.bytes.capacity() {
            let old_cap = self.bytes.capacity();
            let next_cap = out_slice.len().next_power_of_two();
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
/// Pre-admits map/slot storage, cache entries, and pinned `DictValuesSlice`
/// heap bytes against `pool`, degrading gracefully to zero-copy uncached
/// direct folding when `pool` headroom is tight.
pub(crate) struct DerivedDictKeyCache {
    /// Query memory pool governing streamed direct-fold staging admission.
    pub(super) pool: Arc<dyn MemoryPool>,
    /// Test-only RwLock-protected map of single-flight slots and its
    /// cache-level reservation.
    #[cfg(test)]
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
        #[cfg(test)]
        let map_res = FusedReservation::new("FusedDictGroupExec[derived_key_cache_map]", &pool);
        Self {
            pool,
            #[cfg(test)]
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
    #[cfg(test)]
    pub(super) fn get_if_cached(
        &self,
        key: (u8, usize, usize),
    ) -> Option<Arc<CachedPrefixDelimDict>> {
        let guard = self.entries.read().ok()?;
        let slot = guard.slots.get(&key)?;
        let dict = slot.ready.get().map(Arc::clone)?;
        self.hits.fetch_add(1, AtomicOrdering::Relaxed);
        Some(dict)
    }

    /// Obtains or inserts the per-key single-flight slot under a brief write
    /// lock, pre-admitting map + slot storage BEFORE inserting on miss.
    #[cfg(test)]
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
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates non-OOM dictionary streaming errors.
    #[cfg(test)]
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
                state.entries_visited = state.entries_visited.saturating_add(1);
                let Some(bytes) = opt_bytes else {
                    state.push_null(idx);
                    prev.clear();
                    return Ok(());
                };
                let (out_slice, _) =
                    extract_prefix_delim_bytes(bytes, pattern, state.check_tail_newline);
                let (reused, fp) = prev.resolve_or_update(out_slice, state)?;
                if reused {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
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
    /// reusing adjacent prefix matches and output slices.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    #[cfg(test)]
    fn populate_slice_fingerprints(
        dict_slice: &DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
        state: &mut PrefixDelimBuildState,
    ) -> DataFusionResult<()> {
        let mut prev_match: Option<(&[u8], [u64; 2])> = None;
        let mut prev_out: Option<(&[u8], [u64; 2])> = None;
        for idx in 0..state.dict_len {
            if (idx & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            state.entries_visited = state.entries_visited.saturating_add(1);
            let code = u32::try_from(idx).expect("dictionary code fits in u32");
            let Some(bytes) = dict_slice.get_opt_bytes(code)? else {
                state.push_null(idx);
                prev_match = None;
                prev_out = None;
                continue;
            };
            if let Some((prefix_bytes, prev_fp)) = prev_match
                && bytes.starts_with(prefix_bytes)
                && (!state.check_tail_newline || !bytes[prefix_bytes.len()..].contains(&b'\n'))
            {
                state.fingerprints.push(prev_fp);
                state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                continue;
            }
            let (out_slice, matched_span) =
                extract_prefix_delim_bytes(bytes, pattern, state.check_tail_newline);
            let fp = if let Some((p_out, p_fp)) = prev_out
                && p_out == out_slice
            {
                state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                p_fp
            } else {
                let computed = state.hash_fp128(out_slice);
                prev_out = Some((out_slice, computed));
                computed
            };
            state.fingerprints.push(fp);
            prev_match = matched_span.map(|(_, slash_pos)| (&bytes[..=slash_pos], fp));
        }
        Ok(())
    }

    /// Builds a fresh cached `16 B/code` fingerprint table for `dict_slice`
    /// under the per-slot build lock.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    #[cfg(test)]
    fn build_prefix_delim_entry(
        &self,
        dict_slice: &DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Option<Arc<CachedPrefixDelimDict>>> {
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
            primary_hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            secondary_hasher: LocalByteHasher::with_seed(DERIVED_FP128_SECONDARY_SEED),
            adjacent_reuses: 0,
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

        Ok(Some(Arc::new(CachedPrefixDelimDict {
            fingerprints: state.fingerprints,
            validity,
            _pin: dict_slice.clone(),
            _reservation: reservation,
            adjacent_reuses: state.adjacent_reuses,
            entries_visited: state.entries_visited,
        })))
    }

    /// Returns the cached [`CachedPrefixDelimDict`] for `dict_slice`,
    /// coordinating concurrent misses per `identity_key()` via a single-flight
    /// slot so only one worker builds and hashes the table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    #[cfg(test)]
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

        let Ok(_build_guard) = slot.build_gate.lock() else {
            return Ok(None);
        };
        if let Some(existing) = slot.ready.get() {
            self.hits.fetch_add(1, AtomicOrdering::Relaxed);
            return Ok(Some(Arc::clone(existing)));
        }

        let Some(built) = self.build_prefix_delim_entry(dict_slice, pattern, cancel)? else {
            return Ok(None);
        };
        let _ = slot.ready.set(Arc::clone(&built));
        self.misses.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Some(built))
    }
}

/// Replaces `buf` with `src`, pre-admitting any capacity growth (including
/// temporary old+new reallocation overlap) against `buf_res` alongside
/// `sibling_cap` before allocating, then settling `buf_res` to exact retained
/// capacity (`sibling_cap + buf.capacity()`).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `buf_res` rejects the
/// replacement-peak bytes or heap allocation fails, leaving `buf` intact and
/// `buf_res` reconciled to actual retained capacity.
pub(super) fn replace_admitted_byte_buf(
    buf: &mut Vec<u8>,
    src: &[u8],
    sibling_cap: usize,
    buf_res: &mut Option<FusedReservation>,
) -> DataFusionResult<()> {
    let old_cap = buf.capacity();
    if src.len() <= old_cap {
        buf.clear();
        buf.extend_from_slice(src);
        return Ok(());
    }
    let Some(res) = buf_res.as_mut() else {
        buf.clear();
        buf.extend_from_slice(src);
        return Ok(());
    };
    let geo_cap = old_cap.saturating_mul(2).max(src.len());
    let target_cap = if let Some(peak) = sibling_cap
        .checked_add(old_cap)
        .and_then(|v| v.checked_add(geo_cap))
        && res.sync_exact(peak).is_ok()
    {
        geo_cap
    } else {
        let exact_peak = sibling_cap
            .checked_add(old_cap)
            .and_then(|v| v.checked_add(src.len()))
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "derived-key comparison buffer byte overflow for len={}",
                    src.len()
                ))
            })?;
        res.sync_exact(exact_peak)?;
        src.len()
    };

    let mut next: Vec<u8> = Vec::new();
    if let Err(err) = next.try_reserve_exact(target_cap) {
        let _ = res.sync_exact(sibling_cap.saturating_add(old_cap));
        return Err(DataFusionError::ResourcesExhausted(format!(
            "derived-key comparison buffer allocation failed: {err}"
        )));
    }
    next.extend_from_slice(src);
    *buf = next;
    res.sync_exact(sibling_cap.saturating_add(buf.capacity()))
}

/// Compact bitflag demand mask for one direct single-pass segment-local derived
/// fold.
#[derive(Clone, Copy)]
struct DirectFoldDemand(u8);

impl DirectFoldDemand {
    /// Bit flag indicating original byte lengths are demanded.
    const BYTE_LEN: u8 = 1 << 0;
    /// Bit flag indicating original UTF-8 character lengths are demanded.
    const CHAR_LEN: u8 = 1 << 1;
    /// Bit flag indicating `MIN(col)` extrema are demanded.
    const MIN_EXT: u8 = 1 << 2;
    /// Bit flag indicating `MAX(col)` extrema are demanded.
    const MAX_EXT: u8 = 1 << 3;
    /// Bit flag indicating dictionary codes are strictly lexically sorted.
    const IS_SORTED: u8 = 1 << 4;

    /// Builds a demand summary from `acc` and `dict_slice`.
    #[inline]
    fn from_acc(acc: &DictGroupAccumulator, dict_slice: &DictValuesSlice) -> Self {
        let mut bits = 0_u8;
        if acc.has_byte_len_agg {
            bits |= Self::BYTE_LEN;
        }
        if acc.has_char_len_agg {
            bits |= Self::CHAR_LEN;
        }
        for kind in &acc.aggs {
            match kind {
                DictGroupAggKind::MinSameCol { .. } => bits |= Self::MIN_EXT,
                DictGroupAggKind::MaxSameCol { .. } => bits |= Self::MAX_EXT,
                _ => {}
            }
        }
        if dict_slice.is_sorted() {
            bits |= Self::IS_SORTED;
        }
        Self(bits)
    }

    /// Returns whether any aggregate requires original byte lengths.
    #[inline]
    const fn byte_len(self) -> bool {
        (self.0 & Self::BYTE_LEN) != 0
    }

    /// Returns whether any aggregate requires original UTF-8 character lengths.
    #[inline]
    const fn char_len(self) -> bool {
        (self.0 & Self::CHAR_LEN) != 0
    }

    /// Returns whether any aggregate tracks `MIN(col)`.
    #[inline]
    const fn min_ext(self) -> bool {
        (self.0 & Self::MIN_EXT) != 0
    }

    /// Returns whether any aggregate tracks `MAX(col)`.
    #[inline]
    const fn max_ext(self) -> bool {
        (self.0 & Self::MAX_EXT) != 0
    }

    /// Returns whether dictionary codes are strictly lexically sorted.
    #[inline]
    const fn is_sorted(self) -> bool {
        (self.0 & Self::IS_SORTED) != 0
    }

    /// Returns whether any length metric is demanded.
    #[inline]
    const fn any_length(self) -> bool {
        (self.0 & (Self::BYTE_LEN | Self::CHAR_LEN)) != 0
    }
}

/// One collapsed run of adjacent equal derived keys borrowed directly from a
/// `Flat` or `VarBinView` dictionary slice, ready to flush into
/// [`DictGroupAccumulator`] with zero intermediate local-group tables.
#[derive(Clone, Copy)]
struct DirectBorrowedRun<'a> {
    /// Primary 64-bit hash (`LocalByteHasher::with_seed(BYTE_HASHER_SEED)`).
    fp_lo: u64,
    /// Borrowed exact derived key bytes (zero-copy into the dictionary).
    out_slice: &'a [u8],
    /// Representative dictionary code for this run.
    rep_code: u32,
    /// Weighted row count summed across all codes in the run.
    count: u64,
    /// Minimum original-value dictionary code in the run.
    min_code: u32,
    /// Maximum original-value dictionary code in the run.
    max_code: u32,
    /// Weighted sum of original byte lengths (`sum(blen * freq)`).
    byte_sum: u128,
    /// Minimum original byte length in the run (`LEN_MINMAX_EMPTY` if none).
    byte_min: u64,
    /// Maximum original byte length in the run.
    byte_max: u64,
    /// Weighted sum of original UTF-8 char lengths (`sum(clen * freq)`).
    char_sum: u128,
    /// Minimum original UTF-8 char length in the run (`LEN_MINMAX_EMPTY` if none).
    char_min: u64,
    /// Maximum original UTF-8 char length in the run.
    char_max: u64,
}

impl DirectBorrowedRun<'_> {
    /// Empty placeholder for stack-buffered run batches.
    const EMPTY: Self = Self {
        fp_lo: 0,
        out_slice: &[],
        rep_code: 0,
        count: 0,
        min_code: 0,
        max_code: 0,
        byte_sum: 0,
        byte_min: LEN_MINMAX_EMPTY,
        byte_max: 0,
        char_sum: 0,
        char_min: LEN_MINMAX_EMPTY,
        char_max: 0,
    };
}

/// Active open run accumulated in stack registers during a direct single-pass
/// borrowed fold over `Flat` or `VarBinView` live dictionary codes.
struct ActiveBorrowedRun<'a> {
    /// Borrowed exact derived key bytes of the active run.
    out_slice: &'a [u8],
    /// Optional matched `scheme://[www.]host/` prefix slice for `O(1)`
    /// `starts_with` fast-path continuation without re-running extraction.
    prefix_match: Option<&'a [u8]>,
    /// First dictionary code in the active run (representative provenance).
    rep_code: u32,
    /// Total row count folded into the active run.
    count: u64,
    /// Current `MIN(col)` dictionary code in the active run.
    min_code: u32,
    /// Current `MIN(col)` original bytes (used only on unsorted dicts).
    min_bytes: &'a [u8],
    /// Current `MAX(col)` dictionary code in the active run.
    max_code: u32,
    /// Current `MAX(col)` original bytes (used only on unsorted dicts).
    max_bytes: &'a [u8],
    /// Weighted sum of original byte lengths.
    byte_sum: u128,
    /// Minimum original byte length.
    byte_min: u64,
    /// Maximum original byte length.
    byte_max: u64,
    /// Weighted sum of original char lengths.
    char_sum: u128,
    /// Minimum original char length.
    char_min: u64,
    /// Maximum original char length.
    char_max: u64,
}

impl<'a> ActiveBorrowedRun<'a> {
    /// Starts a fresh open run from its first live code.
    #[inline]
    fn start(
        code: u32,
        freq: u64,
        orig_bytes: &'a [u8],
        out_slice: &'a [u8],
        prefix_match: Option<&'a [u8]>,
        demand: DirectFoldDemand,
        #[cfg(test)] char_len_evals: &mut usize,
    ) -> Self {
        let mut run = Self {
            out_slice,
            prefix_match,
            rep_code: code,
            count: freq,
            min_code: code,
            min_bytes: orig_bytes,
            max_code: code,
            max_bytes: orig_bytes,
            byte_sum: 0,
            byte_min: LEN_MINMAX_EMPTY,
            byte_max: 0,
            char_sum: 0,
            char_min: LEN_MINMAX_EMPTY,
            char_max: 0,
        };
        run.record_lengths(
            orig_bytes,
            freq,
            demand,
            #[cfg(test)]
            char_len_evals,
        );
        run
    }

    /// Accumulates length metrics for `orig_bytes` weighted by `freq`.
    #[inline]
    fn record_lengths(
        &mut self,
        orig_bytes: &[u8],
        freq: u64,
        demand: DirectFoldDemand,
        #[cfg(test)] char_len_evals: &mut usize,
    ) {
        if demand.byte_len() {
            let blen = u64::try_from(orig_bytes.len()).unwrap_or(u64::MAX);
            self.byte_sum = self
                .byte_sum
                .saturating_add(u128::from(blen).saturating_mul(u128::from(freq)));
            self.byte_min = self.byte_min.min(blen);
            self.byte_max = self.byte_max.max(blen);
        }
        if demand.char_len() {
            #[cfg(test)]
            {
                *char_len_evals = char_len_evals.saturating_add(1);
            }
            let clen = u64::try_from(utf8_char_len(orig_bytes)).unwrap_or(u64::MAX);
            self.char_sum = self
                .char_sum
                .saturating_add(u128::from(clen).saturating_mul(u128::from(freq)));
            self.char_min = self.char_min.min(clen);
            self.char_max = self.char_max.max(clen);
        }
    }

    /// Folds an adjacent matching code into this open run.
    #[inline]
    fn extend(
        &mut self,
        code: u32,
        freq: u64,
        orig_bytes: &'a [u8],
        demand: DirectFoldDemand,
        #[cfg(test)] char_len_evals: &mut usize,
    ) {
        self.count = self.count.saturating_add(freq);
        if demand.any_length() {
            self.record_lengths(
                orig_bytes,
                freq,
                demand,
                #[cfg(test)]
                char_len_evals,
            );
        }
        if demand.min_ext() {
            if demand.is_sorted() {
                self.min_code = self.min_code.min(code);
            } else if orig_bytes < self.min_bytes {
                self.min_code = code;
                self.min_bytes = orig_bytes;
            }
        }
        if demand.max_ext() {
            if demand.is_sorted() {
                self.max_code = self.max_code.max(code);
            } else if orig_bytes > self.max_bytes {
                self.max_code = code;
                self.max_bytes = orig_bytes;
            }
        }
    }

    /// Finalizes this open run into a [`DirectRunCombinerSlot`] by hashing its
    /// derived slice once with `primary_hasher`.
    #[inline]
    fn finish_slot(self, primary_hasher: &LocalByteHasher) -> DirectRunCombinerSlot<'a> {
        DirectRunCombinerSlot {
            run: DirectBorrowedRun {
                fp_lo: primary_hasher.hash_bytes(self.out_slice),
                out_slice: self.out_slice,
                rep_code: self.rep_code,
                count: self.count,
                min_code: self.min_code,
                max_code: self.max_code,
                byte_sum: self.byte_sum,
                byte_min: self.byte_min,
                byte_max: self.byte_max,
                char_sum: self.char_sum,
                char_min: self.char_min,
                char_max: self.char_max,
            },
            min_bytes: self.min_bytes,
            max_bytes: self.max_bytes,
        }
    }
}

/// Number of slots in [`DirectBorrowedFoldDriver::combiner`] (`32` 2-way sets =
/// `64` stack-resident slots, `< 10 KiB` L1-resident with zero heap allocation).
const DIRECT_RUN_COMBINER_SLOTS: usize = 64;

/// Bitmask selecting the even base index of a 2-way set inside
/// [`DirectBorrowedFoldDriver::combiner`].
const DIRECT_RUN_COMBINER_SET_MASK: usize = DIRECT_RUN_COMBINER_SLOTS - 2;

/// One stack-resident slot in [`DirectBorrowedFoldDriver::combiner`] combining
/// repeated non-adjacent derived keys (such as shuffled dictionaries) strictly
/// on exact borrowed byte equality before interning into
/// [`DerivedFpGroupKeys`].
#[derive(Clone, Copy)]
struct DirectRunCombinerSlot<'a> {
    /// Collapsed derived-key run (`count == 0` marks an empty slot).
    run: DirectBorrowedRun<'a>,
    /// Current `MIN(col)` original bytes (used only on unsorted dicts).
    min_bytes: &'a [u8],
    /// Current `MAX(col)` original bytes (used only on unsorted dicts).
    max_bytes: &'a [u8],
}

impl DirectRunCombinerSlot<'_> {
    /// Empty placeholder slot (`count == 0`).
    const EMPTY: Self = Self {
        run: DirectBorrowedRun::EMPTY,
        min_bytes: &[],
        max_bytes: &[],
    };

    /// Merges `other` (with identical borrowed derived bytes) into `self`,
    /// preserving exact counts, length metrics, and `MIN`/`MAX` extrema.
    #[inline]
    fn merge_from(&mut self, other: Self, demand: DirectFoldDemand) {
        self.run.count = self.run.count.saturating_add(other.run.count);
        if demand.byte_len() {
            self.run.byte_sum = self.run.byte_sum.saturating_add(other.run.byte_sum);
            self.run.byte_min = self.run.byte_min.min(other.run.byte_min);
            self.run.byte_max = self.run.byte_max.max(other.run.byte_max);
        }
        if demand.char_len() {
            self.run.char_sum = self.run.char_sum.saturating_add(other.run.char_sum);
            self.run.char_min = self.run.char_min.min(other.run.char_min);
            self.run.char_max = self.run.char_max.max(other.run.char_max);
        }
        if demand.min_ext() {
            if demand.is_sorted() {
                self.run.min_code = self.run.min_code.min(other.run.min_code);
            } else if other.min_bytes < self.min_bytes {
                self.run.min_code = other.run.min_code;
                self.min_bytes = other.min_bytes;
            }
        }
        if demand.max_ext() {
            if demand.is_sorted() {
                self.run.max_code = self.run.max_code.max(other.run.max_code);
            } else if other.max_bytes > self.max_bytes {
                self.run.max_code = other.run.max_code;
                self.max_bytes = other.max_bytes;
            }
        }
    }
}

/// Mutable batching driver feeding live borrowed `(code, freq, orig_bytes)`
/// entries directly into [`DictGroupAccumulator`] through a zero-allocation
/// L1-resident 2-way run combiner and stack-buffered batches of up to
/// [`NATIVE_DERIVED_RUN_BATCH`] runs.
struct DirectBorrowedFoldDriver<'a, 'b> {
    /// Destination accumulator receiving collapsed runs directly.
    acc: &'b mut DictGroupAccumulator,
    /// Source dictionary slice being folded.
    dict_slice: &'a DictValuesSlice,
    /// Active prefix-delimiter pattern.
    pattern: PrefixDelimPattern,
    /// Whether newline tail checks are required.
    check_tail_newline: bool,
    /// Precomputed aggregate/ordering demand mask.
    demand: DirectFoldDemand,
    /// Lazily registered dictionary slot in `acc.registry`.
    dict_slot: Option<u32>,
    /// Reusable primary 64-bit hasher (`BYTE_HASHER_SEED`).
    primary_hasher: LocalByteHasher,
    /// Reusable secondary 64-bit hasher (`DERIVED_FP128_SECONDARY_SEED`).
    secondary_hasher: LocalByteHasher,
    /// Reusable front-coded resolution scratch for cross-provenance checks.
    resolve_scratch: DerivedRepResolveScratch,
    /// Currently open adjacent-key run.
    active: Option<ActiveBorrowedRun<'a>>,
    /// Zero-allocation L1-resident 2-way count-aware run combiner collapsing
    /// non-adjacent repeated hosts on shuffled dictionaries.
    combiner: [DirectRunCombinerSlot<'a>; DIRECT_RUN_COMBINER_SLOTS],
    /// Occupied slot indices inside [`Self::combiner`] so sparse flushes drain
    /// strictly in `O(live_codes)` without scanning empty slots.
    combiner_occupied: [u8; DIRECT_RUN_COMBINER_SLOTS],
    /// Number of occupied slots recorded in [`Self::combiner_occupied`].
    combiner_occupied_len: usize,
    /// Stack-buffered finished runs awaiting prefetched batch interning.
    batch: [DirectBorrowedRun<'a>; NATIVE_DERIVED_RUN_BATCH],
    /// Number of valid entries in [`Self::batch`].
    batch_len: usize,
    /// Count of valid live dictionary codes folded (for work diagnostics).
    live_valid_codes: usize,
}

impl<'a, 'b> DirectBorrowedFoldDriver<'a, 'b> {
    /// Creates a new direct borrowed fold driver for `dict_slice`.
    fn new(
        acc: &'b mut DictGroupAccumulator,
        dict_slice: &'a DictValuesSlice,
        pattern: PrefixDelimPattern,
        check_tail_newline: bool,
    ) -> Self {
        let demand = DirectFoldDemand::from_acc(acc, dict_slice);
        Self {
            acc,
            dict_slice,
            pattern,
            check_tail_newline,
            demand,
            dict_slot: None,
            primary_hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            secondary_hasher: LocalByteHasher::with_seed(DERIVED_FP128_SECONDARY_SEED),
            resolve_scratch: DerivedRepResolveScratch::default(),
            active: None,
            combiner: [DirectRunCombinerSlot::EMPTY; DIRECT_RUN_COMBINER_SLOTS],
            combiner_occupied: [0_u8; DIRECT_RUN_COMBINER_SLOTS],
            combiner_occupied_len: 0,
            batch: [DirectBorrowedRun::EMPTY; NATIVE_DERIVED_RUN_BATCH],
            batch_len: 0,
            live_valid_codes: 0,
        }
    }

    /// Appends one finalized run to `self.batch`, flushing when full.
    ///
    /// # Errors
    ///
    /// Propagates reservation or dictionary lookup errors from [`Self::flush_batch`].
    #[inline]
    fn queue_batch_run(
        &mut self,
        run: DirectBorrowedRun<'a>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        self.batch[self.batch_len] = run;
        self.batch_len += 1;
        if self.batch_len == NATIVE_DERIVED_RUN_BATCH {
            self.flush_batch(pre_admit)?;
        }
        Ok(())
    }

    /// Absorbs `finished` into the stack-resident 2-way combiner on exact
    /// borrowed derived-byte equality, or evicts/queues the colder run into
    /// `self.batch`.
    ///
    /// # Errors
    ///
    /// Propagates reservation or dictionary lookup errors if flushing `self.batch`
    /// fails.
    #[inline]
    fn absorb_or_queue_run(
        &mut self,
        finished: ActiveBorrowedRun<'a>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let incoming = finished.finish_slot(&self.primary_hasher);
        let base = usize::try_from(incoming.run.fp_lo).unwrap_or(0) & DIRECT_RUN_COMBINER_SET_MASK;
        for idx in [base, base + 1] {
            let slot = &mut self.combiner[idx];
            if slot.run.count != 0
                && slot.run.fp_lo == incoming.run.fp_lo
                && slot.run.out_slice == incoming.run.out_slice
            {
                slot.merge_from(incoming, self.demand);
                return Ok(());
            }
        }
        for idx in [base, base + 1] {
            if self.combiner[idx].run.count == 0 {
                self.combiner[idx] = incoming;
                self.combiner_occupied[self.combiner_occupied_len] =
                    u8::try_from(idx).expect("combiner slot index fits in u8");
                self.combiner_occupied_len += 1;
                return Ok(());
            }
        }
        let cold_idx = if self.combiner[base].run.count <= self.combiner[base + 1].run.count {
            base
        } else {
            base + 1
        };
        if incoming.run.count > self.combiner[cold_idx].run.count {
            let evicted = self.combiner[cold_idx].run;
            self.combiner[cold_idx] = incoming;
            self.queue_batch_run(evicted, pre_admit)
        } else {
            self.queue_batch_run(incoming.run, pre_admit)
        }
    }

    /// Consumes one live valid `(code, freq, orig_bytes)` entry, collapsing
    /// adjacent prefix/derived-key matches in registers and absorbing finished
    /// runs through the stack-resident combiner.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if accumulator growth
    /// exceeds `pre_admit`, or propagates dictionary lookup errors.
    #[inline]
    fn push_code(
        &mut self,
        code: u32,
        freq: u64,
        orig_bytes: &'a [u8],
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        self.live_valid_codes = self.live_valid_codes.saturating_add(1);
        if let Some(active) = self.active.as_mut() {
            if let Some(prefix) = active.prefix_match
                && orig_bytes.starts_with(prefix)
                && (!self.check_tail_newline || !orig_bytes[prefix.len()..].contains(&b'\n'))
            {
                active.extend(
                    code,
                    freq,
                    orig_bytes,
                    self.demand,
                    #[cfg(test)]
                    &mut self.acc.char_len_evals,
                );
                return Ok(());
            }
            let (out_slice, matched_span) =
                extract_prefix_delim_bytes(orig_bytes, self.pattern, self.check_tail_newline);
            let next_prefix = matched_span.map(|(_, slash_pos)| &orig_bytes[..=slash_pos]);
            if out_slice == active.out_slice {
                active.prefix_match = next_prefix;
                active.extend(
                    code,
                    freq,
                    orig_bytes,
                    self.demand,
                    #[cfg(test)]
                    &mut self.acc.char_len_evals,
                );
                return Ok(());
            }
            let finished = self
                .active
                .replace(ActiveBorrowedRun::start(
                    code,
                    freq,
                    orig_bytes,
                    out_slice,
                    next_prefix,
                    self.demand,
                    #[cfg(test)]
                    &mut self.acc.char_len_evals,
                ))
                .expect("active run verified Some");
            return self.absorb_or_queue_run(finished, pre_admit);
        }

        let (out_slice, matched_span) =
            extract_prefix_delim_bytes(orig_bytes, self.pattern, self.check_tail_newline);
        let next_prefix = matched_span.map(|(_, slash_pos)| &orig_bytes[..=slash_pos]);
        self.active = Some(ActiveBorrowedRun::start(
            code,
            freq,
            orig_bytes,
            out_slice,
            next_prefix,
            self.demand,
            #[cfg(test)]
            &mut self.acc.char_len_evals,
        ));
        Ok(())
    }

    /// Flushes all pending runs in `self.batch[..self.batch_len]` directly
    /// into `self.acc` with bounded pre-admission and prefetching.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// growth, or propagates dictionary lookup errors.
    fn flush_batch(
        &mut self,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let total = self.batch_len;
        if total == 0 {
            return Ok(());
        }
        self.batch_len = 0;
        let mut offset = 0_usize;
        while offset < total {
            let reg_growth = if self.dict_slot.is_none() {
                self.acc
                    .registry_growth_bytes(1)
                    .saturating_add(self.dict_slice.owned_heap_bytes())
            } else {
                0
            };
            let (chunk_len, allow_rep_arena_grow) =
                self.admit_batch_slice(&self.batch[offset..total], reg_growth, pre_admit)?;
            let slice = &self.batch[offset..offset + chunk_len];
            let active_dict_slot = *self
                .dict_slot
                .get_or_insert_with(|| self.acc.registry.register(self.dict_slice.clone()));
            if self.acc.derived_fp_keys.is_none() {
                self.acc.derived_fp_keys = Some(DerivedFpGroupKeys::new(self.pattern));
            }
            if let Some(dfp) = self.acc.derived_fp_keys.as_ref() {
                for run in slice {
                    dfp.prefetch(run.fp_lo);
                }
            }
            for run in slice {
                #[cfg(test)]
                {
                    self.acc.derived_key_interns = self.acc.derived_key_interns.saturating_add(1);
                }
                let (group_id, is_new) = self
                    .acc
                    .derived_fp_keys
                    .as_mut()
                    .expect("derived_fp_keys initialized")
                    .intern_derived_bytes_fast(
                        FastDerivedKey {
                            fp_lo: run.fp_lo,
                            bytes: run.out_slice,
                            rep: DerivedFpRep::DictCode {
                                slot: active_dict_slot,
                                code: run.rep_code,
                            },
                        },
                        &self.secondary_hasher,
                        &self.acc.registry,
                        &mut self.resolve_scratch,
                        allow_rep_arena_grow,
                    )?;
                self.acc.apply_direct_derived_run(
                    group_id,
                    is_new,
                    run,
                    self.demand,
                    active_dict_slot,
                )?;
            }
            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                reservation.sync((*external_bytes).saturating_add(self.acc.allocated_bytes()))?;
            }
            offset += chunk_len;
        }
        Ok(())
    }

    /// Pre-admits a non-empty prefix of `runs` (halving down to `1` under
    /// tight headroom) and determines whether `rep_arena` may grow for long
    /// (`> COMPACT_DERIVED_INLINE_MAX`) derived keys in this slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if even a 1-run slice
    /// exceeds the memory pool.
    fn admit_batch_slice(
        &self,
        runs: &[DirectBorrowedRun<'a>],
        reg_growth: usize,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<(usize, bool)> {
        let Some((reservation, external_bytes)) = pre_admit.as_mut() else {
            return Ok((runs.len(), true));
        };
        let mut chunk_len = runs.len();
        loop {
            let slice = &runs[..chunk_len];
            let acc_growth = self
                .acc
                .worst_case_growth_bytes_for_lengths(chunk_len, std::iter::empty());
            let base_target = (*external_bytes)
                .saturating_add(self.acc.allocated_bytes())
                .saturating_add(reg_growth)
                .saturating_add(acc_growth);
            let rep_bytes: usize = slice
                .iter()
                .map(|r| {
                    if r.out_slice.len() > COMPACT_DERIVED_INLINE_MAX {
                        r.out_slice.len()
                    } else {
                        0
                    }
                })
                .sum();
            let arena_growth = if rep_bytes > 0 {
                self.acc
                    .derived_fp_keys
                    .as_ref()
                    .map_or(0, |dfp| dfp.estimate_rep_arena_growth(rep_bytes))
            } else {
                0
            };
            if arena_growth > 0
                && reservation
                    .sync(base_target.saturating_add(arena_growth))
                    .is_ok()
            {
                return Ok((chunk_len, true));
            }
            match reservation.sync(base_target) {
                Ok(()) => return Ok((chunk_len, arena_growth == 0)),
                Err(_) if chunk_len > 1 => {
                    chunk_len = (chunk_len / 2).max(1);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Flushes any trailing open run and remaining batch entries, returning the
    /// number of live valid codes processed.
    ///
    /// # Errors
    ///
    /// Propagates reservation or dictionary lookup errors.
    fn finish(
        mut self,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<usize> {
        if let Some(active) = self.active.take() {
            self.absorb_or_queue_run(active, pre_admit)?;
        }
        for i in 0..self.combiner_occupied_len {
            let slot_idx = self.combiner_occupied[i] as usize;
            let run = self.combiner[slot_idx].run;
            if run.count != 0 {
                self.queue_batch_run(run, pre_admit)?;
            }
        }
        self.flush_batch(pre_admit)?;
        Ok(self.live_valid_codes)
    }
}

/// Reusable owned run accumulator for streaming [`DictValuesSlice::FrontCodedFingerprints`]
/// live codes in a single linear pass with exact memory-pool admission.
struct ActiveStreamedRun {
    /// Owned derived key bytes of the active run.
    key_buf: Vec<u8>,
    /// Owned `MIN(col)` original bytes (populated only when `MIN` is demanded).
    min_buf: Vec<u8>,
    /// Owned `MAX(col)` original bytes (populated only when `MAX` is demanded).
    max_buf: Vec<u8>,
    /// Child reservation governing `key_buf`, `min_buf`, and `max_buf`,
    /// declared after all three so buffers drop before pool credits release.
    buf_res: Option<FusedReservation>,
    /// Whether an active run is currently open.
    active: bool,
    /// Representative dictionary code for this run.
    rep_code: u32,
    /// Weighted row count summed across the run.
    count: u64,
    /// Best `MIN(col)` code in the run.
    min_code: u32,
    /// Best `MAX(col)` code in the run.
    max_code: u32,
    /// Weighted sum of original byte lengths.
    byte_sum: u128,
    /// Minimum original byte length.
    byte_min: u64,
    /// Maximum original byte length.
    byte_max: u64,
    /// Weighted sum of original char lengths.
    char_sum: u128,
    /// Minimum original char length.
    char_min: u64,
    /// Maximum original char length.
    char_max: u64,
}

impl ActiveStreamedRun {
    /// Creates an empty streamed run accumulator governed by `buf_res`.
    fn new(buf_res: Option<FusedReservation>) -> Self {
        Self {
            key_buf: Vec::new(),
            min_buf: Vec::new(),
            max_buf: Vec::new(),
            buf_res,
            active: false,
            rep_code: 0,
            count: 0,
            min_code: 0,
            max_code: 0,
            byte_sum: 0,
            byte_min: LEN_MINMAX_EMPTY,
            byte_max: 0,
            char_sum: 0,
            char_min: LEN_MINMAX_EMPTY,
            char_max: 0,
        }
    }

    /// Starts a fresh active run for `(code, freq, orig_bytes, out_slice)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if buffer growth is
    /// refused by `self.buf_res`.
    fn start(
        &mut self,
        code: u32,
        freq: u64,
        orig_bytes: &[u8],
        out_slice: &[u8],
        demand: DirectFoldDemand,
        #[cfg(test)] char_len_evals: &mut usize,
    ) -> DataFusionResult<()> {
        let sibling = self
            .min_buf
            .capacity()
            .saturating_add(self.max_buf.capacity());
        replace_admitted_byte_buf(&mut self.key_buf, out_slice, sibling, &mut self.buf_res)?;
        if demand.min_ext() {
            let sib = self
                .key_buf
                .capacity()
                .saturating_add(self.max_buf.capacity());
            replace_admitted_byte_buf(&mut self.min_buf, orig_bytes, sib, &mut self.buf_res)?;
        }
        if demand.max_ext() {
            let sib = self
                .key_buf
                .capacity()
                .saturating_add(self.min_buf.capacity());
            replace_admitted_byte_buf(&mut self.max_buf, orig_bytes, sib, &mut self.buf_res)?;
        }
        self.active = true;
        self.rep_code = code;
        self.count = freq;
        self.min_code = code;
        self.max_code = code;
        self.byte_sum = 0;
        self.byte_min = LEN_MINMAX_EMPTY;
        self.byte_max = 0;
        self.char_sum = 0;
        self.char_min = LEN_MINMAX_EMPTY;
        self.char_max = 0;
        self.record_lengths(
            orig_bytes,
            freq,
            demand,
            #[cfg(test)]
            char_len_evals,
        );
        Ok(())
    }

    /// Accumulates length metrics for `orig_bytes` weighted by `freq`.
    #[inline]
    fn record_lengths(
        &mut self,
        orig_bytes: &[u8],
        freq: u64,
        demand: DirectFoldDemand,
        #[cfg(test)] char_len_evals: &mut usize,
    ) {
        if demand.byte_len() {
            let blen = u64::try_from(orig_bytes.len()).unwrap_or(u64::MAX);
            self.byte_sum = self
                .byte_sum
                .saturating_add(u128::from(blen).saturating_mul(u128::from(freq)));
            self.byte_min = self.byte_min.min(blen);
            self.byte_max = self.byte_max.max(blen);
        }
        if demand.char_len() {
            #[cfg(test)]
            {
                *char_len_evals = char_len_evals.saturating_add(1);
            }
            let clen = u64::try_from(utf8_char_len(orig_bytes)).unwrap_or(u64::MAX);
            self.char_sum = self
                .char_sum
                .saturating_add(u128::from(clen).saturating_mul(u128::from(freq)));
            self.char_min = self.char_min.min(clen);
            self.char_max = self.char_max.max(clen);
        }
    }

    /// Extends the active run with an adjacent matching code.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if extremum buffer
    /// growth is refused.
    fn extend(
        &mut self,
        code: u32,
        freq: u64,
        orig_bytes: &[u8],
        demand: DirectFoldDemand,
        #[cfg(test)] char_len_evals: &mut usize,
    ) -> DataFusionResult<()> {
        self.count = self.count.saturating_add(freq);
        if demand.any_length() {
            self.record_lengths(
                orig_bytes,
                freq,
                demand,
                #[cfg(test)]
                char_len_evals,
            );
        }
        if demand.min_ext() && orig_bytes < self.min_buf.as_slice() {
            let sib = self
                .key_buf
                .capacity()
                .saturating_add(self.max_buf.capacity());
            replace_admitted_byte_buf(&mut self.min_buf, orig_bytes, sib, &mut self.buf_res)?;
            self.min_code = code;
        }
        if demand.max_ext() && orig_bytes > self.max_buf.as_slice() {
            let sib = self
                .key_buf
                .capacity()
                .saturating_add(self.min_buf.capacity());
            replace_admitted_byte_buf(&mut self.max_buf, orig_bytes, sib, &mut self.buf_res)?;
            self.max_code = code;
        }
        Ok(())
    }

    /// Borrows this active run as a [`DirectBorrowedRun`] view.
    #[inline]
    fn as_borrowed<'a>(&'a self, primary_hasher: &LocalByteHasher) -> DirectBorrowedRun<'a> {
        DirectBorrowedRun {
            fp_lo: primary_hasher.hash_bytes(&self.key_buf),
            out_slice: &self.key_buf,
            rep_code: self.rep_code,
            count: self.count,
            min_code: self.min_code,
            max_code: self.max_code,
            byte_sum: self.byte_sum,
            byte_min: self.byte_min,
            byte_max: self.byte_max,
            char_sum: self.char_sum,
            char_min: self.char_min,
            char_max: self.char_max,
        }
    }
}

/// Mutable driver folding live [`CachedFrontCodedFingerprintsEntry`] codes
/// directly into [`DictGroupAccumulator`] with adjacent-run collapse.
struct DirectStreamedFoldDriver<'a, 'b> {
    /// Destination accumulator.
    acc: &'b mut DictGroupAccumulator,
    /// Source dictionary slice.
    dict_slice: &'a DictValuesSlice,
    /// Compiled prefix-delim pattern.
    pattern: PrefixDelimPattern,
    /// Aggregate demand mask.
    demand: DirectFoldDemand,
    /// Lazily registered dictionary slot in `acc.registry`.
    dict_slot: Option<u32>,
    /// Reusable primary 64-bit hasher.
    primary_hasher: LocalByteHasher,
    /// Reusable secondary 64-bit hasher.
    secondary_hasher: LocalByteHasher,
    /// Reusable front-coded resolution scratch.
    resolve_scratch: DerivedRepResolveScratch,
    /// Active adjacent-key run buffer.
    run: ActiveStreamedRun,
    /// Accumulated SQL `NULL` row count from null dictionary entries.
    dict_nulls: u64,
    /// Count of valid live dictionary codes folded.
    live_valid_codes: usize,
}

impl DirectStreamedFoldDriver<'_, '_> {
    /// Flushes `self.run` (if active) directly into `self.acc`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// growth, or propagates dictionary lookup errors.
    fn flush_active(
        &mut self,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        if !self.run.active {
            return Ok(());
        }
        let borrowed = self.run.as_borrowed(&self.primary_hasher);
        let reg_growth = if self.dict_slot.is_none() {
            self.acc
                .registry_growth_bytes(1)
                .saturating_add(self.dict_slice.owned_heap_bytes())
        } else {
            0
        };
        let allow_rep_arena_grow = if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            let acc_growth = self
                .acc
                .worst_case_growth_bytes_for_lengths(1, std::iter::empty());
            let base_target = (*external_bytes)
                .saturating_add(self.acc.allocated_bytes())
                .saturating_add(reg_growth)
                .saturating_add(acc_growth);
            let arena_growth = if borrowed.out_slice.len() > COMPACT_DERIVED_INLINE_MAX {
                self.acc.derived_fp_keys.as_ref().map_or(0, |dfp| {
                    dfp.estimate_rep_arena_growth(borrowed.out_slice.len())
                })
            } else {
                0
            };
            if arena_growth > 0
                && reservation
                    .sync(base_target.saturating_add(arena_growth))
                    .is_ok()
            {
                true
            } else {
                reservation.sync(base_target)?;
                arena_growth == 0
            }
        } else {
            true
        };
        let active_dict_slot = *self
            .dict_slot
            .get_or_insert_with(|| self.acc.registry.register(self.dict_slice.clone()));
        if self.acc.derived_fp_keys.is_none() {
            self.acc.derived_fp_keys = Some(DerivedFpGroupKeys::new(self.pattern));
        }
        #[cfg(test)]
        {
            self.acc.derived_key_interns = self.acc.derived_key_interns.saturating_add(1);
        }
        let (group_id, is_new) = self
            .acc
            .derived_fp_keys
            .as_mut()
            .expect("derived_fp_keys initialized")
            .intern_derived_bytes_fast(
                FastDerivedKey {
                    fp_lo: borrowed.fp_lo,
                    bytes: borrowed.out_slice,
                    rep: DerivedFpRep::DictCode {
                        slot: active_dict_slot,
                        code: borrowed.rep_code,
                    },
                },
                &self.secondary_hasher,
                &self.acc.registry,
                &mut self.resolve_scratch,
                allow_rep_arena_grow,
            )?;
        self.acc.apply_direct_derived_run(
            group_id,
            is_new,
            &borrowed,
            self.demand,
            active_dict_slot,
        )?;
        self.run.active = false;
        if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            reservation.sync((*external_bytes).saturating_add(self.acc.allocated_bytes()))?;
        }
        Ok(())
    }

    /// Consumes one live streamed dictionary entry `(code, freq, opt_bytes)`.
    ///
    /// # Errors
    ///
    /// Propagates reservation or dictionary lookup errors.
    fn push_entry(
        &mut self,
        code: u32,
        freq: u64,
        opt_bytes: Option<&[u8]>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let Some(orig_bytes) = opt_bytes else {
            self.dict_nulls = self.dict_nulls.saturating_add(freq);
            return Ok(());
        };
        self.live_valid_codes = self.live_valid_codes.saturating_add(1);
        let (out_slice, _) = extract_prefix_delim_bytes(orig_bytes, self.pattern, true);
        if self.run.active && self.run.key_buf.as_slice() == out_slice {
            return self.run.extend(
                code,
                freq,
                orig_bytes,
                self.demand,
                #[cfg(test)]
                &mut self.acc.char_len_evals,
            );
        }
        self.flush_active(pre_admit)?;
        self.run.start(
            code,
            freq,
            orig_bytes,
            out_slice,
            self.demand,
            #[cfg(test)]
            &mut self.acc.char_len_evals,
        )
    }
}

impl DictGroupAccumulator {
    /// Applies one collapsed [`DirectBorrowedRun`] into `self` at `group_id`,
    /// folding weighted counts, byte/char length metrics, and `MIN`/`MAX`
    /// extrema in one step.
    ///
    /// # Errors
    ///
    /// Propagates dictionary extremum lookup errors.
    fn apply_direct_derived_run(
        &mut self,
        group_id: usize,
        is_new: bool,
        run: &DirectBorrowedRun<'_>,
        demand: DirectFoldDemand,
        active_dict_slot: u32,
    ) -> DataFusionResult<()> {
        if is_new {
            self.push_new_group();
        }
        for lane in &mut self.count_lanes {
            lane[group_id] = lane[group_id].saturating_add(run.count);
        }
        if demand.any_length() {
            self.fold_length_run(
                group_id,
                run.count,
                (run.byte_sum, run.byte_min, run.byte_max),
                (run.char_sum, run.char_min, run.char_max),
            );
        }
        if demand.min_ext() {
            self.update_extremums_from_dict_code(group_id, Some(active_dict_slot), run.min_code)?;
        }
        if demand.max_ext() && (!demand.min_ext() || run.max_code != run.min_code) {
            self.update_extremums_from_dict_code(group_id, Some(active_dict_slot), run.max_code)?;
        }
        Ok(())
    }

    /// Executes a single-pass segment-local fold of live codes from `counter`
    /// directly into `self` for [`PrefixDelimPattern`], returning the count of
    /// SQL `NULL` dictionary rows observed.
    ///
    /// Walks live codes directly from `counter` without allocating an
    /// intermediate `valid_touched` vector, dictionary-length fingerprint
    /// table, or secondary local derived-group table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pre_admit` rejects
    /// accumulator or scratch growth, [`DataFusionError::Execution`] on
    /// cancellation, or propagates dictionary lookup errors.
    pub(super) fn consume_native_prefix_delim_direct(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        dense: bool,
        pattern: PrefixDelimPattern,
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        #[cfg(test)]
        {
            self.native_derived_flushes = self.native_derived_flushes.saturating_add(1);
        }
        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
            return self.consume_native_prefix_delim_direct_front_coded(
                (dict_slice, fp_entry),
                counter,
                (dense, pattern),
                ctx,
                pre_admit,
            );
        }
        self.consume_native_prefix_delim_direct_borrowed(
            dict_slice,
            counter,
            (dense, pattern),
            ctx,
            pre_admit,
        )
    }

    /// Walks a non-null [`crate::storage::file_cache::FlatDict`] directly over
    /// contiguous offsets and bytes into `driver`.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, reservation refusal, or code bounds errors.
    fn walk_flat_non_null_direct<'a>(
        driver: &mut DirectBorrowedFoldDriver<'a, '_>,
        flat: &'a crate::storage::file_cache::FlatDict,
        counter: &SliceCodeCounter,
        dense: bool,
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let offsets = &flat.offsets;
        let payload = &flat.bytes;
        let dict_len = flat.len();
        if dense {
            for (idx, &cnt) in counter.counts().iter().enumerate() {
                if (idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if cnt == 0 {
                    continue;
                }
                if idx >= dict_len {
                    return Err(DataFusionError::Internal(format!(
                        "dictionary code {idx} out of bounds for dict_len={dict_len}"
                    )));
                }
                let code = u32::try_from(idx).expect("dictionary code fits in u32");
                let bytes = &payload[offsets[idx] as usize..offsets[idx + 1] as usize];
                driver.push_code(code, u64::from(cnt), bytes, pre_admit)?;
            }
            return Ok(());
        }
        for (i, &code) in counter.touched().iter().enumerate() {
            if (i & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freq = counter.count_of(code);
            if freq == 0 {
                continue;
            }
            let idx = code as usize;
            if idx >= dict_len {
                return Err(DataFusionError::Internal(format!(
                    "dictionary code {code} out of bounds for dict_len={dict_len}"
                )));
            }
            let bytes = &payload[offsets[idx] as usize..offsets[idx + 1] as usize];
            driver.push_code(code, freq, bytes, pre_admit)?;
        }
        Ok(())
    }

    /// Walks a nullable `Flat` or `VarBinView` dictionary into `driver`,
    /// returning the count of SQL `NULL` rows observed.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, reservation refusal, or dictionary lookup
    /// errors.
    fn walk_nullable_borrowed_direct<'a>(
        driver: &mut DirectBorrowedFoldDriver<'a, '_>,
        dict_slice: &'a DictValuesSlice,
        counter: &SliceCodeCounter,
        dense: bool,
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        let mut dict_nulls = 0_u64;
        if dense {
            for (idx, &cnt) in counter.counts().iter().enumerate() {
                if (idx & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                if cnt == 0 {
                    continue;
                }
                let code = u32::try_from(idx).expect("dictionary code fits in u32");
                let freq = u64::from(cnt);
                if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                    driver.push_code(code, freq, bytes, pre_admit)?;
                } else {
                    dict_nulls = dict_nulls.saturating_add(freq);
                }
            }
            return Ok(dict_nulls);
        }
        for (i, &code) in counter.touched().iter().enumerate() {
            if (i & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freq = counter.count_of(code);
            if freq == 0 {
                continue;
            }
            if let Some(bytes) = dict_slice.get_opt_bytes(code)? {
                driver.push_code(code, freq, bytes, pre_admit)?;
            } else {
                dict_nulls = dict_nulls.saturating_add(freq);
            }
        }
        Ok(dict_nulls)
    }

    /// Direct zero-copy segment-local live-code fold for `Flat` and
    /// `VarBinView` dictionaries.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, reservation refusal, or dictionary lookup
    /// errors.
    fn consume_native_prefix_delim_direct_borrowed(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        (dense, pattern): (bool, PrefixDelimPattern),
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        let check_tail_newline = match dict_slice {
            DictValuesSlice::Flat(retained) if dense => {
                #[cfg(test)]
                {
                    FLAT_FULL_NEWLINE_SCANS.fetch_add(1, AtomicOrdering::Relaxed);
                }
                retained.flat().bytes.contains(&b'\n')
            }
            DictValuesSlice::Flat(_)
            | DictValuesSlice::VarBinView { .. }
            | DictValuesSlice::FrontCodedFingerprints(_) => true,
        };
        let mut driver =
            DirectBorrowedFoldDriver::new(self, dict_slice, pattern, check_tail_newline);
        let dict_nulls = if let DictValuesSlice::Flat(retained) = dict_slice
            && !retained.has_nulls()
        {
            Self::walk_flat_non_null_direct(
                &mut driver,
                retained.flat(),
                counter,
                dense,
                ctx.cancel,
                pre_admit,
            )?;
            0
        } else {
            Self::walk_nullable_borrowed_direct(
                &mut driver,
                dict_slice,
                counter,
                dense,
                ctx.cancel,
                pre_admit,
            )?
        };
        let live_valid = driver.finish(pre_admit)?;
        if let Some(diag) = ctx.work_diag {
            diag.deferred_materializations.add(live_valid);
        }
        Ok(dict_nulls)
    }

    /// Direct single-pass live-code fold for [`DictValuesSlice::FrontCodedFingerprints`],
    /// choosing sparse per-block resolution when live density is below `1/32`
    /// and linear streaming otherwise.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, reservation refusal, or front-coded decoding
    /// errors.
    fn consume_native_prefix_delim_direct_front_coded(
        &mut self,
        (dict_slice, fp_entry): (&DictValuesSlice, &CachedFrontCodedFingerprintsEntry),
        counter: &SliceCodeCounter,
        (dense, pattern): (bool, PrefixDelimPattern),
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<u64> {
        let cancel = ctx.cancel;
        let stream_pool = self.derived_key_cache.as_ref().map(|c| Arc::clone(&c.pool));
        let buf_res = pre_admit.as_ref().map(|(res, _)| res.new_empty());
        let demand = DirectFoldDemand::from_acc(self, dict_slice);
        let mut driver = DirectStreamedFoldDriver {
            acc: self,
            dict_slice,
            pattern,
            demand,
            dict_slot: None,
            primary_hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            secondary_hasher: LocalByteHasher::with_seed(DERIVED_FP128_SECONDARY_SEED),
            resolve_scratch: DerivedRepResolveScratch::default(),
            run: ActiveStreamedRun::new(buf_res),
            dict_nulls: 0,
            live_valid_codes: 0,
        };

        let dict_len = fp_entry.table.len();
        let use_sparse = !dense && counter.live_code_count().saturating_mul(32) < dict_len;
        if use_sparse {
            let mut fc_scratch = fp_entry.resolution_scratch();
            for (i, &code) in counter.touched().iter().enumerate() {
                if (i & RADIX_CANCEL_POLL_MASK) == 0
                    && cancel.is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let freq = counter.count_of(code);
                if freq == 0 {
                    continue;
                }
                fp_entry.with_resolved_entry_bytes(code, &mut fc_scratch, |opt| {
                    driver.push_entry(code, freq, opt, pre_admit)
                })??;
            }
        } else {
            fp_entry.visit_entries_streamed(stream_pool.as_ref(), cancel, |code, opt_bytes| {
                let freq = counter.count_of(code);
                if freq == 0 {
                    return Ok(());
                }
                driver.push_entry(code, freq, opt_bytes, pre_admit)
            })?;
        }

        driver.flush_active(pre_admit)?;
        let dict_nulls = driver.dict_nulls;
        let live_valid = driver.live_valid_codes;
        drop(driver);
        if let Some(diag) = ctx.work_diag {
            diag.deferred_materializations.add(live_valid);
        }
        Ok(dict_nulls)
    }
}
