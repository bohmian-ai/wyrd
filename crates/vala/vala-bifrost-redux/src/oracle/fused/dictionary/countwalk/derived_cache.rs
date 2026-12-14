//! Query-scoped cache of native [`PrefixDelimPattern`] `16 B/code` derived
//! `Fp128` key-image tables keyed by [`DictValuesSlice::identity_key`].

use std::collections::HashMap;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use tokio_util::sync::CancellationToken;

use super::{
    COMPACT_DERIVED_INLINE_MAX, CompactDerivedRep, DerivedFpGroupKeys, DerivedFpRep,
    DerivedRepResolveScratch, DictGroupAccumulator, DictGroupAggKind, DictValuesSlice,
    IncomingDerivedRep, LEN_MINMAX_EMPTY, LengthMetric, PREFETCH_AHEAD, RADIX_CANCEL_POLL_MASK,
    SliceCodeCounter, utf8_char_len,
};
use crate::oracle::fused::keys::strings::BYTE_HASHER_SEED;
use crate::oracle::fused::memory::{FusedReservation, estimate_flat_tag_table_bytes};
use crate::oracle::hash_partition::table_hash;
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

/// Query-scoped per-dictionary exact derived-group map built in the same single
/// sweep as [`CachedPrefixDelimDict`].
///
/// Maps every non-null dictionary code to a dense local derived group ID
/// `0..rep_codes.len()` where `code_to_local[a] == code_to_local[b]` implies
/// exact byte equality of their derived keys (even under 128-bit fingerprint
/// collisions).
pub(super) struct CachedDerivedDictGroups {
    /// Dense `code -> local_group_id` map (`u32::MAX` for SQL `NULL`).
    pub(super) code_to_local: Vec<u32>,
    /// Canonical representative dictionary code for each local derived group.
    pub(super) rep_codes: Vec<u32>,
    /// Exact 128-bit derived key fingerprint `[fp_lo, fp_hi]` per local group.
    pub(super) group_fps: Vec<[u64; 2]>,
    /// Pre-extracted compact representative (`Inline` for `<= 24B`,
    /// `PrefixOnly` for `> 24B`) per local group with zero arena bytes.
    pub(super) group_compact: Vec<CompactDerivedRep>,
    /// Continuous memory reservation covering all vectors in this struct.
    _reservation: FusedReservation,
}

/// Per-dictionary dense weighted fold scratch used by `ingest.rs` to aggregate
/// all live codes of one dictionary into one weighted contribution per distinct
/// local derived group before interning into `DictGroupAccumulator`.
pub(super) struct LocalDerivedFold {
    /// Weighted row count per local group (`0` means untouched).
    pub(super) counts: Vec<u64>,
    /// Distinct local group IDs with non-zero weight in this flush.
    pub(super) touched: Vec<u32>,
    /// Weighted byte-length sums (empty unless byte-length sum/avg requested).
    pub(super) byte_sum: Vec<u128>,
    /// Per-group `(min, max)` byte lengths (empty unless byte min/max requested).
    pub(super) byte_minmax: Vec<(u64, u64)>,
    /// Weighted char-length sums (empty unless char-length sum/avg requested).
    pub(super) char_sum: Vec<u128>,
    /// Per-group `(min, max)` char lengths (empty unless char min/max requested).
    pub(super) char_minmax: Vec<(u64, u64)>,
    /// Best `MIN` dictionary code per local group (empty unless `MinSameCol`).
    pub(super) min_code: Vec<u32>,
    /// Best `MAX` dictionary code per local group (empty unless `MaxSameCol`).
    pub(super) max_code: Vec<u32>,
}

/// Bitmask of optional fold lanes demanded for one [`LocalDerivedFold`] flush.
#[derive(Clone, Copy, Default)]
pub(super) struct LocalDerivedFoldDemand(u8);

impl LocalDerivedFoldDemand {
    /// Weighted byte-length sum lane bit.
    const BYTE_SUM: u8 = 1 << 0;
    /// Byte-length min/max lane bit.
    const BYTE_MINMAX: u8 = 1 << 1;
    /// Weighted char-length sum lane bit.
    const CHAR_SUM: u8 = 1 << 2;
    /// Char-length min/max lane bit.
    const CHAR_MINMAX: u8 = 1 << 3;
    /// `MIN(col)` representative code lane bit.
    const MIN_EXT: u8 = 1 << 4;
    /// `MAX(col)` representative code lane bit.
    const MAX_EXT: u8 = 1 << 5;

    /// Returns a demand mask derived from `aggs`.
    #[must_use]
    pub(super) fn from_aggs(aggs: &[DictGroupAggKind]) -> Self {
        let mut bits = 0_u8;
        for kind in aggs {
            match kind {
                DictGroupAggKind::AvgLengthSameCol { metric }
                | DictGroupAggKind::SumLengthSameCol { metric, .. } => match metric {
                    LengthMetric::ByteLength => bits |= Self::BYTE_SUM,
                    LengthMetric::CharLength => bits |= Self::CHAR_SUM,
                },
                DictGroupAggKind::MinLengthSameCol { metric, .. }
                | DictGroupAggKind::MaxLengthSameCol { metric, .. } => match metric {
                    LengthMetric::ByteLength => bits |= Self::BYTE_MINMAX,
                    LengthMetric::CharLength => bits |= Self::CHAR_MINMAX,
                },
                DictGroupAggKind::MinSameCol { .. } => bits |= Self::MIN_EXT,
                DictGroupAggKind::MaxSameCol { .. } => bits |= Self::MAX_EXT,
                DictGroupAggKind::CountStar | DictGroupAggKind::CountSameCol => {}
            }
        }
        Self(bits)
    }

    /// Returns whether weighted byte-length sums are demanded.
    #[inline]
    #[must_use]
    pub(super) const fn byte_sum(self) -> bool {
        (self.0 & Self::BYTE_SUM) != 0
    }

    /// Returns whether byte-length min/max bounds are demanded.
    #[inline]
    #[must_use]
    pub(super) const fn byte_minmax(self) -> bool {
        (self.0 & Self::BYTE_MINMAX) != 0
    }

    /// Returns whether weighted char-length sums are demanded.
    #[inline]
    #[must_use]
    pub(super) const fn char_sum(self) -> bool {
        (self.0 & Self::CHAR_SUM) != 0
    }

    /// Returns whether char-length min/max bounds are demanded.
    #[inline]
    #[must_use]
    pub(super) const fn char_minmax(self) -> bool {
        (self.0 & Self::CHAR_MINMAX) != 0
    }

    /// Returns whether `MIN(col)` extremum tracking is demanded.
    #[inline]
    #[must_use]
    pub(super) const fn min_ext(self) -> bool {
        (self.0 & Self::MIN_EXT) != 0
    }

    /// Returns whether `MAX(col)` extremum tracking is demanded.
    #[inline]
    #[must_use]
    pub(super) const fn max_ext(self) -> bool {
        (self.0 & Self::MAX_EXT) != 0
    }

    /// Returns whether any length metric lane is demanded.
    #[inline]
    #[must_use]
    pub(super) const fn any_length(self) -> bool {
        (self.0 & (Self::BYTE_SUM | Self::BYTE_MINMAX | Self::CHAR_SUM | Self::CHAR_MINMAX)) != 0
    }
}

/// Pair returned by [`DerivedDictKeyCache`] lookups bundling the cached
/// per-code fingerprints with the optional per-dictionary exact derived-group
/// map.
pub(super) struct CachedPrefixDelimLookup {
    /// Cached per-code 128-bit derived fingerprints.
    pub(super) dict: Arc<CachedPrefixDelimDict>,
    /// Optional per-dictionary exact derived-group map.
    pub(super) groups: Option<Arc<CachedDerivedDictGroups>>,
}

