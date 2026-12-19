//! Direct Round-1 pair-table deduplication and Stage-2 accumulator
//! conversion (`R2DenseSink` / `R2AccumulatorSink`) reading straight from the
//! deduplicated owner hash table without intermediate `Runs` copies.

use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::dense::is_dense_identity_eligible;
use crate::oracle::engine::distinct::{
    copy_accumulator_key_words, fold_pair_into_distinct_accumulator,
    init_distinct_accumulator_in_place,
};
use crate::oracle::engine::owner::{DENSE_SPAN_MAX, PartitionInput, dense_pays, fill_threshold};
use crate::oracle::engine::region::{GRANT_FLOOR_BYTES, GroupKeyKind, OWNER_TABLE_CAP_DEFAULT};
use crate::oracle::engine::t1::{
    BLOCK_HALVED_MIN, T1, T1_HDR_BYTES, T1PhasePlan, T1Plan, T1PushOutcome, T1State, t1_open_bytes,
    t1_request_bytes,
};
use crate::oracle::engine::topk::{CANCEL_POLL_INTERVAL, CancelFlag};
use crate::oracle::engine::{
    DistinctDesc, FoldDesc, MINCODE_NONE, RecordDesc, SlotKind, copy_words, fold_record,
    fold_slot_between, record_null_seen, record_valid, set_record_null_seen, set_record_valid,
};
use crate::oracle::fused::memory::FusedReservation;
use crate::resources::memory::TrackedReservation;
use crate::storage::dictionary::key::{KeyHash, KeyHashStream, MAX_ROUTE_BITS, SUB_SPLIT_BITS};

use super::merge::{OwnerFoldStats, ResplitPartBatcher};
use super::plan::DistinctEngineLayout;

/// Recursive radix subdivision state for Round-1 pair deduplication.
#[derive(Clone, Copy)]
struct R1SubState {
    partition: u32,
    depth: u8,
    reread: u8,
    sub: u64,
    est: usize,
    groups: usize,
}

impl R1SubState {
    #[inline]
    const fn root(partition: u32, est: usize, groups: usize) -> Self {
        Self {
            partition,
            depth: 0,
            reread: 0,
            sub: 0,
            est,
            groups,
        }
    }

    #[inline]
    const fn should_reread(self) -> bool {
        self.groups < self.est && self.reread == 0
    }

    #[inline]
    const fn into_reread(self) -> Self {
        Self {
            reread: 1,
            groups: self.est,
            ..self
        }
    }

    #[inline]
    const fn child(self, branch: u64, observed_n: usize) -> Self {
        let child_groups = observed_n / 8 + 1;
        let est_div = self.est / 8 + 1;
        let child_est = if est_div > child_groups {
            est_div
        } else {
            child_groups
        };
        Self {
            partition: self.partition,
            depth: self.depth + 1,
            reread: 0,
            sub: (self.sub << 3) | branch,
            est: child_est,
            groups: child_groups,
        }
    }
}

/// Computes the per-owner dense workspace grant from remaining pool headroom.
#[inline]
fn owner_dense_grant(owners: usize, pool: &Arc<dyn MemoryPool>) -> usize {
    let w = owners.max(1);
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => {
            (limit.saturating_sub(pool.reserved()) / w).saturating_sub(64 << 10)
        }
        MemoryLimit::Infinite | MemoryLimit::Unknown => {
            usize::try_from(GRANT_FLOOR_BYTES).unwrap_or(64 << 20)
        }
    }
}

/// Precomputed dense-identity domain specification for Round-1/Round-2 fused probing.
#[derive(Clone, Copy)]
struct DenseDomainSpec {
    lo: i64,
    span: u32,
    slots_len: usize,
    acc_rw: usize,
    total_bytes: usize,
    owner_rows: u64,
    has_group_flags: bool,
    flags_word: Option<usize>,
    null_arg_bit: Option<u32>,
}

impl DenseDomainSpec {
    /// Unified grant-aware dense layout check for both R1 identity probing
    /// (`require_identity = true`) and R2 dense accumulator sink (`false`).
    fn compute(
        layout: &DistinctEngineLayout,
        require_identity: bool,
        owner_rows: u64,
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> Option<Self> {
        let (lo, span) = layout.dense_domain?;
        if layout.group_key_kind != GroupKeyKind::SignedInt
            || layout.group_words != 1
            || span == 0
            || u64::from(span) > DENSE_SPAN_MAX
        {
            return None;
        }
        let distinct = layout.fold.distinct.as_ref()?;
        if require_identity {
            if !is_dense_identity_eligible(&layout.fold.record, &layout.fold.accumulator, distinct)
            {
                return None;
            }
        } else {
            let riders_ok = layout
                .fold
                .record
                .slots
                .iter()
                .take(layout.fold.record.riding_slots())
                .all(|s| s.kind.is_dense_rider_compatible());
            if !riders_ok {
                return None;
            }
        }
        let slot_span = span.checked_add(u32::from(layout.has_group_flags))?;
        let slots_len = usize::try_from(slot_span).ok()?;
        let acc_rw = layout.fold.accumulator.words();
        let slot_bytes = slots_len.checked_mul(4)?;
        let total_bytes = slots_len
            .checked_mul(acc_rw)?
            .checked_mul(8)?
            .checked_add(slot_bytes)?;
        let acc_bytes = u64::try_from(acc_rw.checked_mul(8)?).ok()?;
        let grant = u64::try_from(owner_dense_grant(owners, pool)).ok()?;
        if !dense_pays(u64::from(slot_span), acc_bytes, owner_rows, grant) {
            return None;
        }
        Some(Self {
            lo,
            span,
            slots_len,
            acc_rw,
            total_bytes,
            owner_rows,
            has_group_flags: layout.has_group_flags,
            flags_word: distinct.flags_word,
            null_arg_bit: distinct.null_argument_bit,
        })
    }
}

/// Returns the accumulator width of a rider-free single-tag dense fold whose
/// accumulator is `[group, group_flags, sentinel, count]` (4 words) or the
/// identity `[group, sentinel, count]` (3 words), or `None` otherwise.
fn rider_free_acc_words(fold: &FoldDesc, distinct: &DistinctDesc) -> Option<usize> {
    let acc = &fold.accumulator;
    let kw = 1 + usize::from(distinct.flags_word.is_some());
    (fold.record.riding_slots() == 0
        && distinct.tags == 1
        && distinct.group_words == 1
        && acc.validity.is_none()
        && acc.key_words == kw
        && acc.words() == kw + 2)
        .then_some(kw + 2)
}

/// Opens a rider-free accumulator for `pair` with distinct `count`; the first
/// `acc_rw` words (from [`rider_free_acc_words`]) are the record.
///
/// `pair` starts with the group word and, when `distinct.flags_word` is set,
/// carries the pair flags at that word; the `NULL`-argument bit is cleared
/// so only group nullness reaches the accumulator.
///
/// # Panics
///
/// Panics if `pair` is empty or shorter than `distinct.flags_word + 1`.
#[inline]
fn rider_free_acc_init(pair: &[u64], distinct: &DistinctDesc, count: u64) -> [u64; 4] {
    match distinct.flags_word {
        Some(fw) => {
            let clear = distinct.null_argument_bit.map_or(0, |bit| 1_u64 << bit);
            [pair[0], pair[fw] & !clear, 1, count]
        }
        None => [pair[0], 1, count, 0],
    }
}

/// Reusable tentative dense accumulator workspace backed by a [`FusedReservation`].
struct OwnedTentativeDense {
    slots: Vec<u32>,
    accs: Vec<u64>,
    res: FusedReservation,
}

impl OwnedTentativeDense {
    fn try_open(
        spec: DenseDomainSpec,
        label: &'static str,
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Option<Self>> {
        let avail = pool_available_bytes(pool);
        if avail / owners.max(1) < spec.total_bytes.saturating_add(64 << 10) {
            return Ok(None);
        }
        let acc_bytes = u64::try_from(spec.acc_rw.saturating_mul(8)).unwrap_or(u64::MAX);
        let grant = u64::try_from(owner_dense_grant(owners, pool)).unwrap_or(u64::MAX);
        if !dense_pays(spec.slots_len as u64, acc_bytes, spec.owner_rows, grant) {
            return Ok(None);
        }
        let mut res = FusedReservation::new(label, pool);
        if res.sync_exact(spec.total_bytes).is_err() {
            return Ok(None);
        }
        let mut slots = Vec::new();
        slots.try_reserve_exact(spec.slots_len).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("R1 dense tent slots alloc failed: {e}"))
        })?;
        slots.resize(spec.slots_len, 0);
        let mut accs = Vec::new();
        accs.try_reserve_exact(spec.slots_len * spec.acc_rw)
            .map_err(|e| {
                DataFusionError::ResourcesExhausted(format!("R1 dense tent accs alloc failed: {e}"))
            })?;
        let actual_bytes = slots
            .capacity()
            .saturating_mul(4)
            .saturating_add(accs.capacity().saturating_mul(8));
        if actual_bytes > res.reserved() && res.sync_exact(actual_bytes).is_err() {
            return Ok(None);
        }
        Ok(Some(Self { slots, accs, res }))
    }

    fn reset(&mut self) {
        if !self.accs.is_empty() {
            self.slots.fill(0);
            self.accs.clear();
        }
    }

    fn into_dense_sink(
        self,
        layout: Arc<DistinctEngineLayout>,
        spec: DenseDomainSpec,
        r2_target: (u8, usize),
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> R2DenseSink {
        R2DenseSink {
            layout,
            lo: spec.lo,
            span: spec.span,
            r2_target,
            owners,
            pool: Arc::clone(pool),
            res: self.res,
            slots: self.slots,
            accs: self.accs,
        }
    }
}

/// Mutable state threaded through recursive Round-1 pair deduplication and
/// direct Stage-2 sink conversion.
struct R1OwnerCtx<'a, P: PartitionInput> {
    layout: &'a Arc<DistinctEngineLayout>,
    input: &'a P,
    pbits: u8,
    owners: usize,
    owner_rows: u64,
    r2_target: (u8, usize),
    fit: usize,
    ident_fit: usize,
    dense_spec: Option<DenseDomainSpec>,
    dense_ident_disabled: bool,
    table: &'a mut Vec<u64>,
    table_dirty_words: usize,
    tentative: Option<OwnedTentativeDense>,
    r2_headroom: &'a mut Option<FusedReservation>,
    sink: &'a mut Option<R2StageSink>,
    stats: &'a mut OwnerFoldStats,
    pool: &'a Arc<dyn MemoryPool>,
    cancel: &'a CancelFlag,
}

