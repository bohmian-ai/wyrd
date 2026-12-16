//! Direct Round-1 pair-table deduplication and Stage-2 accumulator
//! conversion (`R2DenseSink` / `R2AccumulatorSink`) reading straight from the
//! deduplicated owner hash table without intermediate `Runs` copies.

use std::ops::ControlFlow;
use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryLimit, MemoryPool};
use tokio_util::sync::CancellationToken;

use crate::oracle::engine::block_store::BlockStore;
use crate::oracle::engine::distinct::{
    fold_pair_into_distinct_accumulator, init_distinct_accumulator_in_place,
};
use crate::oracle::engine::key::{KeyHash, KeyHashStream, MAX_ROUTE_BITS, SUB_SPLIT_BITS};
use crate::oracle::engine::owner::{DENSE_SPAN_MAX, PartitionInput, fill_threshold};
use crate::oracle::engine::region::{GroupKeyKind, OWNER_TABLE_CAP_DEFAULT};
use crate::oracle::engine::t1::{
    BLOCK_HALVED_MIN, T1, T1_HDR_BYTES, T1Plan, T1PushOutcome, T1State, t1_open_bytes,
    t1_request_bytes,
};
use crate::oracle::engine::topk::{CANCEL_POLL_INTERVAL, CancelFlag};
use crate::oracle::engine::{RecordDesc, copy_words, fold_record};
use crate::oracle::fused::memory::FusedReservation;
use crate::oracle::memory::TrackedReservation;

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