/// Resolved metadata for the first code of a prefix-delim run inside
/// [`PrefixDelimChunkCursor::resolve_run_head`].
pub(super) struct ResolvedRunHead {
    /// 128-bit derived key fingerprint `[fp_lo, fp_hi]`.
    pub(super) fp: [u64; 2],
    /// Pre-extracted compact representative (inline or prefix summary).
    pub(super) compact: CompactDerivedRep,
    /// Original dictionary entry byte length (when demanded).
    pub(super) blen: u64,
    /// Original dictionary entry UTF-8 char length (when demanded).
    pub(super) clen: u64,
}

impl LocalDerivedFold {
    /// Computes exact byte footprint required for a [`LocalDerivedFold`] over
    /// `num_groups` local groups with at most `max_touched` live groups.
    #[inline]
    #[must_use]
    pub(super) fn required_bytes(
        num_groups: usize,
        max_touched: usize,
        demand: LocalDerivedFoldDemand,
    ) -> usize {
        let mut total = num_groups
            .saturating_mul(size_of::<u64>())
            .saturating_add(max_touched.saturating_mul(size_of::<u32>()));
        if demand.byte_sum() {
            total = total.saturating_add(num_groups.saturating_mul(size_of::<u128>()));
        }
        if demand.byte_minmax() {
            total = total.saturating_add(num_groups.saturating_mul(size_of::<(u64, u64)>()));
        }
        if demand.char_sum() {
            total = total.saturating_add(num_groups.saturating_mul(size_of::<u128>()));
        }
        if demand.char_minmax() {
            total = total.saturating_add(num_groups.saturating_mul(size_of::<(u64, u64)>()));
        }
        if demand.min_ext() {
            total = total.saturating_add(num_groups.saturating_mul(size_of::<u32>()));
        }
        if demand.max_ext() {
            total = total.saturating_add(num_groups.saturating_mul(size_of::<u32>()));
        }
        total
    }

    /// Allocates zero-initialized dense fold lanes fallibly for `num_groups`,
    /// returning `None` if the allocator refuses any buffer.
    #[must_use]
    pub(super) fn try_new(
        num_groups: usize,
        max_touched: usize,
        demand: LocalDerivedFoldDemand,
    ) -> Option<Self> {
        let alloc_vec = |len: usize, init: u64| -> Option<Vec<u64>> {
            let mut v = Vec::new();
            v.try_reserve_exact(len).ok()?;
            v.resize(len, init);
            Some(v)
        };
        let counts = alloc_vec(num_groups, 0)?;
        let mut touched = Vec::new();
        touched.try_reserve_exact(max_touched).ok()?;

        let mut byte_sum = Vec::new();
        if demand.byte_sum() {
            byte_sum.try_reserve_exact(num_groups).ok()?;
            byte_sum.resize(num_groups, 0);
        }
        let mut byte_minmax = Vec::new();
        if demand.byte_minmax() {
            byte_minmax.try_reserve_exact(num_groups).ok()?;
            byte_minmax.resize(num_groups, (LEN_MINMAX_EMPTY, 0));
        }
        let mut char_sum = Vec::new();
        if demand.char_sum() {
            char_sum.try_reserve_exact(num_groups).ok()?;
            char_sum.resize(num_groups, 0);
        }
        let mut char_minmax = Vec::new();
        if demand.char_minmax() {
            char_minmax.try_reserve_exact(num_groups).ok()?;
            char_minmax.resize(num_groups, (LEN_MINMAX_EMPTY, 0));
        }
        let mut min_code = Vec::new();
        if demand.min_ext() {
            min_code.try_reserve_exact(num_groups).ok()?;
            min_code.resize(num_groups, u32::MAX);
        }
        let mut max_code = Vec::new();
        if demand.max_ext() {
            max_code.try_reserve_exact(num_groups).ok()?;
            max_code.resize(num_groups, u32::MAX);
        }
        Some(Self {
            counts,
            touched,
            byte_sum,
            byte_minmax,
            char_sum,
            char_minmax,
            min_code,
            max_code,
        })
    }

    /// Returns exact allocated heap bytes held by this fold scratch.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.counts
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(self.touched.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(self.byte_sum.capacity().saturating_mul(size_of::<u128>()))
            .saturating_add(
                self.byte_minmax
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64)>()),
            )
            .saturating_add(self.char_sum.capacity().saturating_mul(size_of::<u128>()))
            .saturating_add(
                self.char_minmax
                    .capacity()
                    .saturating_mul(size_of::<(u64, u64)>()),
            )
            .saturating_add(self.min_code.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(self.max_code.capacity().saturating_mul(size_of::<u32>()))
    }

    /// Accumulates optional length metrics for one weighted `(code, freq)` pair
    /// into local group `lg_idx`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary length or front-coded resolution errors.
    fn fold_code_lengths(
        &mut self,
        lg_idx: usize,
        (code, freq): (u32, u64),
        dict_slice: &DictValuesSlice,
        demand: LocalDerivedFoldDemand,
        fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
        #[cfg(test)] char_len_evals: &mut usize,
    ) -> DataFusionResult<()> {
        if (demand.byte_sum() || demand.byte_minmax())
            && let Some(blen) = dict_slice.byte_len(code)?
        {
            if demand.byte_sum() {
                self.byte_sum[lg_idx] = self.byte_sum[lg_idx]
                    .saturating_add(u128::from(blen).saturating_mul(u128::from(freq)));
            }
            if demand.byte_minmax() {
                let mm = &mut self.byte_minmax[lg_idx];
                mm.0 = mm.0.min(blen);
                mm.1 = mm.1.max(blen);
            }
        }
        if demand.char_sum() || demand.char_minmax() {
            let opt_clen = if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
                let sc = fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
                fp_entry.with_resolved_entry_bytes(code, sc, |opt| {
                    opt.map(|b| {
                        #[cfg(test)]
                        {
                            *char_len_evals = char_len_evals.saturating_add(1);
                        }
                        u64::try_from(utf8_char_len(b)).unwrap_or(u64::MAX)
                    })
                })?
            } else {
                dict_slice.get_opt_bytes(code)?.map(|b| {
                    #[cfg(test)]
                    {
                        *char_len_evals = char_len_evals.saturating_add(1);
                    }
                    u64::try_from(utf8_char_len(b)).unwrap_or(u64::MAX)
                })
            };
            if let Some(clen) = opt_clen {
                if demand.char_sum() {
                    self.char_sum[lg_idx] = self.char_sum[lg_idx]
                        .saturating_add(u128::from(clen).saturating_mul(u128::from(freq)));
                }
                if demand.char_minmax() {
                    let mm = &mut self.char_minmax[lg_idx];
                    mm.0 = mm.0.min(clen);
                    mm.1 = mm.1.max(clen);
                }
            }
        }
        Ok(())
    }

    /// Updates local `MIN`/`MAX` extremum codes for `lg_idx` from `code`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary byte-lookup errors on unsorted dictionaries.
    fn fold_code_extremums(
        &mut self,
        lg_idx: usize,
        code: u32,
        first_visit: bool,
        is_sorted: bool,
        dict_slice: &DictValuesSlice,
        demand: LocalDerivedFoldDemand,
    ) -> DataFusionResult<()> {
        if first_visit {
            if demand.min_ext() {
                self.min_code[lg_idx] = code;
            }
            if demand.max_ext() {
                self.max_code[lg_idx] = code;
            }
            return Ok(());
        }
        if is_sorted {
            if demand.min_ext() {
                self.min_code[lg_idx] = self.min_code[lg_idx].min(code);
            }
            if demand.max_ext() {
                self.max_code[lg_idx] = self.max_code[lg_idx].max(code);
            }
            return Ok(());
        }
        let Some(cand_bytes) = dict_slice.get_opt_bytes(code)? else {
            return Ok(());
        };
        if demand.min_ext() {
            let cur_code = self.min_code[lg_idx];
            if dict_slice
                .get_opt_bytes(cur_code)?
                .is_none_or(|cur_bytes| cand_bytes < cur_bytes)
            {
                self.min_code[lg_idx] = code;
            }
        }
        if demand.max_ext() {
            let cur_code = self.max_code[lg_idx];
            if dict_slice
                .get_opt_bytes(cur_code)?
                .is_none_or(|cur_bytes| cand_bytes > cur_bytes)
            {
                self.max_code[lg_idx] = code;
            }
        }
        Ok(())
    }

    /// Folds all weighted live dictionary codes in `valid_touched` into dense
    /// per-local-group accumulators in one pass.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    pub(super) fn fold_codes(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        (valid_touched, code_to_local): (&[u32], &[u32]),
        demand: LocalDerivedFoldDemand,
        cancel: Option<&CancellationToken>,
        #[cfg(test)] char_len_evals: &mut usize,
    ) -> DataFusionResult<()> {
        let is_sorted = dict_slice.is_sorted();
        let needs_len = demand.any_length();
        let needs_ext = demand.min_ext() || demand.max_ext();
        let mut fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch> = None;

        for (i, &code) in valid_touched.iter().enumerate() {
            if (i & RADIX_CANCEL_POLL_MASK) == 0
                && cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let lg = code_to_local[code as usize];
            if lg == u32::MAX {
                continue;
            }
            let lg_idx = lg as usize;
            let freq = counter.count_of(code);
            let prev_cnt = self.counts[lg_idx];
            let first_visit = prev_cnt == 0;
            if first_visit {
                self.touched.push(lg);
            }
            self.counts[lg_idx] = prev_cnt.saturating_add(freq);
            if needs_len {
                self.fold_code_lengths(
                    lg_idx,
                    (code, freq),
                    dict_slice,
                    demand,
                    &mut fp_scratch,
                    #[cfg(test)]
                    char_len_evals,
                )?;
            }
            if needs_ext {
                self.fold_code_extremums(lg_idx, code, first_visit, is_sorted, dict_slice, demand)?;
            }
        }
        Ok(())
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
    /// Published per-dictionary exact derived-group map built in the same
    /// single sweep (published before [`Self::ready`] so readers observing
    /// `ready` observe `groups` lock-free).
    pub(super) groups: OnceLock<Arc<CachedDerivedDictGroups>>,
    /// Single-flight gate ensuring at most one concurrent builder per key.
    build_gate: Mutex<()>,
}