/// Returns available pool headroom in bytes (`usize::MAX` if unbounded).
#[inline]
fn pool_available_bytes(pool: &Arc<dyn MemoryPool>) -> usize {
    match pool.memory_limit() {
        MemoryLimit::Finite(limit) => limit.saturating_sub(pool.reserved()),
        MemoryLimit::Infinite | MemoryLimit::Unknown => usize::MAX,
    }
}

/// Computes `floor_pow2(x.max(1))`.
#[inline]
const fn floor_pow2(x: usize) -> usize {
    if x <= 1 {
        1
    } else {
        1_usize << (usize::BITS - 1 - x.leading_zeros())
    }
}

/// Computes open-addressed table slot capacity clamped to `[64.min(fit), fit]`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `fit < 2`.
#[inline]
fn table_cap_for(groups: usize, fit: usize) -> DataFusionResult<usize> {
    let cap = groups
        .saturating_mul(2)
        .checked_next_power_of_two()
        .unwrap_or(fit)
        .max(64)
        .min(fit);
    if cap < 2 {
        return Err(DataFusionError::ResourcesExhausted(
            "R1 pair owner table capacity below 2".to_owned(),
        ));
    }
    Ok(cap)
}

/// Compares `KW` fixed key words without calling dynamic slice `memcmp`.
#[inline]
#[must_use]
fn keys_equal<const KW: usize>(a: &[u64], b: &[u64]) -> bool {
    match KW {
        1 => a[0] == b[0],
        2 => a[0] == b[0] && a[1] == b[1],
        3 => a[0] == b[0] && a[1] == b[1] && a[2] == b[2],
        4 => a[0] == b[0] && a[1] == b[1] && a[2] == b[2] && a[3] == b[3],
        _ => a[..KW] == b[..KW],
    }
}

/// Computes `KeyHash` over `KW` leading words without dynamic slice loop bounds.
#[inline]
#[must_use]
fn hash_fixed<const KW: usize>(words: &[u64]) -> KeyHash {
    match KW {
        1 => KeyHash::word(words[0]),
        2 => {
            let mut s = KeyHashStream::new(2);
            s.push(words[0]);
            s.push(words[1]);
            s.finish()
        }
        3 => {
            let mut s = KeyHashStream::new(3);
            s.push(words[0]);
            s.push(words[1]);
            s.push(words[2]);
            s.finish()
        }
        4 => {
            let mut s = KeyHashStream::new(4);
            s.push(words[0]);
            s.push(words[1]);
            s.push(words[2]);
            s.push(words[3]);
            s.finish()
        }
        _ => KeyHash::of(&words[..KW]),
    }
}

/// Mutable probing cursor over `table[..cap * rw]`.
struct R1PairProbe<'a> {
    table: &'a mut [u64],
    desc: &'a RecordDesc,
    cancel: &'a CancelFlag,
    cap: usize,
    full_at: usize,
    used_bits: u32,
    pbits: u32,
    depth: u32,
    sub: u64,
    table_len: usize,
    observed_n: usize,
    filled: bool,
    processed: usize,
    ops: usize,
}

