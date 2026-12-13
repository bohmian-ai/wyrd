//! Direct-indexed dense array L2 pre-aggregation for small-range `FixedU32`
//! group keys, with fused columnar accumulation over Vortex `Primitive`,
//! `Dict`, and `Constant` aggregate columns.

use arrow::datatypes::DataType;
use datafusion::error::Result as DataFusionResult;
use num_traits::ToPrimitive as _;
use vortex::array::arrays::PrimitiveArray;
use vortex::dtype::PType;

use super::super::agg_state::{AccSlot, AggKind, ResolvedSegment, RowSelection};
use super::super::german_str::StrStore;
use super::super::vector::{DecodedSegment, VortexColumn, WorkerScratch, visit_dict_codes};
use super::worker::{FixedIntKey, WorkerKeyState};

/// Maximum slot range supported by [`DenseU32Table`] before falling back to
/// open-addressed `FlatTagTable` hashing.
pub(crate) const DENSE_U32_MAX_RANGE: usize = 131_072;

/// Minimum initial dense slot capacity when allocating a [`DenseU32Table`].
const DENSE_U32_MIN_CAP: usize = 1_024;

/// Maximum per-worker byte budget for [`DenseU32Table`] accumulator storage
/// (8 MiB permits 131,072 slots for up to 4 aggregates at 16 B/slot).
pub(crate) const DENSE_U32_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Lifecycle state of the `FixedU32` direct-indexed dense L2 pre-aggregator.
pub(crate) enum DenseU32Mode {
    /// Awaiting the first non-empty segment to inspect key span.
    Pending,
    /// Direct-indexed dense array active for `[base_key, base_key + cap)`.
    Active(DenseU32Table),
    /// Permanently fallen back to `WorkerKeyState<u32>` hash/scatter mode.
    Hash,
}

impl DenseU32Mode {
    /// Returns heap bytes currently retained by the active dense table, or `0`
    /// when pending or in hash mode.
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Active(tbl) => tbl.allocated_bytes(),
            Self::Pending | Self::Hash => 0,
        }
    }
}

/// Direct-indexed L2 accumulator array for small-range `FixedU32` keys.
///
/// Maps each key `k: u32` in `[base_key, base_key + cap)` (under wrapping
/// `u32` arithmetic, supporting both unsigned and negative signed `i32`
/// ranges) directly to slot `idx = k.wrapping_sub(base_key) as usize`,
/// eliminating `FlatTagTable` hash probes and per-row key hashing.
pub(crate) struct DenseU32Table {
    /// Base `u32` key mapped to dense slot `0`.
    base_key: u32,
    /// Currently allocated dense slot count (`<= max_cap`).
    cap: usize,
    /// Maximum dense slot count permitted before falling back to hash mode.
    max_cap: usize,
    /// Occupancy bitset (`cap.div_ceil(64)` words; bit `i` marks slot `i` touched).
    occupied: Vec<u64>,
    /// Flat row-major accumulator slots (`cap * num_aggs`).
    accs: Vec<AccSlot>,
    /// Number of aggregate expressions per group (`aggs.len()`).
    num_aggs: usize,
    /// `true` when any aggregate is `MinBytes`/`MaxBytes` (non-zero init state).
    has_bytes_minmax: bool,
}