impl PrefixDelimCacheSlot {
    /// Creates an empty single-flight cache slot.
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            ready: OnceLock::new(),
            groups: OnceLock::new(),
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

/// Temporary single-pass builder constructing [`CachedDerivedDictGroups`]
/// alongside [`CachedPrefixDelimDict`] with single-hash deduplication and exact
/// byte-equality verification.
///
/// Degrades gracefully to disabled (`None` result, 0 retained bytes) if
/// memory-pool headroom is tight, never failing a query or leaking reservations.
struct LocalDictGroupBuilder<'a> {
    /// Disabled once memory admission or fallible allocation refuses growth.
    disabled: bool,
    /// Dense `code -> local_group_id` map (`u32::MAX` for SQL `NULL`).
    code_to_local: Vec<u32>,
    /// Canonical representative dictionary code per local derived group.
    rep_codes: Vec<u32>,
    /// Exact 128-bit fingerprint `[fp_lo, fp_hi]` per local derived group.
    group_fps: Vec<[u64; 2]>,
    /// Compact representative (`Inline` / `PrefixOnly`) per local derived group.
    group_compact: Vec<CompactDerivedRep>,
    /// Temporary SIMD tag table indexing `table_hash(fp_lo) -> local_group_id`.
    table: FlatTagTable<u32>,
    /// Temporary zero-copy derived slices for `Flat`/`VarBinView` exact equality.
    borrowed_bytes: Vec<&'a [u8]>,
    /// Temporary `(offset, len)` spans into [`Self::long_arena`] for front-coded
    /// entries exceeding [`COMPACT_DERIVED_INLINE_MAX`].
    long_spans: Vec<(u32, u32)>,
    /// Temporary byte arena for front-coded entries exceeding
    /// [`COMPACT_DERIVED_INLINE_MAX`] (dropped before publication).
    long_arena: Vec<u8>,
    /// Seeded primary 64-bit hasher matching `fp128_bytes(out)[0]`.
    primary_hasher: LocalByteHasher,
    /// Continuous reservation for output [`CachedDerivedDictGroups`] vectors.
    groups_res: FusedReservation,
    /// Temporary reservation for [`Self::table`] and equality scratch (dropped on finish).
    build_res: FusedReservation,
}

impl<'a> LocalDictGroupBuilder<'a> {
    /// Attempts to initialize a builder pre-admitting `code_to_local` for
    /// `dict_len`, returning a disabled zero-byte builder if `pool` refuses.
    fn new(dict_len: usize, pool: &Arc<dyn MemoryPool>) -> Self {
        let mut groups_res = FusedReservation::new("FusedDictGroupExec[derived_dict_groups]", pool);
        let build_res =
            FusedReservation::new("FusedDictGroupExec[derived_dict_groups_build]", pool);
        let code_bytes = dict_len.saturating_mul(size_of::<u32>());
        let mut code_to_local = Vec::new();
        let disabled = groups_res.sync_exact(code_bytes).is_err()
            || code_to_local.try_reserve_exact(dict_len).is_err();
        if disabled {
            let _ = groups_res.sync_exact(0);
            code_to_local = Vec::new();
        }
        Self {
            disabled,
            code_to_local,
            rep_codes: Vec::new(),
            group_fps: Vec::new(),
            group_compact: Vec::new(),
            table: FlatTagTable::new(),
            borrowed_bytes: Vec::new(),
            long_spans: Vec::new(),
            long_arena: Vec::new(),
            primary_hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            groups_res,
            build_res,
        }
    }

    /// Releases all buffers and resets both reservations to zero.
    fn disable(&mut self) {
        self.disabled = true;
        self.code_to_local = Vec::new();
        self.rep_codes = Vec::new();
        self.group_fps = Vec::new();
        self.group_compact = Vec::new();
        self.table = FlatTagTable::new();
        self.borrowed_bytes = Vec::new();
        self.long_spans = Vec::new();
        self.long_arena = Vec::new();
        let _ = self.groups_res.sync_exact(0);
        let _ = self.build_res.sync_exact(0);
    }

    /// Computes exact live heap bytes of the retained output vectors.
    #[inline]
    fn output_bytes(&self) -> usize {
        self.code_to_local
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.rep_codes.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(
                self.group_fps
                    .capacity()
                    .saturating_mul(size_of::<[u64; 2]>()),
            )
            .saturating_add(
                self.group_compact
                    .capacity()
                    .saturating_mul(size_of::<CompactDerivedRep>()),
            )
    }