/// Mutable state threaded through recursive Round-1 pair deduplication and
/// direct Stage-2 sink conversion.
struct R1OwnerCtx<'a, P: PartitionInput> {
    layout: &'a Arc<DistinctEngineLayout>,
    input: &'a P,
    pbits: u8,
    owners: usize,
    r2_target: (u8, usize),
    fit: usize,
    table: &'a mut Vec<u64>,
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
                1 => self.visit_block_spec::<1, true>(block),
                2 => self.visit_block_spec::<2, true>(block),
                3 => self.visit_block_spec::<3, true>(block),
                4 => self.visit_block_spec::<4, true>(block),
                _ => self.visit_block_generic::<true>(block),
            };
        }
        match kw {
            1 => self.visit_block_spec::<1, false>(block),
            2 => self.visit_block_spec::<2, false>(block),
            3 => self.visit_block_spec::<3, false>(block),
            4 => self.visit_block_spec::<4, false>(block),
            _ => self.visit_block_generic::<false>(block),
        }
    }

    fn visit_block_spec<const KW: usize, const PURE_DEDUP: bool>(
        &mut self,
        block: &[u64],
    ) -> DataFusionResult<ControlFlow<()>> {
        let rw = self.desc.words();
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
    let dirty_prefix = need_words.min(ctx.table.len());
    if dirty_prefix > 0 {
        ctx.table[..dirty_prefix].fill(0);
    }
    if ctx.table.len() < need_words {
        ctx.table.resize(need_words, 0);
    }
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

/// Deduplicates one partition (retrying on underestimate and subdividing 8-way
/// when full) and pushes completed slots directly from `ctx.table` into `ctx.sink`.
fn fold_r1_pair_sub<P: PartitionInput>(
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
                    ctx.owners,
                    ctx.pool,
                )?;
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
            return fold_r1_pair_sub(ctx, sub.into_reread());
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
        fold_r1_pair_sub(ctx, sub.child(branch, observed_n))?;
    }
    Ok(())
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
    let fit = floor_pow2((table_bytes / 8) / rw.max(1));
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
            r2_target,
            fit,
            table: &mut table,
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
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        if let Some(dense) = R2DenseSink::try_open(&layout, r2_target, owners, pool)? {
            return Ok(Self::Dense(dense));
        }
        Ok(Self::Ordinary(Box::new(R2AccumulatorSink::try_open(
            layout, r2_target, est_groups, owners, pool,
        )?)))
    }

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

    fn finish(self, cancel: &CancelFlag) -> DataFusionResult<BlockStore> {
        match self {
            Self::Dense(dense) => dense.finish(cancel),
            Self::Ordinary(ord) => ord.finish(cancel.token()),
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
    res: FusedReservation,
    slots: Vec<u32>,
    accs: Vec<u64>,
}

impl R2DenseSink {
    fn try_open(
        layout: &Arc<DistinctEngineLayout>,
        r2_target: (u8, usize),
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Option<Self>> {
        let Some((lo, span)) = layout.dense_domain else {
            return Ok(None);
        };
        if layout.group_key_kind != GroupKeyKind::SignedInt
            || layout.group_words != 1
            || span == 0
            || u64::from(span) > DENSE_SPAN_MAX
        {
            return Ok(None);
        }
        let riders_ok = layout
            .fold
            .record
            .slots
            .iter()
            .take(layout.fold.record.riding_slots())
            .all(|s| s.kind.is_dense_rider_compatible());
        if !riders_ok {
            return Ok(None);
        }
        let Some(slot_span) = span.checked_add(u32::from(layout.has_group_flags)) else {
            return Ok(None);
        };
        let acc_rw = layout.fold.accumulator.words();
        let slots_len = usize::try_from(slot_span).unwrap_or(usize::MAX);
        let Some(slot_bytes) = slots_len.checked_mul(4) else {
            return Ok(None);
        };
        let Some(acc_cap_words) = slots_len.checked_mul(acc_rw) else {
            return Ok(None);
        };
        let Some(total_bytes) = acc_cap_words
            .checked_mul(8)
            .and_then(|b| b.checked_add(slot_bytes))
        else {
            return Ok(None);
        };
        let avail = pool_available_bytes(pool);
        if total_bytes > (4 << 20) || avail / owners.max(1) < total_bytes.saturating_add(64 << 10) {
            return Ok(None);
        }
        let mut res = FusedReservation::new("DistinctR2Dense", pool);
        if res.sync_exact(total_bytes).is_err() {
            return Ok(None);
        }
        let mut slots = Vec::new();
        slots.try_reserve_exact(slots_len).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("R2 dense slots alloc failed: {e}"))
        })?;
        slots.resize(slots_len, 0);
        let mut accs = Vec::new();
        accs.try_reserve_exact(acc_cap_words).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("R2 dense accs alloc failed: {e}"))
        })?;
        Ok(Some(Self {
            layout: Arc::clone(layout),
            lo,
            span,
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

    /// Consumes deduplicated pairs directly from `table[..cap * pair_rw]`, or
    /// falls back to [`R2AccumulatorSink`] replaying accumulated dense slots
    /// plus remaining `table` slots if an out-of-domain key appears.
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
        ord.push_raw_accs(&accs)?;
        drop(accs);
        self.res.sync_exact(0)?;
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
        batcher.flush_all(&mut r2_store)?;
        drop(batcher);
        Ok(r2_store)
    }
}

/// Owner-local Round-2 accumulator [`T1`] + partitioned [`BlockStore`] sink
/// consuming deduplicated Round-1 owner-table slots directly in place.
struct R2AccumulatorSink {
    layout: Arc<DistinctEngineLayout>,
    t1_storage: Vec<u64>,
    t1_res: FusedReservation,
    t1_state: T1State,
    r2_store: BlockStore,
}

impl R2AccumulatorSink {
    /// Opens an owner-local Round-2 accumulator [`T1`] and [`BlockStore`].
    fn try_open(
        layout: Arc<DistinctEngineLayout>,
        r2_target: (u8, usize),
        est_groups: u64,
        owners: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let (r2_pbits, r2_num_parts) = r2_target;
        let acc_desc = &layout.fold.accumulator;
        let machine = DistinctEngineLayout::machine_facts();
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
        let mut t1_bytes = max_t1_bytes;
        let mut t1_res = FusedReservation::new("DistinctR2T1", pool);
        loop {
            match t1_res.sync_exact(t1_bytes) {
                Ok(()) => break,
                Err(DataFusionError::ResourcesExhausted(_)) if t1_bytes > min_t1 => {
                    let next =
                        DistinctEngineLayout::align_u64_words_len((t1_bytes / 2).max(min_t1)) * 8;
                    t1_bytes = if next >= t1_bytes { min_t1 } else { next };
                }
                Err(err) => return Err(err),
            }
        }
        let mut t1_storage = Vec::new();
        t1_storage
            .try_reserve_exact(t1_bytes / 8)
            .map_err(|e| DataFusionError::ResourcesExhausted(format!("R2 T1 alloc failed: {e}")))?;
        t1_storage.resize(t1_bytes / 8, 0);
        let t1_plan = T1Plan {
            machine,
            groups: est_groups.max(16),
            width: 1,
            pinned_partition_bits: Some(r2_pbits),
            ..T1Plan::default()
        };
        let r2_t1 = T1::try_open(&mut t1_storage, acc_desc, t1_plan)?;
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
            let push_step =
                match r2_t1.try_push_distinct_pair(pair, pair_desc, distinct, cancel.token()) {
                    Ok(T1PushOutcome::Ok) => Ok(()),
                    Ok(T1PushOutcome::PoolFull) => {
                        if let Err(e) =
                            r2_t1.flush_pool_only_with_cancel(&mut self.r2_store, cancel.token())
                        {
                            Err(e)
                        } else {
                            match r2_t1.try_push_distinct_pair(
                                pair,
                                pair_desc,
                                distinct,
                                cancel.token(),
                            ) {
                                Ok(T1PushOutcome::Ok) => Ok(()),
                                Ok(T1PushOutcome::PoolFull) => {
                                    Err(DataFusionError::ResourcesExhausted(
                                        "R2 T1 pool exhausted after flush".to_owned(),
                                    ))
                                }
                                Err(e) => Err(e),
                            }
                        }
                    }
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
    /// an out-of-domain key).
    fn push_raw_accs(&mut self, accs: &[u64]) -> DataFusionResult<()> {
        let acc_desc = &self.layout.fold.accumulator;
        let acc_rw = acc_desc.words();
        let mut r2_t1 = T1::resume(&mut self.t1_storage, acc_desc, self.t1_state)?;
        for acc in accs.chunks_exact(acc_rw) {
            if let Err(err) = r2_t1.push(acc, &mut self.r2_store) {
                self.t1_state = r2_t1.suspend();
                return Err(err);
            }
        }
        self.t1_state = r2_t1.suspend();
        Ok(())
    }

    /// Flushes remaining accumulator blocks into `r2_store` and releases `t1_res`.
    fn finish(mut self, cancel: &CancellationToken) -> DataFusionResult<BlockStore> {
        let acc_desc = &self.layout.fold.accumulator;
        let mut r2_t1 = T1::resume(&mut self.t1_storage, acc_desc, self.t1_state)?;
        r2_t1.flush_and_drain_with_cancel(&mut self.r2_store, cancel)?;
        drop(self.t1_storage);
        drop(self.t1_res);
        Ok(self.r2_store)
    }
}