impl R1PairProbe<'_> {
    fn visit_block(
        &mut self,
        block: &[u64],
        pure_dedup: bool,
    ) -> DataFusionResult<ControlFlow<()>> {
        let kw = self.desc.key_words;
        if pure_dedup {
            return match kw {
                1 => self.visit_block_spec::<1, 0>(block),
                2 => self.visit_block_spec::<2, 0>(block),
                3 => self.visit_block_spec::<3, 0>(block),
                4 => self.visit_block_spec::<4, 0>(block),
                _ => self.visit_block_generic::<true>(block),
            };
        }
        let single_mincode = self.desc.implicit_count
            && self.desc.riding_slots() == 1
            && self.desc.slots.len() == 2
            && self.desc.slots[0].kind == SlotKind::MinCode
            && self.desc.validity.is_some();
        if single_mincode {
            return match kw {
                1 => self.visit_block_spec::<1, 1>(block),
                2 => self.visit_block_spec::<2, 1>(block),
                3 => self.visit_block_spec::<3, 1>(block),
                4 => self.visit_block_spec::<4, 1>(block),
                _ => self.visit_block_generic::<false>(block),
            };
        }
        match kw {
            1 => self.visit_block_spec::<1, 2>(block),
            2 => self.visit_block_spec::<2, 2>(block),
            3 => self.visit_block_spec::<3, 2>(block),
            4 => self.visit_block_spec::<4, 2>(block),
            _ => self.visit_block_generic::<false>(block),
        }
    }

    /// Specialization `FOLD_MODE`: `0` = pure dedup, `1` = single `MinCode` rep, `2` = generic `fold_record`.
    fn visit_block_spec<const KW: usize, const FOLD_MODE: u8>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let rw = self.desc.words();
        let cap = self.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let sentinel = self.desc.sentinel();
        let full_at = self.full_at;
        let mincode_off = if FOLD_MODE == 1 {
            self.desc.slots[0].offset
        } else {
            0
        };
        let v_off = if FOLD_MODE == 1 {
            self.desc.validity.unwrap_or(0)
        } else {
            0
        };

        for rec in block.chunks_exact(rw) {
            if self.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(self.processed)?;
            }
            self.processed += 1;

            let full_hash = hash_fixed::<KW>(rec);
            if self.depth > 0 && full_hash.sub(self.pbits, self.depth) != self.sub {
                continue;
            }
            let mut slot = full_hash.home(cap_bits, self.used_bits);
            for _ in 0..cap {
                if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(self.ops)?;
                }
                self.ops += 1;
                let off = slot * rw;
                if self.table[off + sentinel] == 0 {
                    if self.table_len >= full_at {
                        self.filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    copy_words(&mut self.table[off..off + rw], rec);
                    self.table_len += 1;
                    self.observed_n += 1;
                    break;
                }
                if keys_equal::<KW>(&self.table[off..off + KW], rec) {
                    if FOLD_MODE == 0 {
                        if rec[sentinel] != 1 {
                            fold_record(self.desc, &mut self.table[off..off + rw], rec)?;
                        }
                    } else if FOLD_MODE == 1 {
                        let sv = rec[v_off];
                        if (sv & 1) != 0 {
                            let dv = self.table[off + v_off];
                            let s_code = rec[mincode_off];
                            if (dv & 1) == 0 || s_code < self.table[off + mincode_off] {
                                self.table[off + mincode_off] = s_code;
                                self.table[off + v_off] = dv | 1;
                            }
                        }
                        if (sv & 0xff00) != 0 {
                            self.table[off + v_off] |= 0x0100;
                        }
                    } else {
                        fold_record(self.desc, &mut self.table[off..off + rw], rec)?;
                    }
                    self.observed_n += 1;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn visit_block_generic<const PURE_DEDUP: bool>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let rw = self.desc.words();
        let kw = self.desc.key_words;
        let cap = self.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let sentinel = self.desc.sentinel();
        let full_at = self.full_at;

        for rec in block.chunks_exact(rw) {
            if self.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(self.processed)?;
            }
            self.processed += 1;

            let full_hash = KeyHash::of(&rec[..kw]);
            if self.depth > 0 && full_hash.sub(self.pbits, self.depth) != self.sub {
                continue;
            }
            let mut slot = full_hash.home(cap_bits, self.used_bits);
            for _ in 0..cap {
                if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(self.ops)?;
                }
                self.ops += 1;
                let off = slot * rw;
                if self.table[off + sentinel] == 0 {
                    if self.table_len >= full_at {
                        self.filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    copy_words(&mut self.table[off..off + rw], rec);
                    self.table_len += 1;
                    self.observed_n += 1;
                    break;
                }
                if self.table[off..off + kw] == rec[..kw] {
                    if !PURE_DEDUP || rec[sentinel] != 1 {
                        fold_record(self.desc, &mut self.table[off..off + rw], rec)?;
                    }
                    self.observed_n += 1;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// Allocates capacity-governed backing `Vec<u64>` for Round-1 pair probing
/// without eagerly zeroing unused trailing capacity.
fn alloc_r1_pair_table(
    rec_bytes: usize,
    max_part: usize,
    owners: usize,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Vec<u64>, FusedReservation, usize)> {
    let min_bytes =
        DistinctEngineLayout::align_u64_words_len(64_usize.saturating_mul(rec_bytes)) * 8;
    let floor_bytes =
        DistinctEngineLayout::align_u64_words_len(2_usize.saturating_mul(rec_bytes)) * 8;
    let ideal_slots = max_part
        .saturating_mul(2)
        .max(64)
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX);
    let ideal_bytes = DistinctEngineLayout::align_u64_words_len(
        ideal_slots
            .saturating_mul(rec_bytes)
            .min(OWNER_TABLE_CAP_DEFAULT)
            .max(min_bytes),
    ) * 8;
    let avail = pool_available_bytes(pool);
    let share = (avail / owners.max(1)).max(floor_bytes);
    let mut table_bytes = match pool.memory_limit() {
        MemoryLimit::Finite(_) => ideal_bytes.min(share).max(floor_bytes),
        MemoryLimit::Infinite | MemoryLimit::Unknown => ideal_bytes,
    };

    let mut res = FusedReservation::new("DistinctR1PairTable", pool);
    loop {
        match res.sync_exact(table_bytes) {
            Ok(()) => break,
            Err(DataFusionError::ResourcesExhausted(_)) if table_bytes > floor_bytes => {
                let next =
                    DistinctEngineLayout::align_u64_words_len((table_bytes / 2).max(floor_bytes))
                        * 8;
                table_bytes = if next >= table_bytes {
                    floor_bytes
                } else {
                    next
                };
            }
            Err(err) => return Err(err),
        }
    }
    let cap_words = table_bytes / 8;
    let mut table = Vec::new();
    table.try_reserve_exact(cap_words).map_err(|e| {
        DataFusionError::ResourcesExhausted(format!("R1 pair table alloc failed: {e}"))
    })?;
    let actual_cap_bytes = table.capacity().saturating_mul(8);
    if actual_cap_bytes > res.reserved() && res.sync_exact(actual_cap_bytes).is_err() {
        table.shrink_to(cap_words);
    }
    Ok((table, res, table_bytes))
}

/// Probes one sub-partition into `ctx.table[..cap * rw]`, returning
/// `(filled, table_len, observed_n)`.
fn probe_r1_pair_sub<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    sub: R1SubState,
    cap: usize,
) -> DataFusionResult<(bool, usize, usize)> {
    let pair_desc = &ctx.layout.fold.record;
    let rw = pair_desc.words();
    let need_words = cap * rw;
    let dirty_prefix = need_words.min(ctx.table_dirty_words.min(ctx.table.len()));
    if dirty_prefix > 0 {
        ctx.table[..dirty_prefix].fill(0);
    }
    if ctx.table.len() < need_words {
        ctx.table.resize(need_words, 0);
    }
    ctx.table_dirty_words = ctx.table_dirty_words.max(need_words);
    let pure_dedup =
        pair_desc.riding_slots() == 0 && pair_desc.validity.is_none() && pair_desc.slots.len() <= 1;
    let used_bits = u32::from(ctx.pbits) + u32::from(sub.depth) * SUB_SPLIT_BITS;
    let mut probe = R1PairProbe {
        table: &mut ctx.table[..need_words],
        desc: pair_desc,
        cancel: ctx.cancel,
        cap,
        full_at: fill_threshold(cap),
        used_bits,
        pbits: u32::from(ctx.pbits),
        depth: u32::from(sub.depth),
        sub: sub.sub,
        table_len: 0,
        observed_n: 0,
        filled: false,
        processed: 0,
        ops: 0,
    };
    ctx.input.visit_partition(sub.partition, &mut |block| {
        probe.visit_block(block, pure_dedup)
    })?;
    Ok((probe.filled, probe.table_len, probe.observed_n))
}

/// Borrowed target for tentative dense group accumulators during a single
/// sub-partition probe.
enum TentativeDenseTarget<'a> {
    Owned {
        slots: &'a mut [u32],
        accs: &'a mut Vec<u64>,
    },
    TableTail {
        slots_words: &'a mut [u64],
        accs: &'a mut [u64],
        groups: usize,
    },
}

impl TentativeDenseTarget<'_> {
    #[inline]
    fn read_slot(&self, ri: usize) -> u32 {
        match self {
            Self::Owned { slots, .. } => slots[ri],
            Self::TableTail { slots_words, .. } => T1::read_u32(slots_words, 0, ri),
        }
    }

    /// Rider-free single-group accumulator update for `acc_rw`-word dense
    /// accumulators laid out by [`rider_free_acc_words`].
    ///
    /// `ri` is the pair's dense domain slot, and the accumulator's distinct
    /// count is its last word. A `TableTail` target's `accs` holds one
    /// `acc_rw`-word record per domain slot that can open.
    ///
    /// # Panics
    ///
    /// Panics if `ri` is out of bounds for the slot table, `acc_rw` exceeds
    /// `4`, or a `TableTail` target's `accs` cannot hold the next record.
    #[inline]
    fn note_pair_rider_free(
        &mut self,
        (ri, pair): (usize, &[u64]),
        distinct: &DistinctDesc,
        acc_rw: usize,
        is_new_pair: bool,
    ) {
        let slot_1based = self.read_slot(ri);
        if slot_1based == 0 {
            let init = rider_free_acc_init(pair, distinct, u64::from(is_new_pair));
            let words = &init[..acc_rw];
            match self {
                Self::Owned { slots, accs } => {
                    let next_g = accs.len() / acc_rw + 1;
                    accs.extend_from_slice(words);
                    slots[ri] = u32::try_from(next_g).unwrap_or(u32::MAX);
                }
                Self::TableTail {
                    slots_words,
                    accs,
                    groups,
                } => {
                    let start = *groups * acc_rw;
                    *groups += 1;
                    T1::write_u32(
                        slots_words,
                        0,
                        ri,
                        u32::try_from(*groups).unwrap_or(u32::MAX),
                    );
                    accs[start..start + acc_rw].copy_from_slice(words);
                }
            }
            return;
        }
        if is_new_pair {
            let off = slot_1based as usize * acc_rw - 1;
            match self {
                Self::Owned { accs, .. } => accs[off] = accs[off].wrapping_add(1),
                Self::TableTail { accs, .. } => accs[off] = accs[off].wrapping_add(1),
            }
        }
    }

    /// Folds one Round-1 `pair` into the dense accumulator for domain slot
    /// `ri`, initializing the slot on first sight, counting `is_new_pair`
    /// distinct identities, and folding ordinary riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if a rider slot fold fails.
    fn note_pair(
        &mut self,
        ri: usize,
        pair: &[u64],
        fold: &FoldDesc,
        distinct: &DistinctDesc,
        is_new_pair: bool,
    ) -> DataFusionResult<()> {
        let pair_desc = &fold.record;
        let acc_desc = &fold.accumulator;
        if let Some(acc_rw) = rider_free_acc_words(fold, distinct) {
            self.note_pair_rider_free((ri, pair), distinct, acc_rw, is_new_pair);
            return Ok(());
        }
        let acc_rw = acc_desc.words();
        let mut slot_1based = self.read_slot(ri);
        if slot_1based == 0 {
            let acc_dst = match self {
                Self::Owned { slots, accs } => {
                    let next_g = accs.len() / acc_rw + 1;
                    let start = accs.len();
                    accs.resize(start + acc_rw, 0);
                    let s_u32 = u32::try_from(next_g).unwrap_or(u32::MAX);
                    slots[ri] = s_u32;
                    slot_1based = s_u32;
                    &mut accs[start..start + acc_rw]
                }
                Self::TableTail {
                    slots_words,
                    accs,
                    groups,
                } => {
                    let start = *groups * acc_rw;
                    *groups += 1;
                    let s_u32 = u32::try_from(*groups).unwrap_or(u32::MAX);
                    T1::write_u32(slots_words, 0, ri, s_u32);
                    slot_1based = s_u32;
                    let dst = &mut accs[start..start + acc_rw];
                    dst.fill(0);
                    dst
                }
            };
            copy_accumulator_key_words(
                pair,
                acc_desc,
                distinct,
                &mut acc_dst[..acc_desc.key_words],
            );
            if acc_desc.validity.is_none() {
                for slot in &*acc_desc.slots {
                    if slot.kind == SlotKind::MinCode {
                        acc_dst[slot.offset] = MINCODE_NONE;
                    }
                }
            }
            acc_dst[acc_desc.sentinel()] = 1;
            set_record_valid(acc_desc, acc_dst, 0);
        }

        let off = (slot_1based as usize - 1) * acc_rw;
        let acc_dst = match self {
            Self::Owned { accs, .. } => &mut accs[off..off + acc_rw],
            Self::TableTail { accs, .. } => &mut accs[off..off + acc_rw],
        };
        if is_new_pair {
            let count_slot = distinct.count_slots[0];
            let c_off = acc_desc.slots[count_slot].offset;
            acc_dst[c_off] = acc_dst[c_off].wrapping_add(1);
            set_record_valid(acc_desc, acc_dst, count_slot);
        }
        if pair_desc.riding_slots() > 0 {
            if record_null_seen(pair_desc, pair) {
                set_record_null_seen(acc_desc, acc_dst);
            }
            let has_validity = pair_desc.validity.is_some();
            for j in 0..pair_desc.riding_slots() {
                if has_validity && !record_valid(pair_desc, pair, j) {
                    continue;
                }
                fold_slot_between(acc_desc, acc_dst, 2 + j, pair_desc, pair, j)?;
            }
        }
        Ok(())
    }
}

/// Fused Round-1 compact 2-word identity probe `[ri + 1, arg]` writing
/// observed group accumulators directly into [`TentativeDenseTarget`].
struct R1DenseIdentProbe<'a> {
    ident_table: &'a mut [u64],
    tent: TentativeDenseTarget<'a>,
    fold: &'a FoldDesc,
    distinct: &'a DistinctDesc,
    spec: DenseDomainSpec,
    cancel: &'a CancelFlag,
    cap: usize,
    full_at: usize,
    used_bits: u32,
    pbits: u32,
    depth: u32,
    sub: u64,
    table_len: usize,
    observed_n: usize,
    filled: bool,
    domain_miss: bool,
    processed: usize,
    ops: usize,
}