impl DenseU32Table {
    /// Attempts to initialize a [`DenseU32Table`] from the first observed key
    /// slice `keys` and aggregate plan `aggs`, returning `None` if `keys` is
    /// empty or its span exceeds the dense range/byte budget.
    pub(crate) fn try_init(keys: &[u32], aggs: &[AggKind]) -> Option<Self> {
        if keys.is_empty() {
            return None;
        }
        let slot_bytes = aggs.len().saturating_mul(size_of::<AccSlot>());
        let max_cap = DENSE_U32_MAX_BYTES
            .checked_div(slot_bytes)
            .map_or(DENSE_U32_MAX_RANGE, |cap| cap.min(DENSE_U32_MAX_RANGE));
        if max_cap == 0 {
            return None;
        }

        let mut min_u = u32::MAX;
        let mut max_u = 0u32;
        let mut min_i = i32::MAX;
        let mut max_i = i32::MIN;
        for &k in keys {
            min_u = min_u.min(k);
            max_u = max_u.max(k);
            let ki = k.cast_signed();
            min_i = min_i.min(ki);
            max_i = max_i.max(ki);
        }

        let max_cap_u32 = u32::try_from(max_cap).expect("DENSE_U32_MAX_RANGE fits in u32");
        let (base_key, needed) = if max_u < max_cap_u32 {
            // Anchor at 0 when all keys fit in [0, max_cap) so smaller keys in
            // later segments (e.g. RegionID = 0) never trigger a fallback.
            (0u32, (max_u as usize).saturating_add(1))
        } else {
            let span_u = u64::from(max_u) - u64::from(min_u);
            let span_i = (i64::from(max_i) - i64::from(min_i)).cast_unsigned();
            let (base, span) = if span_i < span_u {
                (min_i.cast_unsigned(), span_i)
            } else {
                (min_u, span_u)
            };
            let needed = usize::try_from(span.saturating_add(1)).ok()?;
            if needed > max_cap {
                return None;
            }
            (base, needed)
        };

        let cap = needed
            .next_power_of_two()
            .clamp(DENSE_U32_MIN_CAP.min(max_cap), max_cap);
        let has_bytes_minmax = aggs
            .iter()
            .any(|a| matches!(a, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }));
        Some(Self {
            base_key,
            cap,
            max_cap,
            occupied: vec![0u64; cap.div_ceil(64)],
            accs: vec![AccSlot::default(); cap.saturating_mul(aggs.len())],
            num_aggs: aggs.len(),
            has_bytes_minmax,
        })
    }

    /// Returns heap bytes currently retained by `occupied` and `accs`.
    #[inline]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.occupied
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(self.accs.capacity().saturating_mul(size_of::<AccSlot>()))
    }

    /// Grows `occupied` and `accs` to at least `needed` slots (`<= max_cap`).
    fn grow_to(&mut self, needed: usize) {
        let new_cap = needed.next_power_of_two().min(self.max_cap);
        self.occupied.resize(new_cap.div_ceil(64), 0);
        self.accs
            .resize(new_cap.saturating_mul(self.num_aggs), AccSlot::default());
        self.cap = new_cap;
    }

    /// Single-pass direct accumulation for `COUNT(*)`-only plans
    /// (`aggs.len() == 1 && matches!(aggs[0], AggKind::CountStar)`), collapsing
    /// consecutive identical keys in registers before updating the dense slot.
    ///
    /// Returns the number of leading keys consumed (`keys.len()` on success, or
    /// the first index `pos` whose key fell outside `[base_key, base_key + max_cap)`).
    ///
    /// # Panics
    ///
    /// Panics if `self.accs` has fewer than `self.cap` slots (i.e. called on a
    /// table initialized with `num_aggs == 0`).
    pub(crate) fn ingest_count_star(&mut self, keys: &[u32]) -> usize {
        let mut pos = 0usize;
        while pos < keys.len() {
            let k = keys[pos];
            let off = k.wrapping_sub(self.base_key) as usize;
            if off >= self.cap {
                if off < self.max_cap {
                    self.grow_to(off + 1);
                } else {
                    return pos;
                }
            }
            let start = pos;
            pos += 1;
            while pos < keys.len() && keys[pos] == k {
                pos += 1;
            }
            self.occupied[off >> 6] |= 1u64 << (off & 63);
            self.accs[off].lo = self.accs[off].lo.wrapping_add((pos - start) as u64);
        }
        keys.len()
    }

    /// Maps leading in-range `keys` to dense slot indices in `slot_indices`,
    /// marking occupancy bits (and lazily initializing `MinBytes`/`MaxBytes`
    /// slots on first touch) while bypassing range/bitset work for consecutive
    /// identical keys.
    ///
    /// Returns the number of leading keys mapped (`keys.len()` on success, or
    /// the first index `pos` whose key fell outside `[base_key, base_key + max_cap)`).
    ///
    /// # Panics
    ///
    /// Panics if a dense slot index exceeds `u32::MAX` or `aggs.len()` differs
    /// from `self.num_aggs`.
    pub(crate) fn prepare_slots(
        &mut self,
        keys: &[u32],
        aggs: &[AggKind],
        slot_indices: &mut Vec<u32>,
    ) -> usize {
        slot_indices.clear();
        slot_indices.reserve(keys.len());
        let mut prev: Option<(u32, u32)> = None;
        if !self.has_bytes_minmax {
            for (pos, &k) in keys.iter().enumerate() {
                if let Some((prev_k, prev_slot)) = prev
                    && prev_k == k
                {
                    slot_indices.push(prev_slot);
                    continue;
                }
                let off = k.wrapping_sub(self.base_key) as usize;
                if off >= self.cap {
                    if off < self.max_cap {
                        self.grow_to(off + 1);
                    } else {
                        return pos;
                    }
                }
                self.occupied[off >> 6] |= 1u64 << (off & 63);
                let slot = u32::try_from(off).expect("dense slot fits in u32");
                slot_indices.push(slot);
                prev = Some((k, slot));
            }
            return keys.len();
        }
        for (pos, &k) in keys.iter().enumerate() {
            if let Some((prev_k, prev_slot)) = prev
                && prev_k == k
            {
                slot_indices.push(prev_slot);
                continue;
            }
            let off = k.wrapping_sub(self.base_key) as usize;
            if off >= self.cap {
                if off < self.max_cap {
                    self.grow_to(off + 1);
                } else {
                    return pos;
                }
            }
            let word = off >> 6;
            let bit = 1u64 << (off & 63);
            if (self.occupied[word] & bit) == 0 {
                self.occupied[word] |= bit;
                let base = off * self.num_aggs;
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::MinBytes { .. } | AggKind::MaxBytes { .. }) {
                        self.accs[base + ai] = AccSlot::init(kind);
                    }
                }
            }
            let slot = u32::try_from(off).expect("dense slot fits in u32");
            slot_indices.push(slot);
            prev = Some((k, slot));
        }
        keys.len()
    }

    /// Accumulates all non-distinct aggregates in `aggs` for `slot_indices`
    /// directly from Vortex `Primitive`, `Dict`, and `Constant` columns where
    /// possible, returning a `Vec<usize>` of any aggregate indices that require
    /// fallback via [`ResolvedSegment`].
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
    /// decoding or FastLanes code unpacking fails.
    ///
    /// # Panics
    ///
    /// Panics if any slot index in `slot_indices` is out of bounds for
    /// `self.accs` or if any selected row index is out of bounds for `seg`.
    pub(crate) fn update_direct_aggs(
        &mut self,
        aggs: &[AggKind],
        seg: &DecodedSegment,
        slot_indices: &[u32],
        selection: RowSelection<'_>,
        scratch: &mut WorkerScratch<'_>,
    ) -> DataFusionResult<Vec<usize>> {
        update_direct_aggs_slice(
            &mut self.accs,
            self.num_aggs,
            aggs,
            seg,
            slot_indices,
            selection,
            scratch,
        )
    }

    /// Updates fallback aggregates `fallback_aggs` from an already-resolved
    /// [`ResolvedSegment`] view.
    pub(crate) fn update_fallback_aggs(
        &mut self,
        fallback_aggs: &[usize],
        aggs: &[AggKind],
        resolved: ResolvedSegment<'_>,
        slot_indices: &[u32],
        selection: RowSelection<'_>,
        store: &StrStore<'_>,
    ) {
        let num_aggs = self.num_aggs;
        let row_indices = selection.prefix_slice(slot_indices.len());
        for &agg_idx in fallback_aggs {
            let kind = &aggs[agg_idx];
            let col = resolved.col_for_agg(agg_idx);
            AccSlot::update_l2_single_agg_from_resolved(
                &mut self.accs,
                (num_aggs, agg_idx, kind),
                col,
                slot_indices,
                row_indices,
                store,
            );
        }
    }

    /// Visits occupied slots in key order for both admission and publication.
    fn occupied_keys(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.occupied
            .iter()
            .enumerate()
            .flat_map(move |(word_idx, &word)| {
                let mut bits = word;
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let idx = (word_idx << 6) | bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some((
                        idx,
                        self.base_key
                            .wrapping_add(u32::try_from(idx).expect("dense index fits in u32")),
                    ))
                })
            })
    }

    /// Borrows the dense source until every destination has been admitted.
    pub(crate) fn flush_into_parts(&self, state: &mut WorkerKeyState<u32>) {
        let plan = state.partition_plan();
        let Some((_charge, mut by_part)) =
            state.flush_directory(self.occupied_keys().map(|(_, key)| key.hash_fixed()))
        else {
            return;
        };
        for (idx, key) in self.occupied_keys() {
            let part = &mut by_part[plan.partition_for_hash(key.hash_fixed())];
            part.keys.push(key);
            let base = idx * self.num_aggs;
            part.accs
                .extend_from_slice(&self.accs[base..base + self.num_aggs]);
        }
        state.push_flushed_parts(by_part);
    }
}