    /// Computes exact live heap bytes of the temporary build scratch.
    #[inline]
    fn scratch_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.borrowed_bytes
                    .capacity()
                    .saturating_mul(size_of::<&'a [u8]>()),
            )
            .saturating_add(
                self.long_spans
                    .capacity()
                    .saturating_mul(size_of::<(u32, u32)>()),
            )
            .saturating_add(self.long_arena.capacity())
    }

    /// Pre-admits growth for one additional local group in output vectors and
    /// temporary build structures (`borrowed_mode` selects `borrowed_bytes` vs
    /// `long_spans` + `extra_long_bytes`).
    fn pre_admit_one_group(&mut self, borrowed_mode: bool, extra_long_bytes: usize) -> bool {
        let next_len = self.rep_codes.len().saturating_add(1);
        let vec_peak = |old_cap: usize, elem_size: usize| -> usize {
            if next_len <= old_cap {
                return 0;
            }
            let next_cap = next_len
                .next_power_of_two()
                .max(old_cap.saturating_mul(2))
                .max(4);
            next_cap.saturating_mul(elem_size)
        };
        let out_peak = self
            .output_bytes()
            .saturating_add(vec_peak(self.rep_codes.capacity(), size_of::<u32>()))
            .saturating_add(vec_peak(self.group_fps.capacity(), size_of::<[u64; 2]>()))
            .saturating_add(vec_peak(
                self.group_compact.capacity(),
                size_of::<CompactDerivedRep>(),
            ));
        if self.groups_res.sync_exact(out_peak).is_err() {
            self.disable();
            return false;
        }
        let table_growth = if next_len > self.table.capacity() {
            estimate_flat_tag_table_bytes(next_len)
                .max(self.table.allocation_size().saturating_mul(2))
        } else {
            0
        };
        let meta_growth = if borrowed_mode {
            vec_peak(self.borrowed_bytes.capacity(), size_of::<&'a [u8]>())
        } else {
            vec_peak(self.long_spans.capacity(), size_of::<(u32, u32)>())
        };
        let arena_growth = if extra_long_bytes > 0
            && self.long_arena.len().saturating_add(extra_long_bytes) > self.long_arena.capacity()
        {
            let new_len = self.long_arena.len().saturating_add(extra_long_bytes);
            new_len
                .next_power_of_two()
                .max(self.long_arena.capacity().saturating_mul(2))
        } else {
            0
        };
        let scratch_peak = self
            .scratch_bytes()
            .saturating_add(table_growth)
            .saturating_add(meta_growth)
            .saturating_add(arena_growth);
        if self.build_res.sync_exact(scratch_peak).is_err() {
            self.disable();
            return false;
        }
        true
    }

    /// Records a SQL `NULL` code entry.
    #[inline]
    fn push_null(&mut self) {
        if !self.disabled {
            self.code_to_local.push(u32::MAX);
        }
    }

    /// Records a code whose derived key was already proven equal to `local_gid`.
    #[inline]
    fn push_existing(&mut self, local_gid: u32) {
        if !self.disabled {
            self.code_to_local.push(local_gid);
        }
    }

    /// Deduplicates `out_slice` borrowed from a `Flat`/`VarBinView` dictionary
    /// using a single primary 64-bit hash on hits and exact byte equality,
    /// returning `(fp128, local_gid)`.
    fn intern_borrowed(&mut self, code: u32, out_slice: &'a [u8]) -> ([u64; 2], u32) {
        if self.disabled {
            return (crate::oracle::vortex_scan::fp128_bytes(out_slice), u32::MAX);
        }
        let fp_lo = self.primary_hasher.hash_bytes(out_slice);
        let th = table_hash(fp_lo);
        if let Some(&lg) = self.table.find(th, |&cand| {
            let idx = cand as usize;
            self.group_fps[idx][0] == fp_lo && self.borrowed_bytes[idx] == out_slice
        }) {
            self.code_to_local.push(lg);
            return (self.group_fps[lg as usize], lg);
        }
        let fp = crate::oracle::vortex_scan::fp128_bytes(out_slice);
        if !self.pre_admit_one_group(true, 0) {
            return (fp, u32::MAX);
        }
        let Ok(lg) = u32::try_from(self.rep_codes.len()) else {
            self.disable();
            return (fp, u32::MAX);
        };
        self.rep_codes.push(code);
        self.group_fps.push(fp);
        self.group_compact
            .push(CompactDerivedRep::from_bytes_no_arena(out_slice));
        self.borrowed_bytes.push(out_slice);
        let group_fps = &self.group_fps;
        let borrowed = &self.borrowed_bytes;
        let _ = self.table.get_or_insert_with(
            th,
            |&cand| {
                let idx = cand as usize;
                group_fps[idx][0] == fp_lo && borrowed[idx] == out_slice
            },
            |&cand| table_hash(group_fps[cand as usize][0]),
            || lg,
        );
        self.code_to_local.push(lg);
        let _ = self.groups_res.sync_exact(self.output_bytes());
        let _ = self.build_res.sync_exact(self.scratch_bytes());
        (fp, lg)
    }

    /// Deduplicates a streamed front-coded derived slice `out_slice` (valid
    /// only for this callback invocation) using exact inline or temporary-arena
    /// byte equality, returning `(fp128, local_gid)`.
    fn intern_streamed(&mut self, code: u32, out_slice: &[u8]) -> ([u64; 2], u32) {
        if self.disabled {
            return (crate::oracle::vortex_scan::fp128_bytes(out_slice), u32::MAX);
        }
        let fp_lo = self.primary_hasher.hash_bytes(out_slice);
        let th = table_hash(fp_lo);
        let is_inline = out_slice.len() <= COMPACT_DERIVED_INLINE_MAX;
        if let Some(&lg) = self.table.find(th, |&cand| {
            let idx = cand as usize;
            if self.group_fps[idx][0] != fp_lo {
                return false;
            }
            if is_inline {
                self.group_compact[idx].inline_bytes() == Some(out_slice)
            } else {
                let (off, len) = self.long_spans[idx];
                len != u32::MAX
                    && &self.long_arena[off as usize..off as usize + len as usize] == out_slice
            }
        }) {
            self.code_to_local.push(lg);
            return (self.group_fps[lg as usize], lg);
        }
        let fp = crate::oracle::vortex_scan::fp128_bytes(out_slice);
        let extra_long = if is_inline { 0 } else { out_slice.len() };
        if !self.pre_admit_one_group(false, extra_long) {
            return (fp, u32::MAX);
        }
        let Ok(lg) = u32::try_from(self.rep_codes.len()) else {
            self.disable();
            return (fp, u32::MAX);
        };
        let span = if is_inline {
            (0_u32, u32::MAX)
        } else if let Some(end) = self
            .long_arena
            .len()
            .checked_add(out_slice.len())
            .filter(|&e| u32::try_from(e).is_ok())
        {
            let off = u32::try_from(self.long_arena.len()).expect("checked <= u32::MAX");
            let len = u32::try_from(end - self.long_arena.len()).expect("checked <= u32::MAX");
            self.long_arena.extend_from_slice(out_slice);
            (off, len)
        } else {
            (0_u32, u32::MAX)
        };
        self.rep_codes.push(code);
        self.group_fps.push(fp);
        self.group_compact
            .push(CompactDerivedRep::from_bytes_no_arena(out_slice));
        self.long_spans.push(span);
        if is_inline || span.1 != u32::MAX {
            let group_fps = &self.group_fps;
            let group_compact = &self.group_compact;
            let long_spans = &self.long_spans;
            let long_arena = &self.long_arena;
            let _ = self.table.get_or_insert_with(
                th,
                |&cand| {
                    let idx = cand as usize;
                    if group_fps[idx][0] != fp_lo {
                        return false;
                    }
                    if is_inline {
                        group_compact[idx].inline_bytes() == Some(out_slice)
                    } else {
                        let (off, len) = long_spans[idx];
                        len != u32::MAX
                            && &long_arena[off as usize..off as usize + len as usize] == out_slice
                    }
                },
                |&cand| table_hash(group_fps[cand as usize][0]),
                || lg,
            );
        }
        self.code_to_local.push(lg);
        let _ = self.groups_res.sync_exact(self.output_bytes());
        let _ = self.build_res.sync_exact(self.scratch_bytes());
        (fp, lg)
    }

    /// Drops all temporary build scratch and publishes the finalized
    /// [`CachedDerivedDictGroups`] if enabled.
    fn finish(mut self) -> Option<Arc<CachedDerivedDictGroups>> {
        self.table = FlatTagTable::new();
        self.borrowed_bytes = Vec::new();
        self.long_spans = Vec::new();
        self.long_arena = Vec::new();
        let _ = self.build_res.sync_exact(0);
        if self.disabled {
            return None;
        }
        let exact = self.output_bytes();
        if self.groups_res.sync_exact(exact).is_err() {
            return None;
        }
        Some(Arc::new(CachedDerivedDictGroups {
            code_to_local: self.code_to_local,
            rep_codes: self.rep_codes,
            group_fps: self.group_fps,
            group_compact: self.group_compact,
            _reservation: self.groups_res,
        }))
    }
}