impl R1DenseIdentProbe<'_> {
    /// Probes every pair in `block` through the key-width-specialized
    /// [`Self::visit_block_spec`], breaking when the identity table fills or a
    /// key leaves the dense domain.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or accumulator fold failure.
    fn visit_block(&mut self, block: &[u64]) -> DataFusionResult<ControlFlow<()>> {
        match self.fold.record.key_words {
            2 => self.visit_block_spec::<2>(block),
            3 => self.visit_block_spec::<3>(block),
            _ => self.visit_block_spec::<0>(block),
        }
    }

    /// [`Self::visit_block`] specialized for `KW` key words (`0` = any width):
    /// skips pairs outside this probe's sub-partition, folds flagged (NULL-argument)
    /// pairs into their tentative accumulator, and inserts the rest into the dense
    /// identity table, breaking when the table reaches `full_at` or a key leaves
    /// the dense domain.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or accumulator fold failure.
    fn visit_block_spec<const KW: usize>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let pair_rw = self.fold.record.words();
        let kw = self.fold.record.key_words;
        let cap = self.cap;
        let cap_bits = cap.trailing_zeros();
        let mask = cap - 1;
        let full_at = self.full_at;
        let rider_free = rider_free_acc_words(self.fold, self.distinct);

        for rec in block.chunks_exact(pair_rw) {
            if self.processed.is_multiple_of(CANCEL_POLL_INTERVAL) {
                self.cancel.check_hot(self.processed)?;
            }
            self.processed += 1;

            let full_hash = if KW == 0 {
                KeyHash::of(&rec[..kw])
            } else {
                hash_fixed::<KW>(rec)
            };
            if self.depth > 0 && full_hash.sub(self.pbits, self.depth) != self.sub {
                continue;
            }
            let Some(ri) = R2DenseSink::resolve_slot_index_for(
                self.distinct,
                self.spec.has_group_flags,
                self.spec.lo,
                self.spec.span,
                rec,
            ) else {
                self.domain_miss = true;
                return Ok(ControlFlow::Break(()));
            };
            let flagged = match (self.spec.flags_word, self.spec.null_arg_bit) {
                (Some(fw), Some(bit)) => ((rec[fw] >> bit) & 1) != 0,
                _ => false,
            };
            if flagged {
                self.observed_n += 1;
                if let Some(acc_rw) = rider_free {
                    if self.tent.read_slot(ri) == 0 {
                        self.tent
                            .note_pair_rider_free((ri, rec), self.distinct, acc_rw, false);
                    }
                } else {
                    self.tent
                        .note_pair(ri, rec, self.fold, self.distinct, false)?;
                }
                continue;
            }
            let id = (ri as u64) + 1;
            let mut slot = full_hash.home(cap_bits, self.used_bits);
            for _ in 0..cap {
                if self.ops.is_multiple_of(CANCEL_POLL_INTERVAL) {
                    self.cancel.check_hot(self.ops)?;
                }
                self.ops += 1;
                let off = slot * 2;
                if self.ident_table[off] == 0 {
                    if self.table_len >= full_at {
                        self.filled = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    self.ident_table[off] = id;
                    self.ident_table[off + 1] = rec[1];
                    self.table_len += 1;
                    self.observed_n += 1;
                    if let Some(acc_rw) = rider_free {
                        self.tent
                            .note_pair_rider_free((ri, rec), self.distinct, acc_rw, true);
                    } else {
                        self.tent
                            .note_pair(ri, rec, self.fold, self.distinct, true)?;
                    }
                    break;
                }
                if self.ident_table[off] == id && self.ident_table[off + 1] == rec[1] {
                    self.observed_n += 1;
                    if rider_free.is_none() {
                        self.tent
                            .note_pair(ri, rec, self.fold, self.distinct, false)?;
                    }
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// Outcome of probing one sub-partition in fused dense-identity mode.
enum DenseIdentProbeOutcome {
    /// Sub-partition completed without overflow or out-of-domain keys.
    Committed { table_len: usize, observed_n: usize },
    /// Identity hash table saturated; tentative state was discarded cleanly.
    TableFull { observed_n: usize },
    /// Key fell outside `[lo, lo + span)`; tentative state was discarded cleanly.
    DomainMiss,
    /// Tentative workspace could not be reserved; caller should use ordinary path.
    Declined,
}

/// Selects and prepares either `ctx.table` tail or an [`OwnedTentativeDense`]
/// workspace for one sub-partition dense-identity probe.
fn prepare_dense_ident_workspace<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    ident_words: usize,
    tail_need: usize,
    spec: DenseDomainSpec,
) -> DataFusionResult<Option<(bool, Option<OwnedTentativeDense>)>> {
    let use_table_tail =
        matches!(ctx.sink, Some(R2StageSink::Dense(_))) && tail_need <= ctx.table.capacity();
    let owned_tent = if use_table_tail {
        None
    } else if let Some(mut t) = ctx.tentative.take() {
        t.reset();
        Some(t)
    } else {
        let label = if ctx.sink.is_none() {
            "DistinctR2Dense"
        } else {
            "DistinctR2DenseTentative"
        };
        let Some(t) = OwnedTentativeDense::try_open(spec, label, ctx.owners, ctx.pool)? else {
            return Ok(None);
        };
        Some(t)
    };
    let need_table_words = if use_table_tail {
        tail_need
    } else {
        ident_words
    };
    let dirty_ident = ident_words.min(ctx.table_dirty_words.min(ctx.table.len()));
    if dirty_ident > 0 {
        ctx.table[..dirty_ident].fill(0);
    }
    if ctx.table.len() < need_table_words {
        ctx.table.resize(need_table_words, 0);
    }
    ctx.table_dirty_words = ctx.table_dirty_words.max(need_table_words);
    Ok(Some((use_table_tail, owned_tent)))
}

/// Commits tentative dense accumulators from a completed sub-partition into
/// `ctx.sink` without walking the identity hash table.
fn commit_dense_ident_result<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    spec: DenseDomainSpec,
    acc_slice_range: Option<(usize, usize)>,
    owned_tent: Option<OwnedTentativeDense>,
) -> DataFusionResult<()> {
    if let Some((acc_start, acc_end)) = acc_slice_range {
        if acc_end > acc_start {
            let Some(R2StageSink::Dense(dense)) = ctx.sink.as_mut() else {
                return Err(DataFusionError::Internal(
                    "table-tail dense probe missing R2DenseSink".to_owned(),
                ));
            };
            dense.merge_tentative_accs(&ctx.table[acc_start..acc_end], ctx.cancel)?;
            #[cfg(any(test, feature = "test-support"))]
            {
                ctx.stats.dense_r1_converted = true;
            }
        }
        return Ok(());
    }
    let Some(mut t) = owned_tent else {
        return Ok(());
    };
    if t.accs.is_empty() {
        t.reset();
        ctx.tentative = Some(t);
        return Ok(());
    }
    match ctx.sink.as_mut() {
        None => {
            drop(ctx.r2_headroom.take());
            let dense = t.into_dense_sink(
                Arc::clone(ctx.layout),
                spec,
                ctx.r2_target,
                ctx.owners,
                ctx.pool,
            );
            *ctx.sink = Some(R2StageSink::Dense(dense));
        }
        Some(R2StageSink::Dense(dense)) => {
            dense.merge_tentative_accs(&t.accs, ctx.cancel)?;
            t.reset();
            ctx.tentative = Some(t);
        }
        Some(R2StageSink::Ordinary(_)) => {
            return Err(DataFusionError::Internal(
                "owned tentative dense unexpectedly paired with ordinary sink".to_owned(),
            ));
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        ctx.stats.dense_r1_converted = true;
    }
    Ok(())
}

/// Runs one fused compact-identity + tentative dense-accumulator probe over `sub`
/// and commits observed accumulators to `ctx.sink` only on full completion.
fn try_probe_r1_dense_ident_sub<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    sub: R1SubState,
    cap: usize,
    spec: DenseDomainSpec,
) -> DataFusionResult<DenseIdentProbeOutcome> {
    let ident_words = cap * 2;
    let slot_words = spec.slots_len.div_ceil(2);
    let tail_need = ident_words + slot_words + spec.slots_len * spec.acc_rw;
    let Some((use_table_tail, mut owned_tent)) =
        prepare_dense_ident_workspace(ctx, ident_words, tail_need, spec)?
    else {
        return Ok(DenseIdentProbeOutcome::Declined);
    };

    let (ident_table, tent_target) = if use_table_tail {
        let (ident_table, rest) = ctx.table[..tail_need].split_at_mut(ident_words);
        let (slots_words, accs) = rest.split_at_mut(slot_words);
        slots_words.fill(0);
        (
            ident_table,
            TentativeDenseTarget::TableTail {
                slots_words,
                accs,
                groups: 0,
            },
        )
    } else {
        let t = owned_tent.as_mut().expect("owned tentative dense");
        (
            &mut ctx.table[..ident_words],
            TentativeDenseTarget::Owned {
                slots: &mut t.slots,
                accs: &mut t.accs,
            },
        )
    };

    let (table_len, observed_n, tail_range) = {
        let distinct = ctx.layout.fold.distinct.as_ref().expect("distinct desc");
        let used_bits = u32::from(ctx.pbits) + u32::from(sub.depth) * SUB_SPLIT_BITS;
        let mut probe = R1DenseIdentProbe {
            ident_table,
            tent: tent_target,
            fold: &ctx.layout.fold,
            distinct,
            spec,
            cancel: ctx.cancel,
            cap,
            full_at: fill_threshold(cap),
            used_bits,
            pbits: u32::from(ctx.pbits),
            depth: u32::from(sub.depth),
            sub: sub.sub,
            table_len: 0,
            observed_n: 0,
            filled: false,
            domain_miss: false,
            processed: 0,
            ops: 0,
        };
        let visit_res = ctx
            .input
            .visit_partition(sub.partition, &mut |block| probe.visit_block(block));
        if let Err(e) = visit_res {
            if let Some(mut t) = owned_tent {
                t.reset();
                ctx.tentative = Some(t);
            }
            return Err(e);
        }
        if probe.domain_miss {
            drop(owned_tent);
            return Ok(DenseIdentProbeOutcome::DomainMiss);
        }
        if probe.filled {
            let observed_n = probe.observed_n;
            if let Some(mut t) = owned_tent {
                t.reset();
                ctx.tentative = Some(t);
            }
            return Ok(DenseIdentProbeOutcome::TableFull { observed_n });
        }
        let tail_range = match probe.tent {
            TentativeDenseTarget::TableTail { groups, .. } => {
                let start = ident_words + slot_words;
                Some((start, start + groups * spec.acc_rw))
            }
            TentativeDenseTarget::Owned { .. } => None,
        };
        (probe.table_len, probe.observed_n, tail_range)
    };
    commit_dense_ident_result(ctx, spec, tail_range, owned_tent)?;
    Ok(DenseIdentProbeOutcome::Committed {
        table_len,
        observed_n,
    })
}

/// Ordinary Round-1 pair-table deduplication + conversion for `sub`.
fn fold_r1_pair_sub_ordinary<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    sub: R1SubState,
) -> DataFusionResult<()> {
    ctx.cancel.check_boundary()?;
    let cap = table_cap_for(sub.groups, ctx.fit)?;
    let (filled, table_len, observed_n) = probe_r1_pair_sub(ctx, sub, cap)?;
    if !filled {
        ctx.stats.groups_folded += u64::try_from(table_len).unwrap_or(u64::MAX);
        ctx.stats.records_folded += u64::try_from(observed_n).unwrap_or(u64::MAX);
        if table_len > 0 {
            let need_words = cap * ctx.layout.fold.record.words();
            let active_sink = if let Some(s) = ctx.sink.as_mut() {
                s
            } else {
                drop(ctx.r2_headroom.take());
                let opened = R2StageSink::try_open(
                    Arc::clone(ctx.layout),
                    ctx.r2_target,
                    ctx.stats.groups_folded.max(16),
                    ctx.owner_rows,
                    ctx.owners,
                    !ctx.dense_ident_disabled,
                    ctx.pool,
                )?;
                #[cfg(any(test, feature = "test-support"))]
                if matches!(opened, R2StageSink::Dense(_)) {
                    ctx.stats.dense_r1_converted = true;
                }
                ctx.sink.insert(opened)
            };
            active_sink.push_dedup_table(&ctx.table[..need_words], cap, ctx.cancel)?;
        }
        return Ok(());
    }

    ctx.stats.insert_failures += 1;
    if sub.should_reread() {
        let reread_cap = table_cap_for(sub.est, ctx.fit)?;
        if reread_cap > cap {
            return fold_r1_pair_sub_ordinary(ctx, sub.into_reread());
        }
    }
    let next_bits = u32::from(ctx.pbits) + (u32::from(sub.depth) + 1) * SUB_SPLIT_BITS;
    if next_bits > MAX_ROUTE_BITS {
        return Err(DataFusionError::ResourcesExhausted(
            "R1 pair owner exhausted 63-bit route depth".to_owned(),
        ));
    }
    ctx.stats.sub_retries += 1;
    for branch in 0..8_u64 {
        fold_r1_pair_sub_ordinary(ctx, sub.child(branch, observed_n))?;
    }
    Ok(())
}

/// Deduplicates one partition (using fused compact identity + dense accumulator
/// when the integer domain fits, or ordinary pair probing + conversion otherwise)
/// and commits completed group accumulators directly to `ctx.sink`.
fn fold_r1_pair_sub<P: PartitionInput>(
    ctx: &mut R1OwnerCtx<'_, P>,
    sub: R1SubState,
) -> DataFusionResult<()> {
    ctx.cancel.check_boundary()?;
    let Some(spec) = ctx.dense_spec else {
        return fold_r1_pair_sub_ordinary(ctx, sub);
    };
    if ctx.dense_ident_disabled || matches!(ctx.sink, Some(R2StageSink::Ordinary(_))) {
        return fold_r1_pair_sub_ordinary(ctx, sub);
    }

    let cap = table_cap_for(sub.groups, ctx.ident_fit)?;
    match try_probe_r1_dense_ident_sub(ctx, sub, cap, spec)? {
        DenseIdentProbeOutcome::Committed {
            table_len,
            observed_n,
        } => {
            ctx.stats.groups_folded += u64::try_from(table_len).unwrap_or(u64::MAX);
            ctx.stats.records_folded += u64::try_from(observed_n).unwrap_or(u64::MAX);
            Ok(())
        }
        DenseIdentProbeOutcome::Declined => fold_r1_pair_sub_ordinary(ctx, sub),
        DenseIdentProbeOutcome::DomainMiss => {
            ctx.dense_ident_disabled = true;
            if matches!(ctx.sink, Some(R2StageSink::Dense(_)))
                && let Some(R2StageSink::Dense(dense)) = ctx.sink.take()
            {
                let ord = dense.into_ordinary(ctx.cancel)?;
                *ctx.sink = Some(R2StageSink::Ordinary(Box::new(ord)));
            }
            fold_r1_pair_sub_ordinary(ctx, sub)
        }
        DenseIdentProbeOutcome::TableFull { observed_n } => {
            ctx.stats.insert_failures += 1;
            if sub.should_reread() {
                let reread_cap = table_cap_for(sub.est, ctx.ident_fit)?;
                if reread_cap > cap {
                    return fold_r1_pair_sub(ctx, sub.into_reread());
                }
            }
            let next_bits = u32::from(ctx.pbits) + (u32::from(sub.depth) + 1) * SUB_SPLIT_BITS;
            if next_bits > MAX_ROUTE_BITS {
                return Err(DataFusionError::ResourcesExhausted(
                    "R1 dense-ident owner exhausted 63-bit route depth".to_owned(),
                ));
            }
            ctx.stats.sub_retries += 1;
            for branch in 0..8_u64 {
                fold_r1_pair_sub(ctx, sub.child(branch, observed_n))?;
            }
            Ok(())
        }
    }
}

/// Executes Round-1 pair deduplication over `parts` directly into a reusable
/// owner hash table and converts live slots straight into this owner's
/// partitioned Stage-2 accumulator [`BlockStore`] without `Runs` materialization.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory exhaustion, overflow, or
/// route-depth saturation.
pub(crate) fn fold_and_convert_owner_r1(
    layout: &Arc<DistinctEngineLayout>,
    r1_shape: (u8, usize),
    input: &impl PartitionInput,
    parts: &[u32],
    r2_target: (u8, usize),
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<(Option<BlockStore>, OwnerFoldStats)> {
    let (pbits, owners) = r1_shape;
    let mut total_assigned = 0_usize;
    let mut max_part = 0_usize;
    for &p in parts {
        let n = input.estimated_records(p);
        total_assigned = total_assigned.saturating_add(n);
        max_part = max_part.max(n);
    }
    if total_assigned == 0 {
        return Ok((None, OwnerFoldStats::default()));
    }

    let mut r2_headroom = Some(FusedReservation::new("DistinctR2Headroom", pool));
    if let Some(guard) = r2_headroom.as_mut() {
        guard.sync_exact(32 * 1024)?;
    }

    let pair_desc = &layout.fold.record;
    let rw = pair_desc.words();
    let rec_bytes = pair_desc.bytes().max(8);
    let (mut table, table_res, table_bytes) =
        alloc_r1_pair_table(rec_bytes, max_part, owners, pool)?;
    let owner_rows = u64::try_from(total_assigned).unwrap_or(u64::MAX);
    let fit = floor_pow2((table_bytes / 8) / rw.max(1));
    let ident_fit = floor_pow2((table_bytes / 8) / 2);
    let dense_spec = DenseDomainSpec::compute(layout, true, owner_rows, owners, pool);
    let cap_cap = if pbits >= 11 {
        usize::MAX
    } else {
        (1_usize << 20) / rec_bytes
    };

    let mut sink: Option<R2StageSink> = None;
    let mut stats = OwnerFoldStats {
        cap_bytes: table_bytes,
        scratch_reuses: u64::try_from(parts.len().saturating_sub(1)).unwrap_or(0),
        ..OwnerFoldStats::default()
    };

    let cancel_flag = CancelFlag::new(cancel.clone());
    {
        let mut ctx = R1OwnerCtx {
            layout,
            input,
            pbits,
            owners,
            owner_rows,
            r2_target,
            fit,
            ident_fit,
            dense_spec,
            dense_ident_disabled: false,
            table: &mut table,
            table_dirty_words: 0,
            tentative: None,
            r2_headroom: &mut r2_headroom,
            sink: &mut sink,
            stats: &mut stats,
            pool,
            cancel: &cancel_flag,
        };
        for &p in parts {
            let est = input.estimated_records(p);
            if est == 0 {
                continue;
            }
            let root_g = est.min(cap_cap);
            fold_r1_pair_sub(&mut ctx, R1SubState::root(p, est, root_g))?;
        }
    }

    drop(table);
    drop(table_res);
    drop(r2_headroom);
    let r2_store = match sink {
        Some(s) => Some(s.finish(&cancel_flag)?),
        None => None,
    };
    Ok((r2_store, stats))
}

/// Stage-1 -> Stage-2 sink selecting observed-only dense indexing when bounded
/// integer group domains permit, with safe replay fallback to [`R2AccumulatorSink`].
enum R2StageSink {
    Dense(R2DenseSink),
    Ordinary(Box<R2AccumulatorSink>),
}

impl R2StageSink {
    fn try_open(
        layout: Arc<DistinctEngineLayout>,
        r2_target: (u8, usize),
        est_groups: u64,
        owner_rows: u64,
        owners: usize,
        allow_dense: bool,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        if allow_dense
            && let Some(dense) =
                R2DenseSink::try_open(&layout, r2_target, owner_rows, owners, pool)?
        {
            return Ok(Self::Dense(dense));
        }
        Ok(Self::Ordinary(Box::new(R2AccumulatorSink::try_open(
            layout, r2_target, est_groups, owners, pool,
        )?)))
    }

    /// Folds live Round-1 slots of `table[..cap]` into the active sink,
    /// replacing a dense sink with its ordinary replay on an out-of-domain key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, spill
    /// failure, or memory exhaustion.
    fn push_dedup_table(
        &mut self,
        table: &[u64],
        cap: usize,
        cancel: &CancelFlag,
    ) -> DataFusionResult<()> {
        match self {
            Self::Dense(dense) => {
                if let Some(ordinary) = dense.push_dedup_table_or_fallback(table, cap, cancel)? {
                    *self = Self::Ordinary(Box::new(ordinary));
                }
                Ok(())
            }
            Self::Ordinary(ord) => ord.push_dedup_table_from(table, cap, 0, cancel),
        }
    }

    /// Finishes the active sink into its Round-2 [`BlockStore`], polling the
    /// query `cancel` through every final drain and flush.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, spill failure, or memory
    /// exhaustion.
    fn finish(self, cancel: &CancelFlag) -> DataFusionResult<BlockStore> {
        match self {
            Self::Dense(dense) => dense.finish(cancel),
            Self::Ordinary(ord) => ord.finish(cancel),
        }
    }
}

/// Observed-only dense accumulator sink eliminating Stage-1->Stage-2 `T1`
/// hashing for bounded signed-integer group domains, backed by a single
/// [`FusedReservation`].
struct R2DenseSink {
    layout: Arc<DistinctEngineLayout>,
    lo: i64,
    span: u32,
    r2_target: (u8, usize),
    owners: usize,
    pool: Arc<dyn MemoryPool>,
    slots: Vec<u32>,
    accs: Vec<u64>,
    /// Charge for `slots` and `accs`; declared last so both vectors drop
    /// before it releases on every exit, including `finish` and errors.
    res: FusedReservation,
}

impl R2DenseSink {
    fn try_open(
        layout: &Arc<DistinctEngineLayout>,
        r2_target: (u8, usize),
        owner_rows: u64,
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Option<Self>> {
        let Some(spec) = DenseDomainSpec::compute(layout, false, owner_rows, owners, pool) else {
            return Ok(None);
        };
        let avail = pool_available_bytes(pool);
        if avail / owners.max(1) < spec.total_bytes.saturating_add(64 << 10) {
            return Ok(None);
        }
        let mut res = FusedReservation::new("DistinctR2Dense", pool);
        if res.sync_exact(spec.total_bytes).is_err() {
            return Ok(None);
        }
        let mut slots = Vec::new();
        slots.try_reserve_exact(spec.slots_len).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("R2 dense slots alloc failed: {e}"))
        })?;
        slots.resize(spec.slots_len, 0);
        let acc_cap_words = spec.slots_len * spec.acc_rw;
        let mut accs = Vec::new();
        accs.try_reserve_exact(acc_cap_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("R2 dense accs alloc failed: {e}"))
        })?;
        let actual_bytes = slots
            .capacity()
            .saturating_mul(4)
            .saturating_add(accs.capacity().saturating_mul(8));
        if actual_bytes > res.reserved() && res.sync_exact(actual_bytes).is_err() {
            return Ok(None);
        }
        Ok(Some(Self {
            layout: Arc::clone(layout),
            lo: spec.lo,
            span: spec.span,
            r2_target,
            owners,
            pool: Arc::clone(pool),
            res,
            slots,
            accs,
        }))
    }

    #[inline]
    fn resolve_slot_index_for(
        distinct: &crate::oracle::engine::DistinctDesc,
        has_group_flags: bool,
        lo: i64,
        span: u32,
        pair: &[u64],
    ) -> Option<usize> {
        if has_group_flags
            && let Some(fw) = distinct.flags_word
            && (pair[fw] & 1) != 0
        {
            return usize::try_from(span).ok();
        }
        let key_i64 = i64::from_ne_bytes(pair[0].to_ne_bytes());
        let ri_u64 = key_i64.wrapping_sub(lo).cast_unsigned();
        if ri_u64 >= u64::from(span) {
            return None;
        }
        usize::try_from(ri_u64).ok()
    }

    #[inline]
    fn resolve_acc_slot_index_for(
        distinct: &DistinctDesc,
        has_group_flags: bool,
        lo: i64,
        span: u32,
        acc: &[u64],
    ) -> Option<usize> {
        if has_group_flags && distinct.flags_word.is_some() && (acc[distinct.group_words] & 1) != 0
        {
            return usize::try_from(span).ok();
        }
        let key_i64 = i64::from_ne_bytes(acc[0].to_ne_bytes());
        let ri_u64 = key_i64.wrapping_sub(lo).cast_unsigned();
        if ri_u64 >= u64::from(span) {
            return None;
        }
        usize::try_from(ri_u64).ok()
    }

    fn merge_tentative_accs(
        &mut self,
        tent_accs: &[u64],
        cancel: &CancelFlag,
    ) -> DataFusionResult<()> {
        let acc_desc = &self.layout.fold.accumulator;
        let distinct = self.layout.fold.distinct.as_ref().expect("distinct desc");
        let acc_rw = acc_desc.words();
        let has_group_flags = self.layout.has_group_flags;
        for (idx, tent_acc) in tent_accs.chunks_exact(acc_rw).enumerate() {
            if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                cancel.check_hot(idx)?;
            }
            let ri = Self::resolve_acc_slot_index_for(
                distinct,
                has_group_flags,
                self.lo,
                self.span,
                tent_acc,
            )
            .ok_or_else(|| {
                DataFusionError::Internal("tentative dense accumulator out of domain".to_owned())
            })?;
            let s = self.slots[ri];
            if s == 0 {
                let next_idx = self.accs.len() / acc_rw;
                self.accs.extend_from_slice(tent_acc);
                self.slots[ri] = u32::try_from(next_idx + 1).unwrap_or(u32::MAX);
            } else {
                let off = (s as usize - 1) * acc_rw;
                fold_record(acc_desc, &mut self.accs[off..off + acc_rw], tent_acc)?;
            }
        }
        Ok(())
    }

    /// Moves the dense accumulators into a fresh [`R2AccumulatorSink`],
    /// replaying them under `cancel` and releasing the dense reservation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, memory exhaustion, or a
    /// replay failure.
    fn drain_to_ordinary(&mut self, cancel: &CancelFlag) -> DataFusionResult<R2AccumulatorSink> {
        let acc_rw = self.layout.fold.accumulator.words();
        let accs = core::mem::take(&mut self.accs);
        let accs_bytes = accs.capacity().saturating_mul(size_of::<u64>());
        self.slots.clear();
        self.slots.shrink_to_fit();
        self.res.sync_exact(accs_bytes)?;
        let est = u64::try_from((accs.len() / acc_rw).max(16)).unwrap_or(16);
        let mut ord = R2AccumulatorSink::try_open(
            Arc::clone(&self.layout),
            self.r2_target,
            est,
            self.owners,
            &self.pool,
        )?;
        ord.push_raw_accs(&accs, cancel)?;
        drop(accs);
        self.res.sync_exact(0)?;
        Ok(ord)
    }

    /// Consumes `self` into an ordinary sink via [`Self::drain_to_ordinary`].
    ///
    /// # Errors
    ///
    /// Propagates [`Self::drain_to_ordinary`] failures.
    fn into_ordinary(mut self, cancel: &CancelFlag) -> DataFusionResult<R2AccumulatorSink> {
        self.drain_to_ordinary(cancel)
    }

    /// Consumes deduplicated pairs directly from `table[..cap * pair_rw]`, or
    /// falls back to [`R2AccumulatorSink`] replaying accumulated dense slots
    /// plus remaining `table` slots if an out-of-domain key appears.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, accumulator init or fold
    /// failure, or when draining into the ordinary sink fails.
    ///
    /// # Panics
    ///
    /// Panics if the layout lacks its distinct descriptor, which every distinct
    /// layout carries.
    fn push_dedup_table_or_fallback(
        &mut self,
        table: &[u64],
        cap: usize,
        cancel: &CancelFlag,
    ) -> DataFusionResult<Option<R2AccumulatorSink>> {
        let pair_desc = &self.layout.fold.record;
        let acc_desc = &self.layout.fold.accumulator;
        let distinct = self.layout.fold.distinct.as_ref().expect("distinct desc");
        let pair_rw = pair_desc.words();
        let sentinel = pair_desc.sentinel();
        let acc_rw = acc_desc.words();
        let has_group_flags = self.layout.has_group_flags;
        let rider_free = rider_free_acc_words(&self.layout.fold, distinct).is_some();
        let mut miss_slot = None;

        for (slot_idx, pair) in table[..cap * pair_rw].chunks_exact(pair_rw).enumerate() {
            if slot_idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                cancel.check_hot(slot_idx)?;
            }
            if pair[sentinel] == 0 {
                continue;
            }
            let Some(ri) =
                Self::resolve_slot_index_for(distinct, has_group_flags, self.lo, self.span, pair)
            else {
                miss_slot = Some(slot_idx);
                break;
            };
            let s = self.slots[ri];
            if rider_free {
                let flagged = match (distinct.flags_word, distinct.null_argument_bit) {
                    (Some(fw), Some(bit)) => ((pair[fw] >> bit) & 1) != 0,
                    _ => false,
                };
                if s == 0 {
                    let next_idx = self.accs.len() / acc_rw;
                    let init = rider_free_acc_init(pair, distinct, u64::from(!flagged));
                    self.accs.extend_from_slice(&init[..acc_rw]);
                    self.slots[ri] = u32::try_from(next_idx + 1).unwrap_or(u32::MAX);
                } else if !flagged {
                    let off = s as usize * acc_rw - 1;
                    self.accs[off] = self.accs[off].wrapping_add(1);
                }
                continue;
            }
            if s == 0 {
                let next_idx = self.accs.len() / acc_rw;
                let start = self.accs.len();
                self.accs.resize(start + acc_rw, 0);
                init_distinct_accumulator_in_place(
                    pair,
                    pair_desc,
                    acc_desc,
                    distinct,
                    &mut self.accs[start..start + acc_rw],
                )?;
                self.slots[ri] = u32::try_from(next_idx + 1).unwrap_or(u32::MAX);
            } else {
                let off = (s as usize - 1) * acc_rw;
                fold_pair_into_distinct_accumulator(
                    pair,
                    pair_desc,
                    acc_desc,
                    distinct,
                    &mut self.accs[off..off + acc_rw],
                )?;
            }
        }

        let Some(skip_slot) = miss_slot else {
            return Ok(None);
        };

        let mut ord = self.drain_to_ordinary(cancel)?;
        ord.push_dedup_table_from(table, cap, skip_slot, cancel)?;
        Ok(Some(ord))
    }

    fn finish(self, cancel: &CancelFlag) -> DataFusionResult<BlockStore> {
        let (r2_pbits, r2_num_parts) = self.r2_target;
        let acc_desc = &self.layout.fold.accumulator;
        let acc_rw = acc_desc.words();
        let mut r2_store = BlockStore::new(
            r2_num_parts,
            acc_rw,
            TrackedReservation::new("DistinctR2Store", &self.pool),
        )?;
        let mut batcher =
            ResplitPartBatcher::try_new(r2_num_parts, acc_rw, "DistinctR2DenseBatch", &self.pool)?;
        let pbits = u32::from(r2_pbits);
        for (idx, acc) in self.accs.chunks_exact(acc_rw).enumerate() {
            if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                cancel.check_hot(idx)?;
            }
            let part = if acc_desc.route_words == 0 {
                0
            } else {
                KeyHash::of(&acc[..acc_desc.route_words]).partition(pbits)
            };
            batcher.push(part, acc, &mut r2_store)?;
        }
        batcher.flush_all(&mut r2_store, cancel.token())?;
        drop(batcher);
        Ok(r2_store)
    }
}