/// Accumulates all non-distinct aggregates in `aggs` for `slot_indices` into
/// any row-major [`AccSlot`] slice `accs` (shared by [`DenseU32Table`] and
/// [`WorkerKeyState`]'s bounded L2 hash table) directly from Vortex
/// `Primitive`, `Dict`, and `Constant` columns where possible.
///
/// Returns the indices of any aggregates in `aggs` that require fallback via
/// [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
/// decoding or FastLanes code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index `s` in `slot_indices` satisfies
/// `(s as usize + 1) * num_aggs > accs.len()`, or if any selected row index in
/// `selection` is out of bounds for `seg`.
pub(crate) fn update_direct_aggs_slice(
    accs: &mut [AccSlot],
    num_aggs: usize,
    aggs: &[AggKind],
    seg: &DecodedSegment,
    slot_indices: &[u32],
    selection: RowSelection<'_>,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<Vec<usize>> {
    let row_indices = selection.prefix_slice(slot_indices.len());
    if row_indices.is_none()
        && let Some((
            count_idx,
            avg_idx,
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                offset,
                ..
            },
        )) = fused_count_avg_dict_pair(aggs, seg)
    {
        let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
        if update_count_avg_dict_fused(
            accs,
            (num_aggs, count_idx, avg_idx),
            (
                codes,
                codes_validity,
                *offset,
                &cached.values,
                &cached.validity,
            ),
            slot_indices,
            scratch.ctx,
        )? {
            return Ok(Vec::new());
        }
    }
    let mut fallback_aggs = Vec::new();
    for (agg_idx, kind) in aggs.iter().enumerate() {
        let handled = update_single_agg_direct(
            accs,
            (num_aggs, agg_idx, kind),
            seg,
            slot_indices,
            row_indices,
            scratch,
        )?;
        if !handled {
            fallback_aggs.push(agg_idx);
        }
    }
    Ok(fallback_aggs)
}

/// Recognizes the two-aggregate shape `{COUNT(*), AVG(dict)}` (either order)
/// whose `AVG` argument is an uncompacted [`VortexColumn::Dict`], returning
/// `(count_idx, avg_idx, dict_column)` so both can be folded in one traversal.
///
/// # Panics
///
/// Panics if an `AVG` `proj_col` is out of bounds for `seg.columns`.
fn fused_count_avg_dict_pair<'a>(
    aggs: &[AggKind],
    seg: &'a DecodedSegment,
) -> Option<(usize, usize, &'a VortexColumn)> {
    let [a, b] = aggs else {
        return None;
    };
    let (count_idx, avg_idx, proj_col) = match (a, b) {
        (AggKind::CountStar, AggKind::Avg { proj_col, .. }) => (0, 1, *proj_col),
        (AggKind::Avg { proj_col, .. }, AggKind::CountStar) => (1, 0, *proj_col),
        _ => return None,
    };
    let col = &seg.columns[proj_col];
    matches!(
        col,
        VortexColumn::Dict {
            compacted: None,
            ..
        }
    )
    .then_some((count_idx, avg_idx, col))
}

/// Largest integer magnitude below which `f64` addition of integral values is
/// exact (`2^53`).
const F64_EXACT_INT_LIMIT: f64 = 9_007_199_254_740_992.0;

/// Folds `run_len` identical samples `f` into an `AVG` slot, multiplying once
/// when every partial sum is an exactly representable integer and otherwise
/// replaying the samples one by one so the result is bit-identical to
/// sequential accumulation.
#[inline]
fn update_avg_run(slot: &mut AccSlot, f: f64, run_len: u64) {
    if run_len == 1 {
        slot.update_avg_f64(f);
        return;
    }
    let prev = if slot.hi == 0 {
        0.0
    } else {
        f64::from_bits(slot.lo)
    };
    let add = f * run_len as f64;
    if f.fract() == 0.0 && prev.fract() == 0.0 && prev.abs() + add.abs() <= F64_EXACT_INT_LIMIT {
        slot.lo = (prev + add).to_bits();
        slot.hi = slot.hi.wrapping_add(run_len);
    } else {
        for _ in 0..run_len {
            slot.update_avg_f64(f);
        }
    }
}

/// Single-pass `COUNT(*)` + `AVG(dict)` accumulation state: tracks the current
/// slot's `COUNT(*)` and `AVG` accumulators in registers and coalesces
/// consecutive identical non-null dictionary codes into one run.
struct CountAvgFold {
    /// Slot index currently held in registers.
    cur_s: u32,
    /// Flat `accs` index of the current slot's `COUNT(*)` accumulator.
    count_idx: usize,
    /// Flat `accs` index of the current slot's `AVG` accumulator.
    avg_idx: usize,
    /// Rows seen for the current slot not yet written to `accs`.
    count: u64,
    /// Register copy of the current slot's `AVG` accumulator.
    avg: AccSlot,
    /// Pending coalesced `(code, value, run_len)` not yet folded into `avg`.
    pending: Option<(usize, f64, u64)>,
}