/// Reusable adjacent-value buffer for streaming front-coded dictionary entries
/// with exact memory-pool pre-admission.
struct StreamedPrevDerivedBuf {
    /// Previously extracted derived key bytes.
    bytes: Vec<u8>,
    /// Fingerprint and local group ID of [`Self::bytes`] when valid.
    fp_and_lg: Option<([u64; 2], u32)>,
    /// Continuous memory reservation covering [`Self::bytes`] capacity.
    reservation: FusedReservation,
}

impl StreamedPrevDerivedBuf {
    /// Creates an empty buffer backed by `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            bytes: Vec::new(),
            fp_and_lg: None,
            reservation: FusedReservation::new("FusedDictGroupExec[derived_prev_scratch]", pool),
        }
    }

    /// Clears the cached adjacent value and fingerprint after a `NULL` code.
    #[inline]
    fn clear(&mut self) {
        self.fp_and_lg = None;
        self.bytes.clear();
    }

    /// Returns `(reused, fp, local_gid)` for `out_slice`, reusing the adjacent
    /// value's fingerprint and local group ID on byte match or deduplicating
    /// through `local_builder` and growing the buffer with pre-admission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `self.reservation`
    /// or the allocator refuses buffer growth.
    fn resolve_or_update(
        &mut self,
        code: u32,
        out_slice: &[u8],
        local_builder: &mut LocalDictGroupBuilder<'_>,
    ) -> DataFusionResult<(bool, [u64; 2])> {
        if let Some((pfp, plg)) = self.fp_and_lg
            && self.bytes.as_slice() == out_slice
        {
            local_builder.push_existing(plg);
            return Ok((true, pfp));
        }
        let (computed, lg) = local_builder.intern_streamed(code, out_slice);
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
        self.fp_and_lg = Some((computed, lg));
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

    /// Looks up an already-built [`CachedPrefixDelimDict`] and optional
    /// [`CachedDerivedDictGroups`] by dictionary identity without populating
    /// on miss.
    pub(super) fn get_if_cached_with_groups(
        &self,
        key: (u8, usize, usize),
    ) -> Option<CachedPrefixDelimLookup> {
        let guard = self.entries.read().ok()?;
        let slot = guard.slots.get(&key)?;
        let dict = slot.ready.get().map(Arc::clone)?;
        let groups = slot.groups.get().map(Arc::clone);
        #[cfg(test)]
        self.hits.fetch_add(1, AtomicOrdering::Relaxed);
        Some(CachedPrefixDelimLookup { dict, groups })
    }

    /// Looks up an already-built [`CachedPrefixDelimDict`] by dictionary
    /// identity without populating on miss.
    #[cfg(test)]
    pub(super) fn get_if_cached(
        &self,
        key: (u8, usize, usize),
    ) -> Option<Arc<CachedPrefixDelimDict>> {
        self.get_if_cached_with_groups(key).map(|l| l.dict)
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

    /// Streams front-coded dictionary entries into `state` and `local_builder`
    /// with an `O(max_derived_len)` adjacent-value buffer and zero full
    /// `FlatDict` expansion.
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
        local_builder: &mut LocalDictGroupBuilder<'_>,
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
                    local_builder.push_null();
                    prev.clear();
                    return Ok(());
                };
                let (out_slice, _) =
                    extract_prefix_delim_bytes(bytes, pattern, state.check_tail_newline);
                let (reused, fp) = prev.resolve_or_update(code, out_slice, local_builder)?;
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

    /// Sweeps a non-null flat dictionary slice directly over contiguous offsets
    /// and bytes with prefix memoization and single-hash local deduplication.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation.
    fn populate_flat_non_null_fingerprints<'a>(
        flat: &'a crate::storage::file_cache::FlatDict,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
        state: &mut PrefixDelimBuildState,
        local_builder: &mut LocalDictGroupBuilder<'a>,
    ) -> DataFusionResult<()> {
        let mut prev_match: Option<(&'a [u8], [u64; 2], u32)> = None;
        let mut prev_out: Option<(&'a [u8], [u64; 2], u32)> = None;
        let offsets = &flat.offsets;
        let payload = &flat.bytes;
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
            let start = offsets[idx] as usize;
            let end = offsets[idx + 1] as usize;
            let bytes = &payload[start..end];
            if let Some((prefix_bytes, prev_fp, prev_lg)) = prev_match
                && bytes.starts_with(prefix_bytes)
                && (!state.check_tail_newline || !bytes[prefix_bytes.len()..].contains(&b'\n'))
            {
                state.fingerprints.push(prev_fp);
                local_builder.push_existing(prev_lg);
                #[cfg(test)]
                {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
                continue;
            }
            let (out_slice, matched_span) =
                extract_prefix_delim_bytes(bytes, pattern, state.check_tail_newline);
            let (fp, lg) = if let Some((p_out, p_fp, p_lg)) = prev_out
                && p_out == out_slice
            {
                #[cfg(test)]
                {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
                local_builder.push_existing(p_lg);
                (p_fp, p_lg)
            } else {
                let code = u32::try_from(idx).expect("dictionary code fits in u32");
                let (computed, new_lg) = local_builder.intern_borrowed(code, out_slice);
                prev_out = Some((out_slice, computed, new_lg));
                (computed, new_lg)
            };
            state.fingerprints.push(fp);
            prev_match = matched_span.map(|(_, slash_pos)| (&bytes[..=slash_pos], fp, lg));
        }
        Ok(())
    }

    /// Sweeps a flat or `VarBinView` dictionary slice in one pass into `state`
    /// and `local_builder`, reusing adjacent prefix matches and single-hash
    /// local deduplication regardless of dictionary sort order.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    fn populate_slice_fingerprints<'a>(
        dict_slice: &'a DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
        state: &mut PrefixDelimBuildState,
        local_builder: &mut LocalDictGroupBuilder<'a>,
    ) -> DataFusionResult<()> {
        if let DictValuesSlice::Flat(retained) = dict_slice
            && !retained.has_nulls()
        {
            return Self::populate_flat_non_null_fingerprints(
                retained.flat(),
                pattern,
                cancel,
                state,
                local_builder,
            );
        }
        let mut prev_match: Option<(&'a [u8], [u64; 2], u32)> = None;
        let mut prev_out: Option<(&'a [u8], [u64; 2], u32)> = None;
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
                local_builder.push_null();
                prev_match = None;
                prev_out = None;
                continue;
            };
            if let Some((prefix_bytes, prev_fp, prev_lg)) = prev_match
                && bytes.starts_with(prefix_bytes)
                && (!state.check_tail_newline || !bytes[prefix_bytes.len()..].contains(&b'\n'))
            {
                state.fingerprints.push(prev_fp);
                local_builder.push_existing(prev_lg);
                #[cfg(test)]
                {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
                continue;
            }
            let (out_slice, matched_span) =
                extract_prefix_delim_bytes(bytes, pattern, state.check_tail_newline);
            let (fp, lg) = if let Some((p_out, p_fp, p_lg)) = prev_out
                && p_out == out_slice
            {
                #[cfg(test)]
                {
                    state.adjacent_reuses = state.adjacent_reuses.saturating_add(1);
                }
                local_builder.push_existing(p_lg);
                (p_fp, p_lg)
            } else {
                let (computed, new_lg) = local_builder.intern_borrowed(code, out_slice);
                prev_out = Some((out_slice, computed, new_lg));
                (computed, new_lg)
            };
            state.fingerprints.push(fp);
            prev_match = matched_span.map(|(_, slash_pos)| (&bytes[..=slash_pos], fp, lg));
        }
        Ok(())
    }

    /// Returns the cached [`CachedPrefixDelimDict`] and optional
    /// [`CachedDerivedDictGroups`] for `dict_slice`, coordinating concurrent
    /// misses per `identity_key()` via a single-flight slot so only one worker
    /// builds and hashes the table.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    pub(super) fn get_or_build_prefix_delim_with_groups(
        &self,
        dict_slice: &DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Option<CachedPrefixDelimLookup>> {
        let key = dict_slice.identity_key();
        if let Some(cached) = self.get_if_cached_with_groups(key) {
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
            return Ok(Some(CachedPrefixDelimLookup {
                dict: Arc::clone(existing),
                groups: slot.groups.get().map(Arc::clone),
            }));
        }

        let Some(built) = self.build_prefix_delim_entry(dict_slice, pattern, cancel)? else {
            return Ok(None);
        };
        if let Some(ref built_groups) = built.groups {
            let _ = slot.groups.set(Arc::clone(built_groups));
        }
        let _ = slot.ready.set(Arc::clone(&built.dict));
        #[cfg(test)]
        self.misses.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Some(built))
    }

    /// Builds a fresh cached fingerprint table and optional local derived-group
    /// table for `dict_slice` under the per-slot build lock.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cooperative cancellation or
    /// propagates dictionary lookup errors.
    fn build_prefix_delim_entry(
        &self,
        dict_slice: &DictValuesSlice,
        pattern: PrefixDelimPattern,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Option<CachedPrefixDelimLookup>> {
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
        let mut local_builder = LocalDictGroupBuilder::new(dict_len, &self.pool);

        if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
            if !self.populate_front_coded_fingerprints(
                fp_entry,
                pattern,
                cancel,
                &mut state,
                &mut local_builder,
            )? {
                return Ok(None);
            }
        } else {
            Self::populate_slice_fingerprints(
                dict_slice,
                pattern,
                cancel,
                &mut state,
                &mut local_builder,
            )?;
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

        let groups = local_builder.finish();
        let dict = Arc::new(CachedPrefixDelimDict {
            fingerprints: state.fingerprints,
            validity,
            _pin: dict_slice.clone(),
            _reservation: reservation,
            #[cfg(test)]
            adjacent_reuses: state.adjacent_reuses,
            #[cfg(test)]
            entries_visited: state.entries_visited,
        });
        Ok(Some(CachedPrefixDelimLookup { dict, groups }))
    }

    /// Returns the cached [`CachedPrefixDelimDict`] for `dict_slice`,
    /// delegating to [`Self::get_or_build_prefix_delim_with_groups`].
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
        Ok(self
            .get_or_build_prefix_delim_with_groups(dict_slice, pattern, cancel)?
            .map(|l| l.dict))
    }
}

/// Resolves exact derived bytes of `code` inside `dict_slice` under `pattern`
/// and invokes `f` with the optional derived slice, reusing `fp_scratch` on
/// front-coded dictionaries.
///
/// # Errors
///
/// Propagates dictionary lookup or front-coded resolution errors.
fn with_slice_code_derived_bytes<R>(
    dict_slice: &DictValuesSlice,
    code: u32,
    pattern: PrefixDelimPattern,
    check_tail_newline: bool,
    fp_scratch: &mut Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    f: impl FnOnce(Option<&[u8]>) -> R,
) -> DataFusionResult<R> {
    if let DictValuesSlice::FrontCodedFingerprints(fp_entry) = dict_slice {
        let scratch = fp_scratch.get_or_insert_with(|| fp_entry.resolution_scratch());
        fp_entry.with_resolved_entry_bytes(code, scratch, |opt| {
            let derived = opt.map(|b| extract_prefix_delim_bytes(b, pattern, check_tail_newline).0);
            f(derived)
        })
    } else {
        let derived = dict_slice
            .get_opt_bytes(code)?
            .map(|b| extract_prefix_delim_bytes(b, pattern, check_tail_newline).0);
        Ok(f(derived))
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

/// Stateful streaming cursor for native [`PrefixDelimPattern`] run collection
/// across a chunk of live dictionary codes.
pub(super) struct PrefixDelimChunkCursor<'a> {
    /// Optional query-scoped cached `Fp128` key-image table for this slice.
    cached: Option<&'a CachedPrefixDelimDict>,
    /// Optional per-dictionary exact derived-group map (`O(1)` equality).
    groups: Option<&'a CachedDerivedDictGroups>,
    /// Compiled prefix-delimiter extraction pattern.
    pub(super) pattern: PrefixDelimPattern,
    /// Whether the underlying dictionary is lexically sorted.
    pub(super) is_sorted: bool,
    /// Whether dictionary values may contain embedded newlines.
    check_tail_newline: bool,
    /// Reusable front-coded restart-block decode scratch.
    fp_scratch: Option<crate::oracle::vortex_scan::FrontCodedResolveScratch>,
    /// Cached derived bytes of the active run head (populated at most once per
    /// run so subsequent codes never re-resolve `first_code`).
    head_buf: Vec<u8>,
    /// Whether [`Self::head_buf`] holds the active run head's exact derived bytes.
    head_buf_valid: bool,
    /// Reusable buffer for uncached lookahead derived bytes.
    cand_buf: Vec<u8>,
    /// Child reservation governing [`Self::head_buf`] and [`Self::cand_buf`],
    /// declared after both buffers so heap allocations drop before pool credits
    /// are released.
    buf_res: Option<FusedReservation>,
    /// Lookahead uncached evaluation carried from the end of the previous run.
    pub(super) pending_next: Option<(u32, [u64; 2], u64, u64)>,
}

impl<'a> PrefixDelimChunkCursor<'a> {
    /// Creates a fresh cursor for one dictionary flush.
    #[must_use]
    pub(super) fn new(
        cached: Option<&'a CachedPrefixDelimDict>,
        groups: Option<&'a CachedDerivedDictGroups>,
        pattern: PrefixDelimPattern,
        is_sorted: bool,
        check_tail_newline: bool,
        buf_res: Option<FusedReservation>,
    ) -> Self {
        Self {
            cached,
            groups,
            pattern,
            is_sorted,
            check_tail_newline,
            fp_scratch: None,
            head_buf: Vec::new(),
            head_buf_valid: false,
            cand_buf: Vec::new(),
            buf_res,
            pending_next: None,
        }
    }

    /// Returns the best compact representative available for the completed run.
    #[inline]
    #[must_use]
    pub(super) fn final_head_compact(&self, initial: CompactDerivedRep) -> CompactDerivedRep {
        if initial != CompactDerivedRep::Unresolved {
            return initial;
        }
        if self.head_buf_valid {
            return CompactDerivedRep::from_bytes_no_arena(&self.head_buf);
        }
        CompactDerivedRep::Unresolved
    }

    /// Resolves [`ResolvedRunHead`] for the first code of a run, returning
    /// `Ok(None)` when `first_code` is SQL `NULL`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary lookup or front-coded resolution errors.
    pub(super) fn resolve_run_head(
        &mut self,
        acc: &mut DictGroupAccumulator,
        dict_slice: &DictValuesSlice,
        first_code: u32,
    ) -> DataFusionResult<Option<ResolvedRunHead>> {
        self.head_buf_valid = false;
        if let Some(groups) = self.groups {
            let lg = groups.code_to_local[first_code as usize];
            if lg == u32::MAX {
                return Ok(None);
            }
            let Some((blen, clen)) =
                acc.resolve_code_orig_lens(dict_slice, first_code, &mut self.fp_scratch)?
            else {
                return Ok(None);
            };
            let lg_idx = lg as usize;
            return Ok(Some(ResolvedRunHead {
                fp: groups.group_fps[lg_idx],
                compact: groups.group_compact[lg_idx],
                blen,
                clen,
            }));
        }
        if let Some(cdict) = self.cached {
            let Some(fp) = cdict.fp128(first_code) else {
                return Ok(None);
            };
            let Some((blen, clen)) =
                acc.resolve_code_orig_lens(dict_slice, first_code, &mut self.fp_scratch)?
            else {
                return Ok(None);
            };
            return Ok(Some(ResolvedRunHead {
                fp,
                compact: CompactDerivedRep::Unresolved,
                blen,
                clen,
            }));
        }
        if let Some((p_code, p_fp, p_blen, p_clen)) = self.pending_next.take()
            && p_code == first_code
        {
            std::mem::swap(&mut self.head_buf, &mut self.cand_buf);
            self.head_buf_valid = true;
            return Ok(Some(ResolvedRunHead {
                fp: p_fp,
                compact: CompactDerivedRep::from_bytes_no_arena(&self.head_buf),
                blen: p_blen,
                clen: p_clen,
            }));
        }
        let Some((fp, blen, clen)) = acc.eval_uncached_prefix_delim_code(
            dict_slice,
            first_code,
            (self.pattern, self.check_tail_newline),
            &mut self.fp_scratch,
            (
                &mut self.head_buf,
                self.cand_buf.capacity(),
                &mut self.buf_res,
            ),
        )?
        else {
            return Ok(None);
        };
        self.head_buf_valid = true;
        Ok(Some(ResolvedRunHead {
            fp,
            compact: CompactDerivedRep::from_bytes_no_arena(&self.head_buf),
            blen,
            clen,
        }))
    }

    /// Populates [`Self::head_buf`] for `first_code` if not yet cached, then
    /// compares `c`'s exact derived bytes against [`Self::head_buf`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing
    /// [`Self::head_buf`] exceeds the pool reservation, or propagates
    /// dictionary lookup or front-coded resolution errors.
    fn cached_codes_match(
        &mut self,
        dict_slice: &DictValuesSlice,
        first_code: u32,
        c: u32,
    ) -> DataFusionResult<bool> {
        if c == first_code {
            return Ok(true);
        }
        if !self.head_buf_valid {
            let sibling_cap = self.cand_buf.capacity();
            let loaded = with_slice_code_derived_bytes(
                dict_slice,
                first_code,
                self.pattern,
                self.check_tail_newline,
                &mut self.fp_scratch,
                |opt| -> DataFusionResult<bool> {
                    let Some(b) = opt else {
                        return Ok(false);
                    };
                    replace_admitted_byte_buf(
                        &mut self.head_buf,
                        b,
                        sibling_cap,
                        &mut self.buf_res,
                    )?;
                    Ok(true)
                },
            )??;
            if !loaded {
                return Ok(false);
            }
            self.head_buf_valid = true;
        }
        with_slice_code_derived_bytes(
            dict_slice,
            c,
            self.pattern,
            self.check_tail_newline,
            &mut self.fp_scratch,
            |opt| opt == Some(self.head_buf.as_slice()),
        )
    }

    /// Tests whether subsequent code `c` belongs to the active run headed by
    /// `(first_code, resolved_fp)`, caching `first_code`'s derived bytes at
    /// most once per run and returning `Ok(Some((byte_len, char_len)))` on
    /// match or `Ok(None)` on run boundary.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing
    /// [`Self::head_buf`] or [`Self::cand_buf`] exceeds the pool reservation,
    /// or propagates dictionary lookup or front-coded resolution errors.
    pub(super) fn try_match_next_code(
        &mut self,
        acc: &mut DictGroupAccumulator,
        dict_slice: &DictValuesSlice,
        first_code: u32,
        resolved_fp: [u64; 2],
        c: u32,
    ) -> DataFusionResult<Option<(u64, u64)>> {
        if let Some(groups) = self.groups {
            if groups.code_to_local[c as usize] == groups.code_to_local[first_code as usize] {
                return acc.resolve_code_orig_lens(dict_slice, c, &mut self.fp_scratch);
            }
            return Ok(None);
        }
        if let Some(cdict) = self.cached {
            if cdict.fp128(c) != Some(resolved_fp)
                || !self.cached_codes_match(dict_slice, first_code, c)?
            {
                return Ok(None);
            }
            return acc.resolve_code_orig_lens(dict_slice, c, &mut self.fp_scratch);
        }
        let Some((next_fp, next_blen, next_clen)) = acc.eval_uncached_prefix_delim_code(
            dict_slice,
            c,
            (self.pattern, self.check_tail_newline),
            &mut self.fp_scratch,
            (
                &mut self.cand_buf,
                self.head_buf.capacity(),
                &mut self.buf_res,
            ),
        )?
        else {
            return Ok(None);
        };
        if next_fp == resolved_fp && self.head_buf_valid && self.head_buf == self.cand_buf {
            Ok(Some((next_blen, next_clen)))
        } else {
            self.pending_next = Some((c, next_fp, next_blen, next_clen));
            Ok(None)
        }
    }
}

impl DictGroupAccumulator {
    /// Folds all weighted live codes of one dictionary into dense local groups
    /// and flushes one contribution per distinct derived group into `self`.
    ///
    /// Returns `Ok(true)` when handled, or `Ok(false)` when pool headroom or
    /// front-coded extremum constraints require chunked fallback.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if accumulator growth
    /// exceeds the pool, [`DataFusionError::Execution`] on cancellation, or
    /// propagates dictionary lookup errors.
    pub(super) fn try_consume_native_prefix_delim_local_fold(
        &mut self,
        dict_slice: &DictValuesSlice,
        counter: &SliceCodeCounter,
        (valid_touched, valid_touched_cap): (&[u32], usize),
        (groups, pattern): (&CachedDerivedDictGroups, PrefixDelimPattern),
        ctx: &super::super::DictFlushCtx<'_>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<bool> {
        let num_groups = groups.rep_codes.len();
        if valid_touched.len() <= 1
            || num_groups == 0
            || num_groups > valid_touched.len().saturating_mul(4)
            || (matches!(dict_slice, DictValuesSlice::FrontCodedFingerprints(_))
                && self.has_extremum())
        {
            return Ok(false);
        }
        let demand = LocalDerivedFoldDemand::from_aggs(&self.aggs);
        let max_touched = valid_touched.len().min(num_groups);
        let fold_est = LocalDerivedFold::required_bytes(num_groups, max_touched, demand);
        let local_bytes = valid_touched_cap
            .max(valid_touched.len())
            .saturating_mul(size_of::<u32>());
        if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            let target = (*external_bytes)
                .saturating_add(local_bytes)
                .saturating_add(self.allocated_bytes())
                .saturating_add(fold_est);
            if reservation.sync(target).is_err() {
                return Ok(false);
            }
        }
        let Some(mut fold) = LocalDerivedFold::try_new(num_groups, max_touched, demand) else {
            return Ok(false);
        };
        fold.fold_codes(
            dict_slice,
            counter,
            (valid_touched, &groups.code_to_local),
            demand,
            ctx.cancel,
            #[cfg(test)]
            &mut self.char_len_evals,
        )?;
        if let Some(diag) = ctx.work_diag {
            diag.deferred_materializations.add(valid_touched.len());
        }
        self.flush_local_derived_fold(
            dict_slice,
            groups,
            &fold,
            (pattern, demand, local_bytes),
            ctx.cancel,
            pre_admit,
        )?;
        drop(fold);
        if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
            reservation.sync(
                (*external_bytes)
                    .saturating_add(local_bytes)
                    .saturating_add(self.allocated_bytes()),
            )?;
        }
        Ok(true)
    }

    /// Applies one pre-folded local derived group `lg_idx` into `self` at
    /// `group_id`.
    ///
    /// # Errors
    ///
    /// Propagates dictionary extremum lookup errors.
    fn apply_local_fold_group(
        &mut self,
        group_id: usize,
        is_new: bool,
        lg_idx: usize,
        fold: &LocalDerivedFold,
        demand: LocalDerivedFoldDemand,
        active_dict_slot: u32,
    ) -> DataFusionResult<()> {
        if is_new {
            self.push_new_group();
        }
        let cnt = fold.counts[lg_idx];
        for lane in &mut self.count_lanes {
            lane[group_id] = lane[group_id].saturating_add(cnt);
        }
        if demand.any_length() {
            let b_sum = if demand.byte_sum() {
                fold.byte_sum[lg_idx]
            } else {
                0
            };
            let (b_min, b_max) = if demand.byte_minmax() {
                fold.byte_minmax[lg_idx]
            } else {
                (LEN_MINMAX_EMPTY, 0)
            };
            let c_sum = if demand.char_sum() {
                fold.char_sum[lg_idx]
            } else {
                0
            };
            let (c_min, c_max) = if demand.char_minmax() {
                fold.char_minmax[lg_idx]
            } else {
                (LEN_MINMAX_EMPTY, 0)
            };
            self.fold_length_run(group_id, cnt, (b_sum, b_min, b_max), (c_sum, c_min, c_max));
        }
        if demand.min_ext() {
            self.update_extremums_from_dict_code(
                group_id,
                Some(active_dict_slot),
                fold.min_code[lg_idx],
            )?;
        }
        if demand.max_ext() && (!demand.min_ext() || fold.max_code[lg_idx] != fold.min_code[lg_idx])
        {
            self.update_extremums_from_dict_code(
                group_id,
                Some(active_dict_slot),
                fold.max_code[lg_idx],
            )?;
        }
        Ok(())
    }

    /// Attempts to pre-admit `rep_arena` growth for any `PrefixOnly` (>24B)
    /// derived keys in `chunk`, returning `true` when `rep_arena` may grow.
    fn try_admit_local_chunk_rep_arena(
        &self,
        chunk: &[u32],
        groups: &CachedDerivedDictGroups,
        extra_bytes: usize,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> bool {
        let Some((reservation, external_bytes)) = pre_admit.as_mut() else {
            return true;
        };
        let rep_arena_needed: usize = chunk
            .iter()
            .map(|&lg| match groups.group_compact[lg as usize] {
                CompactDerivedRep::PrefixOnly { len, .. } => len as usize,
                _ => 0,
            })
            .sum();
        if rep_arena_needed == 0 {
            return false;
        }
        let arena_growth = self
            .derived_fp_keys
            .as_ref()
            .map_or(0, |dfp| dfp.estimate_rep_arena_growth(rep_arena_needed));
        let growth = self
            .worst_case_growth_bytes_for_lengths(chunk.len(), std::iter::empty())
            .saturating_add(arena_growth);
        let target = (*external_bytes)
            .saturating_add(extra_bytes)
            .saturating_add(self.allocated_bytes())
            .saturating_add(growth);
        reservation.sync(target).is_ok()
    }

    /// Flushes pre-aggregated local derived groups from `fold` into `self` in
    /// bounded pre-admitted chunks with 16-ahead [`FlatTagTable`] prefetching.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pre-admission fails,
    /// [`DataFusionError::Execution`] on cancellation, or propagates dictionary
    /// lookup errors.
    fn flush_local_derived_fold(
        &mut self,
        dict_slice: &DictValuesSlice,
        groups: &CachedDerivedDictGroups,
        fold: &LocalDerivedFold,
        (pattern, demand, local_bytes): (PrefixDelimPattern, LocalDerivedFoldDemand, usize),
        cancel: Option<&CancellationToken>,
        pre_admit: &mut Option<(&mut FusedReservation, usize)>,
    ) -> DataFusionResult<()> {
        let fold_bytes = fold.allocated_bytes();
        let mut dict_slot: Option<u32> = None;
        let mut resolve_scratch = DerivedRepResolveScratch::default();
        if self.derived_fp_keys.is_none() {
            self.derived_fp_keys = Some(DerivedFpGroupKeys::new(pattern));
        }
        let mut offset = 0_usize;
        while offset < fold.touched.len() {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let reg_growth = if dict_slot.is_none() {
                self.registry_growth_bytes(1)
                    .saturating_add(dict_slice.owned_heap_bytes())
            } else {
                0
            };
            let chunk_extra = local_bytes
                .saturating_add(fold_bytes)
                .saturating_add(reg_growth);
            let chunk_len = self.pre_admit_native_derived_chunk(
                fold.touched.len() - offset,
                chunk_extra,
                true,
                pre_admit,
            )?;
            let chunk = &fold.touched[offset..offset + chunk_len];
            let allow_rep_arena_grow =
                self.try_admit_local_chunk_rep_arena(chunk, groups, chunk_extra, pre_admit);
            let active_dict_slot =
                *dict_slot.get_or_insert_with(|| self.registry.register(dict_slice.clone()));
            for (i, &lg) in chunk.iter().enumerate() {
                if i + PREFETCH_AHEAD < chunk.len()
                    && let Some(dfp) = self.derived_fp_keys.as_ref()
                {
                    let pf_lg = chunk[i + PREFETCH_AHEAD] as usize;
                    dfp.prefetch(groups.group_fps[pf_lg][0]);
                }
                let lg_idx = lg as usize;
                #[cfg(test)]
                {
                    self.derived_key_interns = self.derived_key_interns.saturating_add(1);
                }
                let (group_id, is_new) = self
                    .derived_fp_keys
                    .as_mut()
                    .expect("derived_fp_keys initialized")
                    .intern_rep_with_hint(
                        IncomingDerivedRep {
                            fp: groups.group_fps[lg_idx],
                            rep: DerivedFpRep::DictCode {
                                slot: active_dict_slot,
                                code: groups.rep_codes[lg_idx],
                            },
                            compact: groups.group_compact[lg_idx],
                            bytes: None,
                        },
                        &self.registry,
                        &mut resolve_scratch,
                        allow_rep_arena_grow,
                    )?;
                self.apply_local_fold_group(
                    group_id,
                    is_new,
                    lg_idx,
                    fold,
                    demand,
                    active_dict_slot,
                )?;
            }
            if let Some((reservation, external_bytes)) = pre_admit.as_mut() {
                reservation.sync(
                    (*external_bytes)
                        .saturating_add(local_bytes)
                        .saturating_add(fold_bytes)
                        .saturating_add(self.allocated_bytes()),
                )?;
            }
            offset += chunk_len;
        }
        Ok(())
    }
}