/// Builds the Round-2 accumulator [`T1PhasePlan`] for `owners` owners
/// sharing `pool`, starting from `r2_pbits` and fitted with
/// [`T1PhasePlan::fit_open_bytes`] to the smallest opening an owner backs off
/// to.
///
/// The merge calls this once before dispatch and routes every owner by the
/// fitted [`T1PhasePlan::common_pbits`]; each owner rebuilds it to size its
/// own opening and admits every candidate through
/// [`T1PhasePlan::admit_open_bytes`].
///
/// The floor opening shrinks with the partition count, so the fit repeats at
/// each lowered width until the bits hold. Bits only fall and stop at the
/// partition minimum, so the loop ends; the fit reads the layout, estimate,
/// and bits but never the pool, so an owner rebuilding at the returned bits
/// gets the same bits.
pub(super) fn r2_accumulator_phase(
    layout: &DistinctEngineLayout,
    r2_pbits: u8,
    est_groups: u64,
    owners: usize,
    pool: &Arc<dyn MemoryPool>,
) -> T1PhasePlan {
    let mut bits = r2_pbits;
    loop {
        let phase = r2_accumulator_phase_at(layout, bits, est_groups, owners, pool);
        if phase.common_pbits == bits {
            return phase;
        }
        bits = phase.common_pbits;
    }
}