impl CountAvgFold {
    /// Starts a fold positioned on `first_s`.
    ///
    /// # Panics
    ///
    /// Panics if `first_s` addresses beyond `accs`.
    fn new(accs: &[AccSlot], layout: (usize, usize, usize), first_s: u32) -> Self {
        let (num_aggs, count_idx, avg_idx) = layout;
        let base = (first_s as usize) * num_aggs;
        Self {
            cur_s: first_s,
            count_idx: base + count_idx,
            avg_idx: base + avg_idx,
            count: 0,
            avg: accs[base + avg_idx],
            pending: None,
        }
    }

    /// Applies the pending coalesced `AVG` run to the register accumulator.
    #[inline]
    fn flush_run(&mut self) {
        if let Some((_, f, run)) = self.pending.take() {
            update_avg_run(&mut self.avg, f, run);
        }
    }

    /// Writes the register state of the current slot back into `accs`.
    ///
    /// # Panics
    ///
    /// Panics if the current slot addresses beyond `accs`.
    #[inline]
    fn write_back(&mut self, accs: &mut [AccSlot]) {
        self.flush_run();
        accs[self.count_idx].lo = accs[self.count_idx].lo.wrapping_add(self.count);
        accs[self.avg_idx] = self.avg;
        self.count = 0;
    }

    /// Records one row in slot `s`; `sample` is `Some((code, value))` when the
    /// row contributes a non-null `AVG` sample.
    ///
    /// # Panics
    ///
    /// Panics if `s` addresses beyond `accs`.
    #[inline]
    fn push(
        &mut self,
        accs: &mut [AccSlot],
        layout: (usize, usize, usize),
        s: u32,
        sample: Option<(usize, f64)>,
    ) {
        if s != self.cur_s {
            self.write_back(accs);
            let (num_aggs, count_idx, avg_idx) = layout;
            let base = (s as usize) * num_aggs;
            self.cur_s = s;
            self.count_idx = base + count_idx;
            self.avg_idx = base + avg_idx;
            self.avg = accs[self.avg_idx];
        }
        self.count += 1;
        if let Some((code, f)) = sample {
            match &mut self.pending {
                Some((c, _, run)) if *c == code => *run += 1,
                _ => {
                    self.flush_run();
                    self.pending = Some((code, f, 1));
                }
            }
        }
    }
}

/// Fused `COUNT(*)` + `AVG(dict)` accumulation: walks `(slot, dict code)` once,
/// updating both aggregates per `AccSlot` touch and coalescing consecutive
/// identical `(slot, code)` runs, while keeping `COUNT(*)` over all rows
/// separate from the non-null `AVG` denominator.
///
/// Returns `Ok(false)` (touching nothing) when the dictionary value type is
/// not numeric.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index is out of bounds for `accs`, or if a decoded
/// dictionary code is out of bounds for `dict_vals`.
fn update_count_avg_dict_fused(
    accs: &mut [AccSlot],
    layout: (usize, usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (codes, codes_validity, offset, dict_vals, vals_validity) = dict;
    let Some(&first_s) = slot_indices.first() else {
        return Ok(true);
    };
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = vals_validity.all_true();
    macro_rules! fold {
        ($dv:expr, $to_f64:expr) => {{
            let dv = $dv;
            let mut fold = CountAvgFold::new(accs, layout, first_s);
            visit_dict_codes(codes, offset, slot_indices.len(), ctx, |r, code| {
                let sample = if (codes_all_valid || codes_validity.value(offset + r))
                    && (vals_all_valid || vals_validity.value(code))
                {
                    ($to_f64)(dv[code]).map(|f| (code, f))
                } else {
                    None
                };
                fold.push(accs, layout, slot_indices[r], sample);
            })?;
            fold.write_back(accs);
            Ok(true)
        }};
    }
    match dict_vals.ptype() {
        PType::I16 => fold!(dict_vals.as_slice::<i16>(), |v| Some(f64::from(v))),
        PType::I32 => fold!(dict_vals.as_slice::<i32>(), |v| Some(f64::from(v))),
        PType::I64 => fold!(dict_vals.as_slice::<i64>(), |v: i64| v.to_f64()),
        PType::U16 => fold!(dict_vals.as_slice::<u16>(), |v| Some(f64::from(v))),
        PType::U32 => fold!(dict_vals.as_slice::<u32>(), |v| Some(f64::from(v))),
        PType::U64 => fold!(dict_vals.as_slice::<u64>(), |v: u64| v.to_f64()),
        PType::F32 => fold!(dict_vals.as_slice::<f32>(), |v| Some(f64::from(v))),
        PType::F64 => fold!(dict_vals.as_slice::<f64>(), Some),
        _ => Ok(false),
    }
}

/// Accumulates one non-null count run across `slot_indices`, folding
/// consecutive identical slot indices in a register before writing once per run.
///
/// # Panics
///
/// Panics if any slot index `s` in `slot_indices` satisfies
/// `(s as usize) * num_aggs + agg_idx >= accs.len()`.
#[inline]
fn update_count_runs(accs: &mut [AccSlot], num_aggs: usize, agg_idx: usize, slot_indices: &[u32]) {
    let Some(&first_s) = slot_indices.first() else {
        return;
    };
    let mut cur_s = first_s;
    let mut run_len = 1u64;
    for &s in &slot_indices[1..] {
        if s == cur_s {
            run_len += 1;
        } else {
            let idx = (cur_s as usize) * num_aggs + agg_idx;
            accs[idx].lo = accs[idx].lo.wrapping_add(run_len);
            cur_s = s;
            run_len = 1;
        }
    }
    let idx = (cur_s as usize) * num_aggs + agg_idx;
    accs[idx].lo = accs[idx].lo.wrapping_add(run_len);
}

/// Attempts direct zero-copy columnar accumulation of one aggregate into `accs`,
/// returning `Ok(true)` when handled directly or `Ok(false)` when caller should
/// fall back to [`ResolvedSegment`].
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if primitive dictionary
/// decoding or FastLanes code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index `s` in `slot_indices` satisfies
/// `(s as usize) * num_aggs + agg_idx >= accs.len()`, or if `proj_col` / row
/// indices are out of bounds for `seg`.
fn update_single_agg_direct(
    accs: &mut [AccSlot],
    agg_layout: (usize, usize, &AggKind),
    seg: &DecodedSegment,
    slot_indices: &[u32],
    row_indices: Option<&[u32]>,
    scratch: &mut WorkerScratch<'_>,
) -> DataFusionResult<bool> {
    let (num_aggs, agg_idx, kind) = agg_layout;
    match kind {
        AggKind::CountStar => {
            update_count_runs(accs, num_aggs, agg_idx, slot_indices);
            Ok(true)
        }
        AggKind::Count { proj_col, .. } => match &seg.columns[*proj_col] {
            VortexColumn::Primitive { validity, .. }
            | VortexColumn::PackedPrimitive { validity, .. }
                if validity.all_true() =>
            {
                update_count_runs(accs, num_aggs, agg_idx, slot_indices);
                Ok(true)
            }
            VortexColumn::Constant { scalar, .. } => {
                if !scalar.is_null() {
                    update_count_runs(accs, num_aggs, agg_idx, slot_indices);
                }
                Ok(true)
            }
            _ => Ok(false),
        },
        AggKind::Sum {
            proj_col,
            output_type,
            ..
        } => match &seg.columns[*proj_col] {
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                ..
            } if validity.all_true() => Ok(update_sum_prim(
                accs,
                (num_aggs, agg_idx),
                output_type,
                (array, *offset, seg.len),
                (slot_indices, row_indices),
            )),
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                compacted: None,
                offset,
                ..
            } if row_indices.is_none() => {
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                update_sum_dict(
                    accs,
                    (num_aggs, agg_idx),
                    output_type,
                    (
                        codes,
                        codes_validity,
                        *offset,
                        &cached.values,
                        &cached.validity,
                    ),
                    slot_indices,
                    scratch.ctx,
                )
            }
            _ => Ok(false),
        },
        AggKind::Avg { proj_col, .. } => match &seg.columns[*proj_col] {
            VortexColumn::Primitive {
                array,
                validity,
                offset,
                ..
            } if validity.all_true() => Ok(update_avg_prim(
                accs,
                (num_aggs, agg_idx),
                (array, *offset, seg.len),
                (slot_indices, row_indices),
            )),
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                compacted: None,
                offset,
                ..
            } => {
                let cached = scratch.dict_cache.get_or_decode_prim(values, scratch.ctx)?;
                update_avg_dict(
                    accs,
                    (num_aggs, agg_idx),
                    (
                        codes,
                        codes_validity,
                        *offset,
                        &cached.values,
                        &cached.validity,
                    ),
                    slot_indices,
                    row_indices,
                    scratch.ctx,
                )
            }
            _ => Ok(false),
        },
        AggKind::Min {
            proj_col,
            data_type,
            ..
        }
        | AggKind::Max {
            proj_col,
            data_type,
            ..
        } => {
            let is_min = matches!(kind, AggKind::Min { .. });
            match &seg.columns[*proj_col] {
                VortexColumn::Primitive {
                    array,
                    validity,
                    offset,
                    ..
                } if validity.all_true() => Ok(update_minmax_prim(
                    accs,
                    (num_aggs, agg_idx),
                    (data_type, is_min),
                    (array, *offset, seg.len),
                    (slot_indices, row_indices),
                )),
                _ => Ok(false),
            }
        }
        AggKind::MinBytes { .. } | AggKind::MaxBytes { .. } => Ok(false),
    }
}

/// Applies `$update` to each `(acc_slot, raw_val)` over a non-null primitive
/// slice `vals` for either dense (`0..slot_indices.len()`) or selected rows,
/// caching the active [`AccSlot`] in registers across consecutive identical
/// slot indices to avoid repeated memory traffic on sorted/clustered runs.
macro_rules! apply_prim_slice {
    ($accs:expr, $num_aggs:expr, $agg_idx:expr, $slot_indices:expr, $row_indices:expr, $vals:expr, |$slot:ident, $val:ident| $body:block) => {
        if let Some(&first_s) = $slot_indices.first() {
            let mut cur_s = first_s;
            let mut cur_idx = (cur_s as usize) * $num_aggs + $agg_idx;
            let mut local_slot = $accs[cur_idx];
            if let Some(rows) = $row_indices {
                for (&s, &r) in $slot_indices.iter().zip(rows.iter()) {
                    if s != cur_s {
                        $accs[cur_idx] = local_slot;
                        cur_s = s;
                        cur_idx = (s as usize) * $num_aggs + $agg_idx;
                        local_slot = $accs[cur_idx];
                    }
                    let $slot = &mut local_slot;
                    let $val = $vals[r as usize];
                    $body
                }
            } else {
                for (&s, &$val) in $slot_indices.iter().zip($vals.iter()) {
                    if s != cur_s {
                        $accs[cur_idx] = local_slot;
                        cur_s = s;
                        cur_idx = (s as usize) * $num_aggs + $agg_idx;
                        local_slot = $accs[cur_idx];
                    }
                    let $slot = &mut local_slot;
                    $body
                }
            }
            $accs[cur_idx] = local_slot;
        }
    };
}