/// One fit of [`r2_accumulator_phase`] whose floor is sized for `r2_pbits`
/// partitions; the fit may return fewer bits than it was sized for.
fn r2_accumulator_phase_at(
    layout: &DistinctEngineLayout,
    r2_pbits: u8,
    est_groups: u64,
    owners: usize,
    pool: &Arc<dyn MemoryPool>,
) -> T1PhasePlan {
    let acc_desc = &layout.fold.accumulator;
    let machine = DistinctEngineLayout::machine_facts();
    let r2_num_parts = 1_usize << r2_pbits;
    let rec_bytes = acc_desc.bytes().max(8);
    let meta_bytes = T1_HDR_BYTES.saturating_add(12_usize.saturating_mul(r2_num_parts));
    let min_fixed = 3_usize.saturating_mul(rec_bytes).saturating_add(40);
    let min_t1 = DistinctEngineLayout::align_u64_words_len(
        meta_bytes
            .saturating_add(2_usize.saturating_mul(min_fixed))
            .saturating_add(2_usize.saturating_mul(rec_bytes))
            .saturating_add(64),
    ) * 8;
    let table_open = t1_open_bytes(est_groups.max(16), rec_bytes, &machine);
    let table_req = t1_request_bytes(est_groups.max(16), rec_bytes, &machine);
    let slots_est = (table_req / rec_bytes).max(2);
    let side_est = 4_usize
        .saturating_mul(slots_est)
        .saturating_add(4_usize.saturating_mul((slots_est / 8).max(2)))
        .saturating_add(24)
        .saturating_add(rec_bytes);
    let pool_target = r2_num_parts
        .saturating_mul(2 * BLOCK_HALVED_MIN)
        .min(4 << 20)
        .max(table_req.saturating_mul(2));
    let ideal_t1 = meta_bytes
        .saturating_add(table_req)
        .saturating_add(side_est)
        .saturating_add(pool_target)
        .max(table_open);
    let avail = pool_available_bytes(pool);
    let div = if avail < (8 << 20) {
        owners.max(1).saturating_mul(4)
    } else {
        owners.max(1)
    };
    let per_owner_cap = (avail / div).max(min_t1);
    let max_t1_bytes =
        DistinctEngineLayout::align_u64_words_len(ideal_t1.min(per_owner_cap).max(min_t1)) * 8;
    let t1_plan = T1Plan {
        machine,
        groups: est_groups.max(16),
        width: 1,
        pinned_partition_bits: Some(r2_pbits),
        ..T1Plan::default()
    };
    let mut phase = T1PhasePlan {
        t1_plan,
        worker_storage_bytes: max_t1_bytes,
        common_pbits: r2_pbits,
        min_open_bytes: max_t1_bytes,
    };
    phase.fit_open_bytes(acc_desc, max_t1_bytes);
    phase.fit_backoff_floor(acc_desc, min_t1);
    phase
}