/// Direct `SUM` accumulation over a non-null [`PrimitiveArray`] slice.
///
/// # Panics
///
/// Panics if any slot index in `rows.0` is out of bounds for `accs` or if any
/// row index in `rows.1` (or `offset..offset + len`) is out of bounds for `prim`.
fn update_sum_prim(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    output_type: &DataType,
    prim: (&PrimitiveArray, usize, usize),
    rows: (&[u32], Option<&[u32]>),
) -> bool {
    let (num_aggs, agg_idx) = agg_pos;
    let (array, offset, len) = prim;
    let (slot_indices, row_indices) = rows;
    let end = offset + len;
    match output_type {
        DataType::Float32 | DataType::Float64 => match array.ptype() {
            PType::F64 => {
                let vals = &array.as_slice::<f64>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_f64(v);
                    }
                );
                true
            }
            PType::F32 => {
                let vals = &array.as_slice::<f32>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_f64(f64::from(v));
                    }
                );
                true
            }
            _ => false,
        },
        DataType::UInt64 => match array.ptype() {
            PType::U8 => {
                let vals = &array.as_slice::<u8>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_u64(u64::from(v));
                    }
                );
                true
            }
            PType::U16 => {
                let vals = &array.as_slice::<u16>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_u64(u64::from(v));
                    }
                );
                true
            }
            PType::U32 => {
                let vals = &array.as_slice::<u32>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_u64(u64::from(v));
                    }
                );
                true
            }
            PType::U64 => {
                let vals = &array.as_slice::<u64>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_u64(v);
                    }
                );
                true
            }
            _ => false,
        },
        _ => match array.ptype() {
            PType::I8 => {
                let vals = &array.as_slice::<i8>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_i64(i64::from(v));
                    }
                );
                true
            }
            PType::I16 => {
                let vals = &array.as_slice::<i16>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_i64(i64::from(v));
                    }
                );
                true
            }
            PType::I32 => {
                let vals = &array.as_slice::<i32>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_i64(i64::from(v));
                    }
                );
                true
            }
            PType::I64 => {
                let vals = &array.as_slice::<i64>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_i64(v);
                    }
                );
                true
            }
            PType::U8 => {
                let vals = &array.as_slice::<u8>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_i64(i64::from(v));
                    }
                );
                true
            }
            PType::U16 => {
                let vals = &array.as_slice::<u16>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_i64(i64::from(v));
                    }
                );
                true
            }
            PType::U32 => {
                let vals = &array.as_slice::<u32>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_sum_i64(i64::from(v));
                    }
                );
                true
            }
            _ => false,
        },
    }
}

/// Direct `SUM` accumulation over a dictionary-encoded primitive column
/// (including nullable codes or nullable dictionary values), preserving
/// per-code folding without expanding a row-level primitive lane.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index in `slot_indices` is out of bounds for `accs` or if
/// a decoded dictionary code is out of bounds for `dict_vals`.
fn update_sum_dict(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    output_type: &DataType,
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (num_aggs, agg_idx) = agg_pos;
    let (codes, codes_validity, offset, dict_vals, vals_validity) = dict;
    let count = slot_indices.len();
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = vals_validity.all_true();
    macro_rules! fold_sum_dict {
        ($dv:expr, $apply:expr) => {{
            if let Some(&first_s) = slot_indices.first() {
                let mut cur_s = first_s;
                let mut cur_idx = (cur_s as usize) * num_aggs + agg_idx;
                let mut local_slot = accs[cur_idx];
                if codes_all_valid && vals_all_valid {
                    visit_dict_codes(codes, offset, count, ctx, |r, code| {
                        let s = slot_indices[r];
                        if s != cur_s {
                            accs[cur_idx] = local_slot;
                            cur_s = s;
                            cur_idx = (s as usize) * num_aggs + agg_idx;
                            local_slot = accs[cur_idx];
                        }
                        ($apply)(&mut local_slot, $dv[code]);
                    })?;
                } else {
                    visit_dict_codes(codes, offset, count, ctx, |r, code| {
                        if (codes_all_valid || codes_validity.value(offset + r))
                            && (vals_all_valid || vals_validity.value(code))
                        {
                            let s = slot_indices[r];
                            if s != cur_s {
                                accs[cur_idx] = local_slot;
                                cur_s = s;
                                cur_idx = (s as usize) * num_aggs + agg_idx;
                                local_slot = accs[cur_idx];
                            }
                            ($apply)(&mut local_slot, $dv[code]);
                        }
                    })?;
                }
                accs[cur_idx] = local_slot;
            }
            Ok(true)
        }};
    }
    match output_type {
        DataType::Float32 | DataType::Float64 => match dict_vals.ptype() {
            PType::F64 => {
                fold_sum_dict!(dict_vals.as_slice::<f64>(), |slot: &mut AccSlot, v| {
                    slot.update_sum_f64(v);
                })
            }
            PType::F32 => {
                fold_sum_dict!(dict_vals.as_slice::<f32>(), |slot: &mut AccSlot, v| {
                    slot.update_sum_f64(f64::from(v));
                })
            }
            _ => Ok(false),
        },
        DataType::UInt64 => match dict_vals.ptype() {
            PType::U32 => {
                fold_sum_dict!(dict_vals.as_slice::<u32>(), |slot: &mut AccSlot, v| {
                    slot.update_sum_u64(u64::from(v));
                })
            }
            PType::U64 => {
                fold_sum_dict!(dict_vals.as_slice::<u64>(), |slot: &mut AccSlot, v| {
                    slot.update_sum_u64(v);
                })
            }
            _ => Ok(false),
        },
        _ => match dict_vals.ptype() {
            PType::I16 => {
                fold_sum_dict!(dict_vals.as_slice::<i16>(), |slot: &mut AccSlot, v| {
                    slot.update_sum_i64(i64::from(v));
                })
            }
            PType::I32 => {
                fold_sum_dict!(dict_vals.as_slice::<i32>(), |slot: &mut AccSlot, v| {
                    slot.update_sum_i64(i64::from(v));
                })
            }
            PType::I64 => {
                fold_sum_dict!(dict_vals.as_slice::<i64>(), |slot: &mut AccSlot, v| {
                    slot.update_sum_i64(v);
                })
            }
            _ => Ok(false),
        },
    }
}