/// Owner-local Round-2 accumulator [`T1`] + partitioned [`BlockStore`] sink
/// consuming deduplicated Round-1 owner-table slots directly in place.
///
/// The sink holds no cancellation state: every push, flush, and drain polls the
/// caller's query [`CancelFlag`] and hands its [`CancellationToken`] to `T1`.
struct R2AccumulatorSink {
    /// Shared layout supplying the Round-1 pair and Round-2 accumulator descriptors.
    layout: Arc<DistinctEngineLayout>,
    /// Caller-owned word storage backing the suspended Round-2 [`T1`].
    t1_storage: Vec<u64>,
    /// Reservation accounting for `t1_storage`, released by [`Self::finish`].
    t1_res: FusedReservation,
    /// Suspended Round-2 [`T1`] state resumed for each push and the final drain.
    t1_state: T1State,
    /// Partitioned Round-2 accumulator spill receiving `T1` pool flushes.
    r2_store: BlockStore,
}

impl R2AccumulatorSink {
    /// Opens an owner-local Round-2 accumulator [`T1`] and [`BlockStore`]
    /// under the common Round-2 routing `r2_target`.
    ///
    /// The phase comes from [`r2_accumulator_phase`]; a refused charge halves
    /// the opening, and every candidate, initial or reduced, passes through
    /// [`T1PhasePlan::admit_open_bytes`], so no owner opens one-record blocks
    /// or changes the pinned partition bits other owners route by.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] when the pool refuses
    /// the admitted minimum, no opening under the pinned bits gives
    /// multi-record blocks, or allocation fails, or propagates `T1` and
    /// [`BlockStore`] open errors.
    fn try_open(
        layout: Arc<DistinctEngineLayout>,
        r2_target: (u8, usize),
        est_groups: u64,
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let (r2_pbits, r2_num_parts) = r2_target;
        let acc_desc = &layout.fold.accumulator;
        let mut phase = r2_accumulator_phase(&layout, r2_pbits, est_groups, owners, pool);
        if phase.common_pbits != r2_pbits {
            // Routing is pinned across owners: keep the bits and search the
            // backoff floor under them so valid smaller openings still admit.
            phase.common_pbits = r2_pbits;
            phase.t1_plan.pinned_partition_bits = Some(r2_pbits);
            phase.fit_backoff_floor(acc_desc, crate::oracle::engine::t1::T1_PHASE_MIN_BYTES);
        }
        let floor = phase.min_open_bytes;
        let admit =
            |bytes: usize| {
                phase.admit_open_bytes(acc_desc, bytes.max(floor)).ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "no R2 T1 opening of {floor}..={} B gives multi-record partition blocks",
                    phase.worker_storage_bytes
                ))
            })
            };
        let mut t1_bytes = admit(phase.worker_storage_bytes)?;
        let mut t1_res = FusedReservation::new("DistinctR2T1", pool);
        loop {
            match t1_res.sync_exact(t1_bytes) {
                Ok(()) => break,
                Err(DataFusionError::ResourcesExhausted(_)) if t1_bytes > floor => {
                    t1_bytes = admit(t1_bytes / 2)?;
                }
                Err(err) => return Err(err),
            }
        }
        let mut t1_storage = Vec::new();
        t1_storage
            .try_reserve_exact(t1_bytes / 8)
            .map_err(|e| DataFusionError::ResourcesExhausted(format!("R2 T1 alloc failed: {e}")))?;
        t1_storage.resize(t1_bytes / 8, 0);
        let r2_t1 = T1::try_open(&mut t1_storage, acc_desc, phase.t1_plan)?;
        let t1_state = r2_t1.suspend();
        let r2_store = BlockStore::new(
            r2_num_parts,
            acc_desc.words(),
            TrackedReservation::new("DistinctR2Store", pool),
        )?;
        Ok(Self {
            layout,
            t1_storage,
            t1_res,
            t1_state,
            r2_store,
        })
    }

    /// Converts live deduplicated pairs in `table[skip_slot * pair_rw .. cap * pair_rw]`
    /// directly in place into `r2_t1` without building an intermediate `scratch_acc`.
    ///
    /// Checks the query token on entry, polls `cancel` through
    /// [`CancelFlag::check_hot`] every [`CANCEL_POLL_INTERVAL`] slots (with its
    /// periodic token fallback), and passes the query token to every `T1` push
    /// and pool flush.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, spill
    /// failure, or a pool that stays full after one flush.
    ///
    /// # Panics
    ///
    /// Panics if the layout carries no distinct descriptor; Round-1 pair
    /// layouts always carry one.
    fn push_dedup_table_from(
        &mut self,
        table: &[u64],
        cap: usize,
        skip_slot: usize,
        cancel: &CancelFlag,
    ) -> DataFusionResult<()> {
        let pair_desc = &self.layout.fold.record;
        let acc_desc = &self.layout.fold.accumulator;
        let distinct = self.layout.fold.distinct.as_ref().expect("distinct desc");
        let pair_rw = pair_desc.words();
        let sentinel = pair_desc.sentinel();
        cancel.check_boundary()?;
        let mut r2_t1 = T1::resume(&mut self.t1_storage, acc_desc, self.t1_state)?;
        let mut res = Ok(());

        for (rel_idx, pair) in table[skip_slot * pair_rw..cap * pair_rw]
            .chunks_exact(pair_rw)
            .enumerate()
        {
            if rel_idx.is_multiple_of(CANCEL_POLL_INTERVAL)
                && let Err(e) = cancel.check_hot(rel_idx)
            {
                res = Err(e);
                break;
            }
            if pair[sentinel] == 0 {
                continue;
            }
            let token = cancel.token();
            let push_step = match r2_t1.try_push_distinct_pair(pair, pair_desc, distinct, token) {
                Ok(T1PushOutcome::Ok) => Ok(()),
                Ok(T1PushOutcome::PoolFull) => r2_t1
                    .flush_pool_only_with_cancel(&mut self.r2_store, token)
                    .and_then(|()| r2_t1.try_push_distinct_pair(pair, pair_desc, distinct, token))
                    .and_then(|outcome| match outcome {
                        T1PushOutcome::Ok => Ok(()),
                        T1PushOutcome::PoolFull => Err(DataFusionError::ResourcesExhausted(
                            "R2 T1 pool exhausted after flush".to_owned(),
                        )),
                    }),
                Err(e) => Err(e),
            };
            if let Err(e) = push_step {
                res = Err(e);
                break;
            }
        }
        self.t1_state = r2_t1.suspend();
        res
    }

    /// Pushes pre-accumulated records (used when `R2DenseSink` falls back on
    /// an out-of-domain key), polling `cancel` per record interval and at
    /// every flush, drain, and eviction.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, float overflow, or spill
    /// failure.
    fn push_raw_accs(&mut self, accs: &[u64], cancel: &CancelFlag) -> DataFusionResult<()> {
        let acc_desc = &self.layout.fold.accumulator;
        let acc_rw = acc_desc.words();
        let mut r2_t1 = T1::resume(&mut self.t1_storage, acc_desc, self.t1_state)?;
        let token = Some(cancel.token());
        for (idx, acc) in accs.chunks_exact(acc_rw).enumerate() {
            let step = if idx.is_multiple_of(CANCEL_POLL_INTERVAL) {
                cancel.check_hot(idx)
            } else {
                Ok(())
            };
            if let Err(err) =
                step.and_then(|()| r2_t1.push_cancellable(acc, &mut self.r2_store, token))
            {
                self.t1_state = r2_t1.suspend();
                return Err(err);
            }
        }
        self.t1_state = r2_t1.suspend();
        Ok(())
    }

    /// Drains live accumulator slots and flushes every buffered block into
    /// `r2_store`, then releases `t1_res`; `T1` polls the query token of
    /// `cancel` at drain-slot, partition, and block transitions.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation or spill failure.
    fn finish(mut self, cancel: &CancelFlag) -> DataFusionResult<BlockStore> {
        let acc_desc = &self.layout.fold.accumulator;
        let mut r2_t1 = T1::resume(&mut self.t1_storage, acc_desc, self.t1_state)?;
        r2_t1.flush_and_drain_with_cancel(&mut self.r2_store, cancel.token())?;
        drop(self.t1_storage);
        drop(self.t1_res);
        Ok(self.r2_store)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, MemoryReservation};

    use super::super::tests::{build_r1_rider_pair_layout, encode_r1_rider_pair};

    /// [`MemoryPool`] wrapper cancelling its token when a reservation of the
    /// named consumer grows (`DistinctR2Store`: while `T1` flushes a Round-2
    /// block; `DistinctTwoRoundOwner`: when the merge opens its owner region).
    #[derive(Debug)]
    pub(in crate::oracle::fused::distinct_exec) struct CancelOnGrowthPool(
        /// Inner pool every reservation call delegates to.
        pub(in crate::oracle::fused::distinct_exec) Arc<dyn MemoryPool>,
        /// Query token cancelled on the consumer's first growth.
        pub(in crate::oracle::fused::distinct_exec) tokio_util::sync::CancellationToken,
        /// Consumer name whose growth trips the token.
        pub(in crate::oracle::fused::distinct_exec) &'static str,
    );

    impl CancelOnGrowthPool {
        /// Cancels the token when `r` belongs to the named consumer.
        fn trip(&self, r: &MemoryReservation) {
            if r.consumer().name() == self.2 {
                self.1.cancel();
            }
        }
    }

    impl std::fmt::Display for CancelOnGrowthPool {
        /// Formats the wrapper around the inner pool's display.
        ///
        /// # Errors
        ///
        /// Returns [`std::fmt::Error`] when the formatter's sink fails.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "CancelOnGrowthPool({}, {})", self.2, self.0)
        }
    }

    impl MemoryPool for CancelOnGrowthPool {
        /// Names the wrapper pool.
        fn name(&self) -> &'static str {
            "CancelOnGrowthPool"
        }
        /// Trips the token for the consumer's growth, then grows the inner pool.
        fn grow(&self, r: &MemoryReservation, n: usize) {
            self.trip(r);
            self.0.grow(r, n);
        }
        /// Shrinks the inner pool without tripping the token.
        fn shrink(&self, r: &MemoryReservation, n: usize) {
            self.0.shrink(r, n);
        }
        /// Trips the token for the consumer's growth, then tries the inner pool.
        ///
        /// # Errors
        ///
        /// Returns the inner pool's error when it cannot reserve `n` bytes.
        fn try_grow(&self, r: &MemoryReservation, n: usize) -> datafusion::error::Result<()> {
            self.trip(r);
            self.0.try_grow(r, n)
        }
        /// Reports the inner pool's reserved bytes.
        fn reserved(&self) -> usize {
            self.0.reserved()
        }
    }

    /// Folds 4,000 Round-1 pairs over 97 groups through the ordinary Round-2 sink,
    /// whose first `DistinctR2Store` growth happens inside the final `T1` drain's
    /// pool flush, and asserts that flush observes the tripped query token and
    /// releases every reservation.
    ///
    /// # Panics
    ///
    /// Panics if the fold succeeds, fails with an error other than
    /// cancellation, or leaves reserved bytes in the pool.
    fn assert_r1_convert_cancel_during_r2_drain() {
        let layout = build_r1_rider_pair_layout(None);
        let mut input =
            crate::oracle::engine::owner::InMemoryPartitionInput::new(layout.fold.record.words());
        let block: Vec<u64> = (0..4_000_i64)
            .flat_map(|i| {
                encode_r1_rider_pair(&layout, Some((i % 97) as i32), Some(i), Some(1), Some(1))
            })
            .collect();
        input.push_block(0, block);
        let cancel = tokio_util::sync::CancellationToken::new();
        let inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let pool: Arc<dyn MemoryPool> =
            Arc::new(CancelOnGrowthPool(inner, cancel.clone(), "DistinctR2Store"));
        let res =
            super::fold_and_convert_owner_r1(&layout, (2, 1), &input, &[0], (3, 8), &pool, &cancel);
        let Err(err) = res else {
            panic!("Round-2 drain must observe query cancellation");
        };
        assert!(err.to_string().contains("query cancelled"), "{err}");
        assert_eq!(pool.reserved(), 0);
    }

    /// Opens a dense Round-2 sink over groups `[0, 64)` and folds 32 distinct
    /// in-domain pairs into it.
    ///
    /// # Panics
    ///
    /// Panics if the dense sink declines to open or the fold fails.
    fn dense_sink_with_32_groups(pool: &Arc<dyn MemoryPool>) -> super::R2DenseSink {
        let layout = build_r1_rider_pair_layout(Some((0, 64)));
        let mut dense = super::R2DenseSink::try_open(&layout, (3, 8), 32, 1, pool)
            .expect("open")
            .expect("dense sink");
        let table: Vec<u64> = (0..32_i32)
            .flat_map(|g| encode_r1_rider_pair(&layout, Some(g), Some(1), Some(1), Some(1)))
            .collect();
        let live = super::CancelFlag::new(tokio_util::sync::CancellationToken::new());
        let fallback = dense.push_dedup_table_or_fallback(&table, 32, &live);
        assert!(fallback.expect("fold").is_none());
        dense
    }

    /// Verifies the dense-to-ordinary replay observes query cancellation and
    /// releases every reservation.
    #[test]
    fn r1_convert_cancel_during_dense_fallback_replay_releases_reservations() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let dense = dense_sink_with_32_groups(&pool);
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let Err(err) = dense.into_ordinary(&super::CancelFlag::new(cancel)) else {
            panic!("dense fallback replay must observe query cancellation");
        };
        assert!(err.to_string().contains("query cancelled"), "{err}");
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies the dense final batch flush observes a query token tripped by
    /// its first `DistinctR2Store` growth and releases every reservation.
    #[test]
    fn r1_convert_cancel_during_dense_final_flush_releases_reservations() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let inner: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let pool: Arc<dyn MemoryPool> =
            Arc::new(CancelOnGrowthPool(inner, cancel.clone(), "DistinctR2Store"));
        let dense = dense_sink_with_32_groups(&pool);
        let Err(err) = dense.finish(&super::CancelFlag::new(cancel)) else {
            panic!("dense final flush must observe query cancellation");
        };
        assert!(err.to_string().contains("query cancelled"), "{err}");
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies Round-2 drain cancellation without a Tokio runtime, where the
    /// cancellation flag polls its token directly.
    #[test]
    fn r1_convert_cancel_during_r2_drain_releases_reservations() {
        assert_r1_convert_cancel_during_r2_drain();
    }

    /// Verifies Round-2 drain cancellation under a Tokio runtime, where the
    /// cancellation flag is mirrored by its watcher task.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r1_convert_cancel_during_r2_drain_with_tokio_watcher() {
        assert_r1_convert_cancel_during_r2_drain();
    }

    /// The Round-2 phase fitted before dispatch lowers partition bits until
    /// its minimum opening holds multi-record blocks; an owner rebuilding it
    /// under the fitted bits keeps them and admits no opening below the floor.
    ///
    /// # Panics
    ///
    /// Panics if a fitted geometry assertion does not hold.
    #[test]
    fn r2_phase_fits_common_bits_and_admits_only_multi_record_openings() {
        let layout = build_r1_rider_pair_layout(None);
        let acc = &layout.fold.accumulator;
        let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 10));
        let fitted = super::r2_accumulator_phase(&layout, 11, 1 << 20, 8, &tiny);
        assert!(fitted.common_pbits < 11, "{fitted:?}");
        let floor = fitted.admit_open_bytes(acc, 0).expect("multi-record floor");
        assert!(floor >= fitted.min_open_bytes);
        let owner = super::r2_accumulator_phase(&layout, fitted.common_pbits, 1 << 20, 8, &tiny);
        assert_eq!(owner.common_pbits, fitted.common_pbits);
        let lowest = owner.admit_open_bytes(acc, 0).expect("owner floor");
        assert!(lowest >= owner.min_open_bytes);
        assert_eq!(owner.admit_open_bytes(acc, lowest / 2), Some(lowest));
    }

    /// When shrinking headroom forces `r2_accumulator_phase` to lower bits
    /// after dispatch pinned `r2_pbits`, restoring `r2_pbits` and calling
    /// `fit_backoff_floor` still admits a multi-record opening across a
    /// non-monotonic capacity boundary (e.g., 33,696 -> 33,688 for 32B/64p).
    ///
    /// # Panics
    ///
    /// Panics if the boundary opening is rejected or has single-record blocks.
    #[test]
    fn r2_pinned_restore_admits_multi_record_opening_across_boundary() {
        use super::{RecordDesc, SlotKind, T1PhasePlan, T1Plan};
        let desc = RecordDesc::try_new(1, 1, &[SlotKind::Count, SlotKind::Count], None, false)
            .expect("32B desc");
        assert_eq!(desc.bytes(), 32);
        let mut phase = T1PhasePlan {
            t1_plan: T1Plan {
                groups: 16,
                width: 1,
                pinned_partition_bits: Some(6),
                ..T1Plan::default()
            },
            worker_storage_bytes: 33_696,
            common_pbits: 6,
            min_open_bytes: 33_696,
        };
        phase.fit_open_bytes(&desc, 33_696);
        assert!(phase.common_pbits < 6, "33,696 is single-record at pbits=6");
        phase.common_pbits = 6;
        phase.t1_plan.pinned_partition_bits = Some(6);
        phase.fit_backoff_floor(&desc, crate::oracle::engine::t1::T1_PHASE_MIN_BYTES);
        let admitted = phase.admit_open_bytes(&desc, 33_696).expect("admits 33688");
        assert_eq!(admitted, 33_688);
    }
}