/// Direct `AVG` accumulation over a non-null [`PrimitiveArray`] slice.
///
/// # Panics
///
/// Panics if any slot index in `rows.0` is out of bounds for `accs` or if any
/// row index in `rows.1` (or `offset..offset + len`) is out of bounds for `prim`.
fn update_avg_prim(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    prim: (&PrimitiveArray, usize, usize),
    rows: (&[u32], Option<&[u32]>),
) -> bool {
    let (num_aggs, agg_idx) = agg_pos;
    let (array, offset, len) = prim;
    let (slot_indices, row_indices) = rows;
    let end = offset + len;
    match array.ptype() {
        PType::I8 => {
            let vals = &array.as_slice::<i8>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(f64::from(v));
                }
            );
            true
        }
        PType::I16 => {
            let vals = &array.as_slice::<i16>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(f64::from(v));
                }
            );
            true
        }
        PType::I32 => {
            let vals = &array.as_slice::<i32>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(f64::from(v));
                }
            );
            true
        }
        PType::I64 => {
            let vals = &array.as_slice::<i64>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    if let Some(f) = v.to_f64() {
                        slot.update_avg_f64(f);
                    }
                }
            );
            true
        }
        PType::U8 => {
            let vals = &array.as_slice::<u8>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(f64::from(v));
                }
            );
            true
        }
        PType::U16 => {
            let vals = &array.as_slice::<u16>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(f64::from(v));
                }
            );
            true
        }
        PType::U32 => {
            let vals = &array.as_slice::<u32>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(f64::from(v));
                }
            );
            true
        }
        PType::U64 => {
            let vals = &array.as_slice::<u64>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    if let Some(f) = v.to_f64() {
                        slot.update_avg_f64(f);
                    }
                }
            );
            true
        }
        PType::F32 => {
            let vals = &array.as_slice::<f32>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(f64::from(v));
                }
            );
            true
        }
        PType::F64 => {
            let vals = &array.as_slice::<f64>()[offset..end];
            apply_prim_slice!(
                accs,
                num_aggs,
                agg_idx,
                slot_indices,
                row_indices,
                vals,
                |slot, v| {
                    slot.update_avg_f64(v);
                }
            );
            true
        }
        PType::F16 => false,
    }
}

/// Direct `AVG` accumulation over a dictionary-encoded primitive column
/// (such as dictionary-evaluated `character_length(URL)` / `octet_length(URL)`),
/// preserving per-code folding (including nullable codes or nullable dictionary
/// values) without expanding a row-level `f64` lane.
///
/// # Errors
///
/// Returns a [`datafusion::error::DataFusionError`] if FastLanes dictionary
/// code unpacking fails.
///
/// # Panics
///
/// Panics if any slot index in `slot_indices` is out of bounds for `accs`, if
/// any selected row index is out of bounds for `codes`, or if a decoded
/// dictionary code is out of bounds for `dict_vals`.
fn update_avg_dict(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    dict: (
        &super::super::vector::DictCodes,
        &vortex::mask::Mask,
        usize,
        &PrimitiveArray,
        &vortex::mask::Mask,
    ),
    slot_indices: &[u32],
    row_indices: Option<&[u32]>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<bool> {
    let (num_aggs, agg_idx) = agg_pos;
    let (codes, codes_validity, offset, dict_vals, vals_validity) = dict;
    let codes_all_valid = codes_validity.all_true();
    let vals_all_valid = vals_validity.all_true();
    if let Some(rows) = row_indices {
        let super::super::vector::DictCodes::Primitive(code_prim) = codes.as_unwrapped() else {
            return Ok(false);
        };
        macro_rules! fold_selected {
            ($dv:expr, $to_f64:expr) => {{
                macro_rules! run_codes {
                    ($cs:expr, $as_usize:expr) => {{
                        if let Some(&first_s) = slot_indices.first() {
                            let mut cur_s = first_s;
                            let mut cur_idx = (cur_s as usize) * num_aggs + agg_idx;
                            let mut local_slot = accs[cur_idx];
                            if codes_all_valid && vals_all_valid {
                                for (&s, &r) in slot_indices.iter().zip(rows.iter()) {
                                    if s != cur_s {
                                        accs[cur_idx] = local_slot;
                                        cur_s = s;
                                        cur_idx = (s as usize) * num_aggs + agg_idx;
                                        local_slot = accs[cur_idx];
                                    }
                                    let code = ($as_usize)($cs[offset + r as usize]);
                                    if let Some(f) = ($to_f64)($dv[code]) {
                                        local_slot.update_avg_f64(f);
                                    }
                                }
                            } else {
                                for (&s, &r) in slot_indices.iter().zip(rows.iter()) {
                                    let row_idx = offset + r as usize;
                                    if !codes_all_valid && !codes_validity.value(row_idx) {
                                        continue;
                                    }
                                    let code = ($as_usize)($cs[row_idx]);
                                    if !vals_all_valid && !vals_validity.value(code) {
                                        continue;
                                    }
                                    if let Some(f) = ($to_f64)($dv[code]) {
                                        if s != cur_s {
                                            accs[cur_idx] = local_slot;
                                            cur_s = s;
                                            cur_idx = (s as usize) * num_aggs + agg_idx;
                                            local_slot = accs[cur_idx];
                                        }
                                        local_slot.update_avg_f64(f);
                                    }
                                }
                            }
                            accs[cur_idx] = local_slot;
                        }
                        Ok(true)
                    }};
                }
                match code_prim.ptype() {
                    PType::U8 => run_codes!(code_prim.as_slice::<u8>(), usize::from),
                    PType::U16 => run_codes!(code_prim.as_slice::<u16>(), usize::from),
                    PType::U32 => run_codes!(code_prim.as_slice::<u32>(), |c: u32| c as usize),
                    _ => Ok(false),
                }
            }};
        }
        return match dict_vals.ptype() {
            PType::I16 => fold_selected!(dict_vals.as_slice::<i16>(), |v| Some(f64::from(v))),
            PType::I32 => fold_selected!(dict_vals.as_slice::<i32>(), |v| Some(f64::from(v))),
            PType::I64 => fold_selected!(dict_vals.as_slice::<i64>(), |v: i64| v.to_f64()),
            PType::U16 => fold_selected!(dict_vals.as_slice::<u16>(), |v| Some(f64::from(v))),
            PType::U32 => fold_selected!(dict_vals.as_slice::<u32>(), |v| Some(f64::from(v))),
            PType::U64 => fold_selected!(dict_vals.as_slice::<u64>(), |v: u64| v.to_f64()),
            PType::F32 => fold_selected!(dict_vals.as_slice::<f32>(), |v| Some(f64::from(v))),
            PType::F64 => fold_selected!(dict_vals.as_slice::<f64>(), Some),
            _ => Ok(false),
        };
    }
    let count = slot_indices.len();
    macro_rules! fold_dense {
        ($dv:expr, $to_f64:expr) => {{
            if let Some(&first_s) = slot_indices.first() {
                let mut cur_s = first_s;
                let mut cur_idx = (cur_s as usize) * num_aggs + agg_idx;
                let mut local_slot = accs[cur_idx];
                if codes_all_valid && vals_all_valid {
                    visit_dict_codes(codes, offset, count, ctx, |r, code| {
                        let s = slot_indices[r];
                        if s != cur_s {
                            accs[cur_idx] = local_slot;
                            cur_s = s;
                            cur_idx = (s as usize) * num_aggs + agg_idx;
                            local_slot = accs[cur_idx];
                        }
                        if let Some(f) = ($to_f64)($dv[code]) {
                            local_slot.update_avg_f64(f);
                        }
                    })?;
                } else {
                    visit_dict_codes(codes, offset, count, ctx, |r, code| {
                        if (codes_all_valid || codes_validity.value(offset + r))
                            && (vals_all_valid || vals_validity.value(code))
                            && let Some(f) = ($to_f64)($dv[code])
                        {
                            let s = slot_indices[r];
                            if s != cur_s {
                                accs[cur_idx] = local_slot;
                                cur_s = s;
                                cur_idx = (s as usize) * num_aggs + agg_idx;
                                local_slot = accs[cur_idx];
                            }
                            local_slot.update_avg_f64(f);
                        }
                    })?;
                }
                accs[cur_idx] = local_slot;
            }
            Ok(true)
        }};
    }
    match dict_vals.ptype() {
        PType::I16 => fold_dense!(dict_vals.as_slice::<i16>(), |v| Some(f64::from(v))),
        PType::I32 => fold_dense!(dict_vals.as_slice::<i32>(), |v| Some(f64::from(v))),
        PType::I64 => fold_dense!(dict_vals.as_slice::<i64>(), |v: i64| v.to_f64()),
        PType::U16 => fold_dense!(dict_vals.as_slice::<u16>(), |v| Some(f64::from(v))),
        PType::U32 => fold_dense!(dict_vals.as_slice::<u32>(), |v| Some(f64::from(v))),
        PType::U64 => fold_dense!(dict_vals.as_slice::<u64>(), |v: u64| v.to_f64()),
        PType::F32 => fold_dense!(dict_vals.as_slice::<f32>(), |v| Some(f64::from(v))),
        PType::F64 => fold_dense!(dict_vals.as_slice::<f64>(), Some),
        _ => Ok(false),
    }
}

/// Direct `MIN`/`MAX` accumulation over a non-null [`PrimitiveArray`] slice.
///
/// # Panics
///
/// Panics if any slot index in `rows.0` is out of bounds for `accs` or if any
/// row index in `rows.1` (or `offset..offset + len`) is out of bounds for `prim`.
fn update_minmax_prim(
    accs: &mut [AccSlot],
    agg_pos: (usize, usize),
    minmax: (&DataType, bool),
    prim: (&PrimitiveArray, usize, usize),
    rows: (&[u32], Option<&[u32]>),
) -> bool {
    let (num_aggs, agg_idx) = agg_pos;
    let (data_type, is_min) = minmax;
    let (array, offset, len) = prim;
    let (slot_indices, row_indices) = rows;
    let end = offset + len;
    match data_type {
        DataType::Float32 | DataType::Float64 => match array.ptype() {
            PType::F64 => {
                let vals = &array.as_slice::<f64>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_minmax_f64(v, is_min);
                    }
                );
                true
            }
            PType::F32 => {
                let vals = &array.as_slice::<f32>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_minmax_f64(f64::from(v), is_min);
                    }
                );
                true
            }
            _ => false,
        },
        DataType::UInt64 => match array.ptype() {
            PType::U64 => {
                let vals = &array.as_slice::<u64>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_minmax_u64(v, is_min);
                    }
                );
                true
            }
            _ => false,
        },
        _ => match array.ptype() {
            PType::I16 => {
                let vals = &array.as_slice::<i16>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_minmax_i64(i64::from(v), is_min);
                    }
                );
                true
            }
            PType::I32 => {
                let vals = &array.as_slice::<i32>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_minmax_i64(i64::from(v), is_min);
                    }
                );
                true
            }
            PType::I64 => {
                let vals = &array.as_slice::<i64>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_minmax_i64(v, is_min);
                    }
                );
                true
            }
            PType::U32 => {
                let vals = &array.as_slice::<u32>()[offset..end];
                apply_prim_slice!(
                    accs,
                    num_aggs,
                    agg_idx,
                    slot_indices,
                    row_indices,
                    vals,
                    |slot, v| {
                        slot.update_minmax_i64(i64::from(v), is_min);
                    }
                );
                true
            }
            _ => false,
        },
    }
}
